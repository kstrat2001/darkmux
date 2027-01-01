
use crate::{ContainerHostAccess, ContainerUser, DefaultSandbox, Platform};

pub struct MacPlatform;

impl Platform for MacPlatform {
    fn id(&self) -> &'static str {
        "macos"
    }

    /// Docker Desktop defines `host.docker.internal`.
    fn container_host_access(&self) -> ContainerHostAccess {
        ContainerHostAccess::Builtin
    }

    /// Docker Desktop maps ownership across the mounts, so the image's own user can use them.
    fn container_user(&self) -> ContainerUser {
        ContainerUser::Image
    }

    /// `sandbox-exec` ships with macOS, so a new user needs no Docker: #3112.
    fn default_sandbox(&self) -> DefaultSandbox {
        default_sandbox_given(std::path::Path::new(crate::SANDBOX_EXEC).is_file())
    }

    /// Survives renames, hostname changes and OS reinstalls; only a logic-board swap resets it.
    fn machine_uid(&self) -> Option<String> {
        parse_io_platform_uuid(&ioreg_platform_expert()?)
    }

    /// With the kernel's host name, which a network may assign, and the user's full name: #3346.
    fn identifying_strings(&self) -> Vec<String> {
        let expert = ioreg_platform_expert().unwrap_or_default();
        let mut out: Vec<String> = ["IOPlatformUUID", "IOPlatformSerialNumber"]
            .iter()
            .filter_map(|k| parse_io_platform_value(&expert, k))
            .collect();
        out.extend(["ComputerName", "LocalHostName", "HostName"].iter().filter_map(|k| scutil_get(k)));
        out.extend([run_trimmed("sysctl", &["-n", "kern.hostname"]), run_trimmed("id", &["-F"])].into_iter().flatten());
        out
    }

    fn cpu_brand(&self) -> Option<String> {
        parse_brand_string(&sysctl_brand_string()?)
    }

    /// `hw.memsize`: the installed memory, exactly.
    fn ram_installed_bytes(&self) -> Option<u64> {
        parse_memsize(&sysctl_memsize()?)
    }

    /// Read through darkmux-crew's mach probe until that FFI moves here.
    fn cpu_clusters(&self) -> Vec<crate::CpuClusterInfo> {
        Vec::new()
    }

    /// See [`Self::cpu_clusters`].
    fn cpu_ticks(&self) -> Option<Vec<crate::CpuTicks>> {
        None
    }

    /// See [`Self::cpu_clusters`].
    fn memory_snapshot(&self) -> Option<crate::MemorySnapshot> {
        None
    }

    /// Read through darkmux-crew's IOKit probe until that moves here.
    fn battery(&self) -> Option<crate::BatteryReading> {
        None
    }

    /// Read through darkmux-crew's IOReport probe.
    fn cpu_cluster_mhz(&self) -> Vec<Option<u32>> {
        Vec::new()
    }

    /// darkmux-crew's probes read a Mac's power, by rail, and its thermal pressure state; its board sensors
    /// are not read.
    fn board_readings(&self) -> crate::BoardReadings {
        crate::BoardReadings::default()
    }

    /// 16K, Apple Silicon's page size, is assumed when it cannot be read.
    fn reclaimable_memory_bytes(&self) -> Option<u64> {
        reclaimable_from_vm_stat(&vm_stat()?, page_size().unwrap_or(16_384))
    }

    /// Read by `sysctlbyname`: no process is spawned, so it still answers on a machine short of memory: #3541.
    fn memory_pressure(&self) -> Option<crate::MemoryPressure> {
        let int = |name: &str| sysctl_bytes(name).and_then(|b| uint_from_sysctl(&b));
        pressure_from_sysctls(&PressureSysctls {
            level: int("kern.memorystatus_vm_pressure_level"),
            swapusage: sysctl_bytes("vm.swapusage"),
            segments: (int("vm.compressor.segment.total"), int("vm.compressor.segment.limit")),
            pages: (int("vm.compressor.pages_compressed"), int("vm.compressor.pages_compressed_limit")),
        })
    }
    /// Microseconds since the epoch, for a process of ANY user: a pid reused after a reboot is often a root
    /// daemon's, and `proc_pidinfo` answers nothing for those: #2917.
    fn process_start_stamp(&self, pid: u32) -> Option<u64> {
        kinfo_start_stamp(pid)
    }

    fn process_footprint(&self, pid: u32) -> Option<u64> {
        phys_footprint(pid)
    }

    /// macOS has one pid namespace per machine.
    fn pid_namespace(&self) -> Option<String> {
        Some("macos".to_string())
    }

    fn confine_support(&self) -> crate::confine::ConfineSupport {
        crate::confine::ConfineSupport::default()
    }

    /// The install time comes from `system_profiler`'s history: the system files' own times are Apple's build
    /// times, not when an update landed.
    fn os_release(&self) -> Option<crate::OsRelease> {
        let version = command_stdout("sw_vers", &["-productVersion"])?;
        macos_release(&version, || command_stdout("system_profiler", &["SPInstallHistoryDataType", "-json"]).unwrap_or_default())
    }

    fn gpu_api(&self) -> Option<&'static str> {
        self.cpu_brand().filter(|b| b.starts_with("Apple M")).map(|_| "Metal")
    }

    fn c_library(&self) -> Option<crate::CLibrary> {
        None
    }

    /// macOS has no limit on one string of its own.
    fn exec_env_limits(&self) -> crate::ExecEnvLimits {
        crate::ExecEnvLimits { per_string: None, total: crate::arg_max() }
    }

    fn node_release_platform(&self) -> Option<&'static str> {
        crate::node_release_platform_for(crate::NodeOs::Darwin, std::env::consts::ARCH)
    }

    /// Level 0 is the fastest. Nothing here needs root: #3343.
    fn machine_config(&self) -> crate::MachineConfig {
        // Separate calls: sysctl exits non-zero when any one key is unknown.
        let model = command_stdout("sysctl", &["hw.model"]).unwrap_or_default();
        let head = command_stdout("sysctl", &["hw.nperflevels"]).unwrap_or_default();
        let levels = sysctl_value(&head, "hw.nperflevels").and_then(|n| n.parse::<usize>().ok()).unwrap_or(0).min(8);
        let keys: Vec<String> =
            (0..levels).flat_map(|i| [format!("hw.perflevel{i}.name"), format!("hw.perflevel{i}.physicalcpu")]).collect();
        let per_level = if levels == 0 {
            String::new()
        } else {
            command_stdout("sysctl", &keys.iter().map(String::as_str).collect::<Vec<_>>()).unwrap_or_default()
        };
        crate::MachineConfig {
            cpu_clusters: perf_levels_from_sysctl(&per_level, levels),
            gpu_cores: command_stdout("ioreg", &["-rc", "AGXAccelerator", "-d1"]).as_deref().and_then(gpu_cores_from_ioreg),
            model_id: sysctl_value(&model, "hw.model").map(str::to_string),
        }
    }

    fn tcp_listeners(&self, port: u16) -> Option<Vec<u32>> {
        lsof_listen_pids(port).map(|out| crate::pids_from_lsof_fp(&out))
    }

    /// The listener's own ends are this process, and are skipped by their direction.
    fn tcp_peers_of(&self, local: std::net::SocketAddr) -> Option<Vec<(std::net::SocketAddr, u32)>> {
        lsof_established(local.port()).map(|out| crate::peers_from_lsof_fpn(&out, local))
    }

    /// No `lsof` and no walk over processes: #3660.
    fn tcp_ends_held_by(&self, pid: u32, local: std::net::SocketAddr) -> Option<Vec<std::net::SocketAddr>> {
        connection_ends_held_by_pid(pid, local)
    }

    /// The kernel's own table, in about 5 ms on an M5 Max: #3112.
    fn tcp_port_listeners(&self, port: u16) -> Option<Vec<crate::PortListener>> {
        netstat_tcp().and_then(|out| crate::port_listeners_from_netstat(&out, port))
    }

    fn tcp_listening_ports(&self) -> Option<Vec<u16>> {
        netstat_tcp().and_then(|out| crate::listening_ports_from_netstat(&out))
    }

    /// In-process, no command spawned: #3559.
    fn tcp_listeners_held_by(&self, leader: u32) -> Option<Vec<(u16, crate::PortListener)>> {
        crate::listeners_held_by_members(leader, process_table(), listeners_held_by_pid)
    }

    fn process_group(&self, pid: u32) -> Option<u32> {
        crate::unix_process_group(pid)
    }

    fn child_processes(&self, pid: u32) -> Option<Vec<u32>> {
        process_table().map(|table| crate::children_in(pid, &table))
    }

    fn in_sandbox_of(&self, pid: u32, leaders: &[u32]) -> Option<bool> {
        process_table().map(|table| crate::in_sandbox_of_table(pid, leaders, &table))
    }

    /// Answers for another user's process too.
    fn process_name(&self, pid: u32) -> Option<String> {
        process_path(pid).ok()?.file_name().map(|n| n.to_string_lossy().into_owned())
    }

    fn xdg_data_home(&self) -> Option<std::path::PathBuf> {
        crate::xdg_data_home_from(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME"))
    }

    fn secret_store(&self) -> crate::SecretStore {
        crate::SecretStore::Keychain
    }

    /// The standalone package's link, Homebrew's, and the Mac app's own binary: #3560.
    fn overlay_tool_locations(&self) -> Vec<String> {
        crate::MAC_OVERLAY_TOOL_LOCATIONS.iter().map(|p| p.to_string()).collect()
    }

    /// On stdin, so the secret is never on an argv. `security -i` can exit 0 when the command failed, so the
    /// caller reads the item back: #3400.
    fn store_secret(&self, item: &str, account: &str, secret: &str) -> Result<(), String> {
        security_interactive(&security_store_line(item, account, secret)?)
    }

    fn forget_secret(&self, item: &str, account: &str) {
        let _ = command_stdout("security", &["delete-generic-password", "-a", account, "-s", item]);
    }

    /// `codesign -d` only claims a team and identifier; `--verify` against a requirement built from them proves
    /// it. The kernel's path must be the one `codesign` names: #3547.
    fn signed_app(&self, pid: u32) -> Result<crate::SignedApp, String> {
        signed_app_from(process_path(pid), codesign_display(pid), |requirement| codesign_verify(pid, requirement), app_icon)
    }

    fn ask_allow(&self, message: &str, icon: Option<&std::path::Path>, timeout_secs: u64) -> crate::AllowAnswer {
        let mut cmd = std::process::Command::new("/usr/bin/osascript");
        cmd.args(allow_dialog_args(message, icon, timeout_secs)).current_dir("/");
        let deadline = std::time::Duration::from_secs(timeout_secs.saturating_add(10));
        dialog_run_answer(crate::output_within(cmd, deadline))
    }

    fn clear_locks(&self, path: &std::path::Path) {
        clear_flags_and_access_list(path);
    }

    /// Not waited on.
    fn notify(&self, message: &str) {
        let mut cmd = std::process::Command::new("/usr/bin/osascript");
        cmd.args(notice_args(message)).current_dir("/");
        crate::spawn_detached(cmd);
    }
}

const CS_RUNTIME: u32 = 0x10000;
/// Signed by no certificate at all (`codesign -s -`).
const CS_ADHOC: u32 = 0x2;

pub(crate) fn signed_app_from(
    path: Result<std::path::PathBuf, String>,
    display: Result<String, String>,
    verify: impl FnOnce(&str) -> Result<(), String>,
    icon_of: impl FnOnce(&std::path::Path, &str) -> Option<std::path::PathBuf>,
) -> Result<crate::SignedApp, String> {
    let exe = path?;
    let shown = display?;
    let body = codesign_fields(&exe, &shown)?;
    let field = |key: &str| body.lines().find_map(|l| l.strip_prefix(key)).map(str::trim);
    let team = team_of(field("TeamIdentifier="))?;
    signed_by_a_developer_with_runtime(body)?;
    let bundle = field("Identifier=").filter(|b| is_bundle_id(b)).ok_or("its signature names no bundle id darkmux can check")?;
    let signer = field("Authority=").map(crate::display_safe).ok_or("its signature names no signing certificate")?;
    let requirement = signing_requirement(team, bundle);
    verify(&requirement).map_err(|e| format!("its signature does not hold: {e}"))?;
    // Only now, with the signature verified, may the bundle's icon be shown: #3547.
    let icon = icon_of(&exe, &requirement);
    Ok(crate::SignedApp { team: team.to_string(), bundle: bundle.to_string(), signer, icon })
}

/// `codesign` prints the path and identifier raw, so a line break in either could forge a line. The text
/// must name exactly `exe`, start at `Identifier=`, and hold each field once: #3547.
pub(crate) fn codesign_fields<'a>(exe: &std::path::Path, shown: &'a str) -> Result<&'a str, String> {
    let exe = exe.to_str().ok_or("its executable's path is not text darkmux can check")?;
    if exe.chars().any(char::is_control) {
        return Err("its executable's path holds a control character".to_string());
    }
    let body = shown
        .strip_prefix("Executable=")
        .and_then(|rest| rest.strip_prefix(exe))
        .and_then(|rest| rest.strip_prefix('\n'))
        .filter(|body| body.starts_with("Identifier="))
        .ok_or_else(|| "codesign described another executable than the one the process runs".to_string())?;
    for key in ["Identifier=", "TeamIdentifier=", "CodeDirectory "] {
        if body.lines().filter(|l| l.starts_with(key)).count() != 1 {
            return Err(format!("codesign's description has no single `{}` line", key.trim_end_matches(['=', ' '])));
        }
    }
    Ok(body)
}

/// From the bundle's `CFBundleIconFile`; `None` outside a bundle.
pub(crate) fn app_icon(executable: &std::path::Path, requirement: &str) -> Option<std::path::PathBuf> {
    app_icon_by(executable, requirement, codesign_verify_path, plist_icon_name)
}

/// The bundle itself must satisfy `requirement`, which seals its icon: a signed executable copied into
/// another bundle must not show that one's: #3547.
pub(crate) fn app_icon_by(
    executable: &std::path::Path,
    requirement: &str,
    verify_bundle: impl FnOnce(&std::path::Path, &str) -> Result<(), String>,
    icon_name: impl Fn(&std::path::Path) -> Option<String>,
) -> Option<std::path::PathBuf> {
    let contents = bundle_contents(executable)?;
    verify_bundle(contents.parent()?, requirement).ok()?;
    icon_in_bundle(&contents, &icon_name(&contents.join("Info.plist"))?)
}

/// From `<X>.app/Contents/MacOS/<exe>`.
pub(crate) fn bundle_contents(executable: &std::path::Path) -> Option<std::path::PathBuf> {
    let macos = executable.parent().filter(|d| d.file_name() == Some("MacOS".as_ref()))?;
    let contents = macos.parent().filter(|d| d.file_name() == Some("Contents".as_ref()))?;
    let app = contents.parent()?;
    app.extension().is_some_and(|e| e == "app").then(|| contents.to_path_buf())
}

/// A plain file name only, resolving (links followed) to a file inside `Resources`: #3547.
/// `.icns` is added when `name` has no extension.
pub(crate) fn icon_in_bundle(contents: &std::path::Path, name: &str) -> Option<std::path::PathBuf> {
    if !is_plain_file_name(name) {
        return None;
    }
    let file = match std::path::Path::new(name).extension() {
        Some(_) => name.to_string(),
        None => format!("{name}.icns"),
    };
    let resources = contents.join("Resources").canonicalize().ok()?;
    let icon = resources.join(file).canonicalize().ok()?;
    (icon.starts_with(&resources) && icon.is_file()).then_some(icon)
}

fn is_plain_file_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(['/', '\\', '\0']) && name != "." && name != ".."
}

/// XML or binary, by `plutil`.
#[cfg(target_os = "macos")]
pub(crate) fn plist_icon_name(plist: &std::path::Path) -> Option<String> {
    let out = std::process::Command::new("/usr/bin/plutil")
        .args(["-extract", "CFBundleIconFile", "raw", "-o", "-"])
        .arg(plist)
        .current_dir("/")
        .output()
        .ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn plist_icon_name(_plist: &std::path::Path) -> Option<String> {
    None
}

/// Never a container engine's: #3547.
fn team_of(field: Option<&str>) -> Result<&str, String> {
    let team = match field {
        None | Some("not set") => return Err("signed by no developer team (unsigned, ad hoc, or an Apple system binary)".to_string()),
        Some(t) if !is_team_id(t) => return Err(format!("its team id `{t}` is not one darkmux can check")),
        Some(t) => t,
    };
    match crate::container_engine_of_team(team) {
        Some(engine) => Err(format!("{engine}'s process: container traffic is never an app on this Mac")),
        None => Ok(team),
    }
}

/// Flags that cannot be read count as ad hoc.
fn signed_by_a_developer_with_runtime(shown: &str) -> Result<(), String> {
    let flags = code_directory_flags(shown).unwrap_or(CS_ADHOC);
    if flags & CS_ADHOC != 0 {
        return Err("signed ad hoc, by no developer".to_string());
    }
    if flags & CS_RUNTIME == 0 {
        return Err("not built with the hardened runtime".to_string());
    }
    Ok(())
}


/// Both must be checked plain ([`is_team_id`], [`is_bundle_id`]) first, or they could rewrite it.
pub(crate) fn signing_requirement(team: &str, bundle: &str) -> String {
    format!("anchor apple generic and certificate leaf[subject.OU] = \"{team}\" and identifier \"{bundle}\"")
}

pub(crate) fn is_team_id(s: &str) -> bool {
    s.len() == 10 && s.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// What may go into a requirement.
pub(crate) fn is_bundle_id(s: &str) -> bool {
    let first_ok = s.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric());
    first_ok && s.len() <= 255 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// The `flags=0x...` of its `CodeDirectory` line.
pub(crate) fn code_directory_flags(shown: &str) -> Option<u32> {
    let line = shown.lines().find(|l| l.starts_with("CodeDirectory "))?;
    let hex = line.split_whitespace().find_map(|w| w.strip_prefix("flags=0x"))?;
    u32::from_str_radix(hex.split('(').next()?, 16).ok()
}

/// Fixed script; everything else is `argv`, the timeout first so a message is never read as an option.
/// Return and Esc mean Don't Allow, since the dialog can take focus while someone types: #3547.
pub(crate) fn allow_dialog_args(message: &str, icon: Option<&std::path::Path>, timeout_secs: u64) -> Vec<String> {
    const ASK: &str = "display dialog (item 2 of argv) with title \"darkmux\" buttons {\"Don't Allow\", \"Allow\"} default button \"Don't Allow\" cancel button \"Don't Allow\" giving up after ((item 1 of argv) as integer)";
    let script = [
        "on run argv".to_string(),
        "activate".to_string(),
        "try".to_string(),
        format!(
            "if (count of argv) > 2 then\ntry\nset answer to {ASK} with icon (POSIX file (item 3 of argv))\non error number n\nif n is -128 then error number -128\nset answer to {ASK} with icon caution\nend try\nelse\nset answer to {ASK} with icon caution\nend if"
        ),
        "on error number n".to_string(),
        "if n is -128 then return \"Don't Allow\"".to_string(),
        "error number n".to_string(),
        "end try".to_string(),
        "if gave up of answer then return \"\"".to_string(),
        "return button returned of answer".to_string(),
        "end run".to_string(),
    ];
    let mut args: Vec<String> = script.iter().flat_map(|line| ["-e".to_string(), line.clone()]).collect();
    args.extend([timeout_secs.to_string(), message.to_string()]);
    args.extend(icon.map(|p| p.to_string_lossy().into_owned()));
    args
}

/// The title comes first in `argv`, so the message is never read as an option.
pub(crate) fn notice_args(message: &str) -> Vec<String> {
    let script = ["on run argv", "display notification (item 2 of argv) with title (item 1 of argv)", "end run"];
    let mut args: Vec<String> = script.iter().flat_map(|line| ["-e".to_string(), line.to_string()]).collect();
    args.extend(["darkmux".to_string(), message.to_string()]);
    args
}

/// `None`: it did not start or end.
pub(crate) fn dialog_run_answer(out: Option<std::process::Output>) -> crate::AllowAnswer {
    match out {
        Some(out) => dialog_answer(out.status.success(), &String::from_utf8_lossy(&out.stdout), &String::from_utf8_lossy(&out.stderr)),
        None => crate::AllowAnswer::NoDialog("osascript did not start or did not end".to_string()),
    }
}

/// Empty when it gave up. A failure means no window server, or a dismissal: no answer was given.
pub(crate) fn dialog_answer(succeeded: bool, stdout: &str, stderr: &str) -> crate::AllowAnswer {
    if succeeded {
        return crate::answer_from_button(stdout);
    }
    crate::AllowAnswer::NoDialog(format!("osascript: {}", stderr.trim()))
}

/// It writes to stderr.
#[cfg(target_os = "macos")]
pub(crate) fn codesign_display(pid: u32) -> Result<String, String> {
    let out = std::process::Command::new("/usr/bin/codesign")
        .args(["-d", "--verbose=2", &pid.to_string()])
        .current_dir("/")
        .output()
        .map_err(|e| format!("running codesign: {e}"))?;
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    match out.status.success() {
        true => Ok(said),
        false => Err(format!("codesign: {}", said.trim())),
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn codesign_display(_pid: u32) -> Result<String, String> {
    Err("no codesign on this machine".to_string())
}

#[cfg(target_os = "macos")]
pub(crate) fn codesign_verify(pid: u32, requirement: &str) -> Result<(), String> {
    let out = std::process::Command::new("/usr/bin/codesign")
        .args(["--verify", "--strict", &format!("-R={requirement}"), &pid.to_string()])
        .current_dir("/")
        .output()
        .map_err(|e| format!("running codesign: {e}"))?;
    match out.status.success() {
        true => Ok(()),
        false => Err(String::from_utf8_lossy(&out.stderr).trim().to_string()),
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn codesign_verify(_pid: u32, _requirement: &str) -> Result<(), String> {
    Err("no codesign on this machine".to_string())
}

/// The code on disk (an app bundle, with its sealed resources), not a running process.
#[cfg(target_os = "macos")]
pub(crate) fn codesign_verify_path(path: &std::path::Path, requirement: &str) -> Result<(), String> {
    let out = std::process::Command::new("/usr/bin/codesign")
        .args(["--verify", "--strict", &format!("-R={requirement}"), "--"])
        .arg(path)
        .current_dir("/")
        .output()
        .map_err(|e| format!("running codesign: {e}"))?;
    match out.status.success() {
        true => Ok(()),
        false => Err(String::from_utf8_lossy(&out.stderr).trim().to_string()),
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn codesign_verify_path(_path: &std::path::Path, _requirement: &str) -> Result<(), String> {
    Err("no codesign on this machine".to_string())
}

#[cfg(target_os = "macos")]
pub(crate) fn process_path(pid: u32) -> Result<std::path::PathBuf, String> {
    use std::os::unix::ffi::OsStrExt;
    let pid = libc::c_int::try_from(pid).map_err(|_| "no such process".to_string())?;
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: `buf` is writable for the length passed, and the kernel writes
    // at most that many bytes, returning how many it wrote (0 or less: none).
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    match usize::try_from(n) {
        Ok(n) if n > 0 && n <= buf.len() => Ok(std::ffi::OsStr::from_bytes(&buf[..n]).into()),
        _ => Err("the kernel names no executable for that process".to_string()),
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn process_path(_pid: u32) -> Result<std::path::PathBuf, String> {
    Err("no process paths on this machine".to_string())
}

/// Past about 4095 bytes `security -i` cuts a line and runs the rest as another command: #3400.
const SECURITY_LINE_MAX: usize = 2048;

/// A long line or a line break would run as several commands. The refusal never names the secret: #3400.
pub(crate) fn security_store_line(item: &str, account: &str, secret: &str) -> Result<String, String> {
    let line = format!("add-generic-password -U -a \"{account}\" -s {item} -w \"{secret}\"\n");
    if line.len() > SECURITY_LINE_MAX || line.trim_end_matches('\n').contains(['\n', '\r']) {
        return Err("the keychain command would not be one short line, so it was not run".to_string());
    }
    Ok(line)
}

/// Its stderr is never read: `security` can echo the command, secret and all.
#[cfg(target_os = "macos")]
fn security_interactive(line: &str) -> Result<(), String> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = Command::new("security")
        .arg("-i")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("running `security`: {e}"))?;
    child.stdin.take().expect("piped").write_all(line.as_bytes()).map_err(|e| e.to_string())?;
    let status = child.wait().map_err(|e| e.to_string())?;
    if !status.success() {
        return Err(format!("`security` exited with {status}"));
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn security_interactive(_line: &str) -> Result<(), String> {
    Err("there is no login keychain on this machine".to_string())
}

#[cfg(target_os = "macos")]
fn command_stdout(cmd: &str, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new(cmd).args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(not(target_os = "macos"))]
fn command_stdout(_cmd: &str, _args: &[&str]) -> Option<String> {
    None
}

/// It exits 1 with no output when nothing listens: an empty answer, not a failure.
#[cfg(target_os = "macos")]
fn lsof_listen_pids(port: u16) -> Option<String> {
    lsof_listen_with(std::path::Path::new("/usr/sbin/lsof"), port, LSOF_BOUND)
}

/// Runs under the endpoint lock, so an lsof hung on a stuck mount must be no answer, not a wait: #3769.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn lsof_listen_with(program: &std::path::Path, port: u16, bound: std::time::Duration) -> Option<String> {
    let mut cmd = std::process::Command::new(program);
    cmd.args(["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN", "-Fp"]).current_dir("/");
    let out = crate::output_within(cmd, bound)?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    match out.status.code() {
        Some(0) => Some(stdout),
        Some(1) if stdout.trim().is_empty() && out.stderr.is_empty() => Some(String::new()),
        _ => None,
    }
}

#[cfg(not(target_os = "macos"))]
fn lsof_listen_pids(_port: u16) -> Option<String> {
    None
}

/// Compiled on every OS so its parsing is tested everywhere.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) mod libproc {
    /// Measured with clang's `sizeof` on macOS 26.6. If a later macOS grows the struct, the kernel refuses this
    /// buffer and every Seatbelt dispatch holding a socket is stopped; re-measure then: #3565.
    pub(crate) const SOCKET_FDINFO_SIZE: usize = 792;

    /// `None` for any other socket.
    pub(crate) fn listener_in_fdinfo(info: &[u8], pid: u32, scope_name: impl Fn(u32) -> Option<String>) -> Option<(u16, crate::PortListener)> {
        let int = |at: usize| info.get(at..at + 4).map(|b| i32::from_ne_bytes([b[0], b[1], b[2], b[3]]));
        if info.len() < SOCKET_FDINFO_SIZE || int(SOI_KIND)? != SOCKINFO_TCP || int(TCPSI_STATE)? != TSI_S_LISTEN {
            return None;
        }
        let port = u16::from_be_bytes([info[INSI_LPORT], info[INSI_LPORT + 1]]);
        let vflag = info[INSI_VFLAG];
        let (addr, scope) = if vflag & INI_IPV6 != 0 {
            let (v6, index) = local_v6(info);
            (std::net::IpAddr::V6(v6), index.and_then(scope_name))
        } else if vflag & INI_IPV4 != 0 {
            let b = &info[INSI_LADDR4..INSI_LADDR4 + 4];
            (std::net::IpAddr::from([b[0], b[1], b[2], b[3]]), None)
        } else {
            return None;
        };
        Some((port, crate::PortListener { addr: Some(addr), text: addr.to_string(), scope, pid: Some(pid) }))
    }

    /// `(own, other)`; `None` for any socket that is not an ESTABLISHED TCP connection.
    pub(crate) fn connection_in_fdinfo(info: &[u8]) -> Option<(std::net::SocketAddr, std::net::SocketAddr)> {
        let int = |at: usize| info.get(at..at + 4).map(|b| i32::from_ne_bytes([b[0], b[1], b[2], b[3]]));
        if info.len() < SOCKET_FDINFO_SIZE || int(SOI_KIND)? != SOCKINFO_TCP || int(TCPSI_STATE)? != TSI_S_ESTABLISHED {
            return None;
        }
        let port = |at: usize| u16::from_be_bytes([info[at], info[at + 1]]);
        let addr = |v6: usize, v4: usize| -> Option<std::net::IpAddr> {
            let vflag = info[INSI_VFLAG];
            if vflag & INI_IPV6 != 0 {
                let mut octets = [0u8; 16];
                octets.copy_from_slice(&info[v6..v6 + 16]);
                Some(std::net::Ipv6Addr::from(octets).into())
            } else {
                (vflag & INI_IPV4 != 0).then(|| std::net::IpAddr::from([info[v4], info[v4 + 1], info[v4 + 2], info[v4 + 3]]))
            }
        };
        let own = std::net::SocketAddr::new(addr(INSI_LADDR6, INSI_LADDR4)?, port(INSI_LPORT));
        let other = std::net::SocketAddr::new(addr(INSI_FADDR6, INSI_FADDR4)?, port(INSI_FPORT));
        Some((own, other))
    }

    /// A descriptor that is gone or cannot be read is skipped (a busy process tears some down mid-read), so
    /// every end named is one it holds: #3660.
    pub(crate) fn connection_ends_in_records(
        fds: &[i32],
        mut read: impl FnMut(i32, &mut [u8]) -> (i32, i32),
        local: std::net::SocketAddr,
    ) -> Vec<std::net::SocketAddr> {
        let canonical = |a: std::net::SocketAddr| std::net::SocketAddr::new(a.ip().to_canonical(), a.port());
        let mut ends = Vec::new();
        for &fd in fds {
            let mut info = vec![0u8; SOCKET_FDINFO_SIZE];
            let (got, errno) = read(fd, &mut info);
            if libproc_read(got, Some(SOCKET_FDINFO_SIZE as i32), errno) != LibprocRead::Read {
                continue;
            }
            if let Some((own, _)) = connection_in_fdinfo(&info).filter(|(_, other)| canonical(*other) == canonical(local)) {
                ends.push(canonical(own));
            }
        }
        ends
    }

    /// Offsets in `struct socket_fdinfo` (`<sys/proc_info.h>`), measured with clang's `offsetof` on macOS 26.6.
    /// Each `insi_` port is in network order; the ones ending in 4 are the IPv4 form of the address: #3565.
    const SOI_KIND: usize = 256;
    const INSI_FPORT: usize = 264;
    const INSI_LPORT: usize = 268;
    const INSI_VFLAG: usize = 288;
    const INSI_FADDR6: usize = 296;
    const INSI_FADDR4: usize = 308;
    const INSI_LADDR6: usize = 312;
    const INSI_LADDR4: usize = 324;
    const IN6_IFINDEX: usize = 340;
    const TCPSI_STATE: usize = 344;
    /// `soi_kind`, `tcpsi_state` and `insi_vflag` values.
    const SOCKINFO_TCP: i32 = 2;
    const TSI_S_LISTEN: i32 = 1;
    const TSI_S_ESTABLISHED: i32 = 4;
    const INI_IPV4: u8 = 1;
    const INI_IPV6: u8 = 2;

    /// The kernel embeds a link-local address's interface index in its second 16-bit word (cleared here, as
    /// `lsof` does), or else in `in6_ifindex`.
    fn local_v6(info: &[u8]) -> (std::net::Ipv6Addr, Option<u32>) {
        let mut octets = [0u8; 16];
        octets.copy_from_slice(&info[INSI_LADDR6..INSI_LADDR6 + 16]);
        if !(octets[0] == 0xfe && octets[1] & 0xc0 == 0x80) {
            return (octets.into(), None);
        }
        let embedded = u16::from_be_bytes([octets[2], octets[3]]);
        octets[2..4].fill(0);
        let index = if embedded != 0 { embedded } else { u16::from_ne_bytes([info[IN6_IFINDEX], info[IN6_IFINDEX + 1]]) };
        (octets.into(), (index != 0).then_some(u32::from(index)))
    }

    /// In `<sys/proc_info.h>`; the libc crate does not name them.
    pub(crate) const PROC_PIDLISTFDS: i32 = 1;
    pub(crate) const PROC_PIDFDSOCKETINFO: i32 = 3;

    /// `Gone`: it exited, or closed the descriptor or reused it for a file since it was listed.
    #[derive(Debug, PartialEq, Eq)]
    pub(crate) enum LibprocRead {
        Read,
        Gone,
        Unreadable,
    }

    /// `got` is 0 on failure, and `errno` was cleared before the call: 0 bytes with no error is an empty answer.
    pub(crate) fn libproc_read(got: i32, want: Option<i32>, errno: i32) -> LibprocRead {
        const ESRCH: i32 = 3;
        const EBADF: i32 = 9;
        const ENOTSOCK: i32 = 38;
        match (got, errno) {
            (g, _) if g > 0 && want.is_none_or(|w| g == w) => LibprocRead::Read,
            (0, 0) if want.is_none() => LibprocRead::Read,
            (g, ESRCH | EBADF | ENOTSOCK) if g <= 0 => LibprocRead::Gone,
            _ => LibprocRead::Unreadable,
        }
    }

    /// `None` once one read is refused, never a partial answer. A descriptor gone since it was listed is
    /// skipped: #3559.
    pub(crate) fn listeners_in_records(
        pid: u32,
        fds: &[i32],
        mut read: impl FnMut(i32, &mut [u8]) -> (i32, i32),
        scope_name: impl Fn(u32) -> Option<String>,
    ) -> Option<Vec<(u16, crate::PortListener)>> {
        let mut held = Vec::new();
        for &fd in fds {
            let mut info = vec![0u8; SOCKET_FDINFO_SIZE];
            let (got, errno) = read(fd, &mut info);
            match libproc_read(got, Some(SOCKET_FDINFO_SIZE as i32), errno) {
                LibprocRead::Read => held.extend(listener_in_fdinfo(&info, pid, &scope_name)),
                LibprocRead::Gone => {}
                LibprocRead::Unreadable => return None,
            }
        }
        Some(held)
    }

    /// `entries` are `(fd, type)`. Empty for a process that has exited, `None` when the list was refused.
    pub(crate) fn socket_fds_in(got: i32, errno: i32, entries: &[(i32, u32)]) -> Option<Vec<i32>> {
        /// `PROX_FDTYPE_SOCKET`, and the size of one `struct proc_fdinfo`.
        const SOCKET: u32 = 2;
        const ENTRY: usize = 8;
        match libproc_read(got, None, errno) {
            LibprocRead::Read => {}
            LibprocRead::Gone => return Some(Vec::new()),
            LibprocRead::Unreadable => return None,
        }
        let listed = usize::try_from(got).unwrap_or(0) / ENTRY;
        Some(entries.iter().take(listed).filter(|(_, kind)| *kind == SOCKET).map(|(fd, _)| *fd).collect())
    }
}

#[cfg(target_os = "macos")]
use libproc::{connection_ends_in_records, listeners_in_records, socket_fds_in, PROC_PIDFDSOCKETINFO, PROC_PIDLISTFDS};

/// `(pid, ppid, pgid, sid)` of every process this user can read.
#[cfg(target_os = "macos")]
fn process_table() -> Option<Vec<(u32, u32, u32, u32)>> {
    // SAFETY: a null buffer asks for the number of pids.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    let mut pids: Vec<libc::pid_t> = vec![0; usize::try_from(count).ok()?.max(1) * 2];
    // SAFETY: `pids` holds as many bytes as the size given.
    let got = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int) };
    // A full buffer may have left some out: no answer, never a partial one.
    let got = usize::try_from(got).ok().filter(|g| *g > 0 && *g < pids.len())?;
    Some(pids[..got].iter().filter_map(|&pid| bsd_ids(pid)).collect())
}

/// `(pid, ppid, pgid, sid)`.
#[cfg(target_os = "macos")]
fn bsd_ids(pid: libc::pid_t) -> Option<(u32, u32, u32, u32)> {
    // SAFETY: a plain C struct of integers, all-zero is a valid value.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: `info` is a `proc_bsdinfo` of `size` bytes.
    let got = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&mut info as *mut libc::proc_bsdinfo).cast(), size) };
    // SAFETY: a plain query of a pid.
    let sid = u32::try_from(unsafe { libc::getsid(pid) }).ok()?;
    (pid > 0 && got == size).then_some((info.pbi_pid, info.pbi_ppid, info.pbi_pgid, sid))
}

/// Empty when it exited since it was listed; `None` when its files cannot be read.
#[cfg(target_os = "macos")]
pub(crate) fn listeners_held_by_pid(pid: u32) -> Option<Vec<(u16, crate::PortListener)>> {
    let p = libc::pid_t::try_from(pid).ok()?;
    let read = |fd: i32, info: &mut [u8]| {
        clear_errno();
        // SAFETY: `info` holds as many bytes as the size given.
        let got = unsafe { libc::proc_pidfdinfo(p, fd, PROC_PIDFDSOCKETINFO, info.as_mut_ptr().cast(), info.len() as libc::c_int) };
        (got, errno())
    };
    listeners_in_records(pid, &socket_fds(p)?, read, interface_name)
}

/// Empty when it exited since it was named; `None` when its descriptors cannot be listed.
#[cfg(target_os = "macos")]
pub(crate) fn connection_ends_held_by_pid(pid: u32, local: std::net::SocketAddr) -> Option<Vec<std::net::SocketAddr>> {
    let p = libc::pid_t::try_from(pid).ok()?;
    let read = |fd: i32, info: &mut [u8]| {
        clear_errno();
        // SAFETY: `info` holds as many bytes as the size given.
        let got = unsafe { libc::proc_pidfdinfo(p, fd, PROC_PIDFDSOCKETINFO, info.as_mut_ptr().cast(), info.len() as libc::c_int) };
        (got, errno())
    };
    Some(connection_ends_in_records(&socket_fds(p)?, read, local))
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn connection_ends_held_by_pid(_pid: u32, _local: std::net::SocketAddr) -> Option<Vec<std::net::SocketAddr>> {
    None
}

/// Empty when it has exited; `None` when they cannot be read.
#[cfg(target_os = "macos")]
fn socket_fds(pid: libc::pid_t) -> Option<Vec<i32>> {
    let entry = std::mem::size_of::<libc::proc_fdinfo>();
    // SAFETY: a null buffer asks for the size the list needs.
    let need = unsafe { libc::proc_pidinfo(pid, PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    let mut fds = vec![libc::proc_fdinfo { proc_fd: 0, proc_fdtype: 0 }; usize::try_from(need).unwrap_or(0) / entry + 16];
    clear_errno();
    // SAFETY: `fds` holds as many bytes as the size given.
    let got = unsafe { libc::proc_pidinfo(pid, PROC_PIDLISTFDS, 0, fds.as_mut_ptr().cast(), (fds.len() * entry) as libc::c_int) };
    let errno = errno();
    socket_fds_in(got, errno, &fds.iter().map(|f| (f.proc_fd, f.proc_fdtype)).collect::<Vec<_>>())
}

/// Such as `lo0`.
#[cfg(target_os = "macos")]
fn interface_name(index: u32) -> Option<String> {
    // IFNAMSIZ on macOS.
    let mut buf = [0 as libc::c_char; 16];
    // SAFETY: `buf` is IFNAMSIZ bytes, what `if_indextoname` writes at most.
    let name = unsafe { libc::if_indextoname(index, buf.as_mut_ptr()) };
    // SAFETY: on success, a NUL-terminated name in `buf`.
    (!name.is_null()).then(|| unsafe { std::ffi::CStr::from_ptr(name) }.to_string_lossy().into_owned())
}

#[cfg(target_os = "macos")]
fn clear_errno() {
    // SAFETY: this thread's errno slot.
    unsafe { *libc::__error() = 0 };
}

#[cfg(target_os = "macos")]
fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

#[cfg(not(target_os = "macos"))]
fn process_table() -> Option<Vec<(u32, u32, u32, u32)>> {
    None
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn listeners_held_by_pid(_pid: u32) -> Option<Vec<(u16, crate::PortListener)>> {
    None
}

/// Past this, no answer.
const NETSTAT_BOUND: std::time::Duration = std::time::Duration::from_secs(5);

#[cfg(target_os = "macos")]
fn netstat_tcp() -> Option<String> {
    let mut cmd = std::process::Command::new("/usr/sbin/netstat");
    cmd.args(["-anv", "-p", "tcp"]).current_dir("/");
    let out = crate::output_within(cmd, NETSTAT_BOUND)?;
    netstat_answer(out.status.code(), &String::from_utf8_lossy(&out.stdout))
}

#[cfg(not(target_os = "macos"))]
fn netstat_tcp() -> Option<String> {
    let _ = NETSTAT_BOUND;
    None
}

/// Only an exit of 0 is an answer.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn netstat_answer(code: Option<i32>, stdout: &str) -> Option<String> {
    (code == Some(0)).then(|| stdout.to_string())
}

#[cfg(target_os = "macos")]
fn lsof_established(port: u16) -> Option<String> {
    lsof_established_with(std::path::Path::new("/usr/sbin/lsof"), port, LSOF_BOUND)
}

/// Exit 1 with no output is "none".
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn lsof_established_with(program: &std::path::Path, port: u16, bound: std::time::Duration) -> Option<String> {
    let mut cmd = std::process::Command::new(program);
    cmd.args(["-nP", &format!("-iTCP:{port}"), "-sTCP:ESTABLISHED", "-Fpn"]).current_dir("/");
    let out = crate::output_within(cmd, bound)?;
    match out.status.code() {
        Some(0 | 1) => Some(String::from_utf8_lossy(&out.stdout).into_owned()),
        _ => None,
    }
}

/// One that hangs (a stuck mount it waits on) is no answer, never a wait without end: #3769.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) const LSOF_BOUND: std::time::Duration = NETSTAT_BOUND;

#[cfg(not(target_os = "macos"))]
fn lsof_established(_port: u16) -> Option<String> {
    None
}

/// `history` is read only when there is a version.
pub(crate) fn macos_release(version: &str, history: impl FnOnce() -> String) -> Option<crate::OsRelease> {
    let version = version.trim();
    if version.is_empty() {
        return None;
    }
    Some(crate::OsRelease { installed_at_unix_ms: macos_installed_at(&history(), version), name: format!("macOS {version}") })
}

/// The newest `install_date` of `system_profiler SPInstallHistoryDataType -json`'s `macOS <version>` items,
/// by scanning: this crate parses no JSON otherwise.
pub(crate) fn macos_installed_at(json: &str, version: &str) -> Option<u64> {
    let want = format!("macOS {version}");
    json.split('{')
        .filter(|item| string_field(item, "_name").as_deref() == Some(want.as_str()))
        .filter_map(|item| crate::dates::rfc3339_utc_ms(&string_field(item, "install_date")?))
        .max()
}

/// No unescaping: the dates and names here have no escapes.
fn string_field(item: &str, key: &str) -> Option<String> {
    let at = item.find(&format!("\"{key}\""))? + key.len() + 2;
    let rest = item[at..].trim_start().strip_prefix(':')?.trim_start().strip_prefix('"')?;
    Some(rest[..rest.find('"')?].to_string())
}

#[cfg(target_os = "macos")]
fn kinfo_start_stamp(pid: u32) -> Option<u64> {
    // The libc crate has no `kinfo_proc` for Apple targets. Its first member is a union whose `timeval` arm is
    // `p_starttime`: `tv_sec` (i64) at 0, `tv_usec` (i32) at 8: #2917.
    let pid = libc::pid_t::try_from(pid).ok()?;
    let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];
    let mut len: libc::size_t = 0;
    // SAFETY: a null destination with a valid `len` pointer is sysctl's
    // documented "how big is it" probe.
    let rc = unsafe {
        libc::sysctl(mib.as_mut_ptr(), mib.len() as libc::c_uint, std::ptr::null_mut(), &mut len, std::ptr::null_mut(), 0)
    };
    if rc != 0 || len < 16 {
        return None;
    }
    // u64 words so the i64 at offset 0 is aligned.
    let mut buf = vec![0u64; len.div_ceil(8)];
    let mut got = buf.len() * 8;
    // SAFETY: `buf` is at least the `len` bytes `got` states; the return value and filled length
    // are checked before anything is read.
    let rc = unsafe {
        libc::sysctl(mib.as_mut_ptr(), mib.len() as libc::c_uint, buf.as_mut_ptr().cast(), &mut got, std::ptr::null_mut(), 0)
    };
    // A pid with no process answers rc 0 with nothing filled in.
    if rc != 0 || got < 16 {
        return None;
    }
    let head: Vec<u8> = buf[..2].iter().flat_map(|w| w.to_ne_bytes()).collect();
    let sec = i64::from_ne_bytes(head[0..8].try_into().ok()?);
    let usec = i32::from_ne_bytes(head[8..12].try_into().ok()?);
    if sec <= 0 || usec < 0 {
        return None;
    }
    Some((sec as u64).saturating_mul(1_000_000).saturating_add(usec as u64))
}

#[cfg(not(target_os = "macos"))]
fn kinfo_start_stamp(_pid: u32) -> Option<u64> {
    None
}

/// `rusage_info_v0` is a frozen ABI: later flavors only append fields. Called directly, since a subprocess
/// per process would slow the gather it observes: #1821.
#[cfg(target_os = "macos")]
fn phys_footprint(pid: u32) -> Option<u64> {
    #[repr(C)]
    #[derive(Default)]
    struct RUsageInfoV0 {
        uuid: [u8; 16],
        user_time: u64,
        system_time: u64,
        pkg_idle_wkups: u64,
        interrupt_wkups: u64,
        pageins: u64,
        wired_size: u64,
        resident_size: u64,
        phys_footprint: u64,
        proc_start_abstime: u64,
        proc_exit_abstime: u64,
    }
    unsafe extern "C" {
        fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut std::ffi::c_void) -> i32;
    }
    let mut buf = RUsageInfoV0::default();
    // SAFETY: `buf` is a `#[repr(C)]` mirror of `rusage_info_v0`, and the callee writes only within it.
    // A dead or unreadable pid returns non-zero, and then `buf` is not read.
    let Ok(pid) = i32::try_from(pid) else { return None };
    let rc = unsafe { proc_pid_rusage(pid, 0, (&raw mut buf).cast()) };
    (rc == 0).then_some(buf.phys_footprint)
}

#[cfg(not(target_os = "macos"))]
fn phys_footprint(_pid: u32) -> Option<u64> {
    None
}

/// Leaves the access list of a file with a second name, which may be outside the folder being deleted. A file that
/// was immutable could not have got that second name: #3774.
#[cfg(target_os = "macos")]
fn clear_flags_and_access_list(path: &std::path::Path) {
    use std::os::macos::fs::MetadataExt;
    use std::os::unix::{ffi::OsStrExt, fs::MetadataExt as _};
    const ACL_TYPE_EXTENDED: std::ffi::c_int = 0x100;
    const LOCKS: u32 = libc::UF_IMMUTABLE | libc::UF_APPEND;
    unsafe extern "C" {
        fn lchflags(path: *const std::ffi::c_char, flags: u32) -> std::ffi::c_int;
        fn acl_init(count: std::ffi::c_int) -> *mut std::ffi::c_void;
        fn acl_set_link_np(path: *const std::ffi::c_char, kind: std::ffi::c_int, acl: *mut std::ffi::c_void) -> std::ffi::c_int;
        fn acl_free(acl: *mut std::ffi::c_void) -> std::ffi::c_int;
    }
    let (Ok(meta), Ok(name)) = (std::fs::symlink_metadata(path), std::ffi::CString::new(path.as_os_str().as_bytes())) else { return };
    if meta.st_flags() & LOCKS != 0 {
        // SAFETY: `name` is a valid C string for the call.
        unsafe { lchflags(name.as_ptr(), meta.st_flags() & !LOCKS) };
    }
    if meta.is_dir() || meta.nlink() == 1 {
        // SAFETY: `name` is a valid C string; an empty list from `acl_init` is used and freed once, unless null.
        unsafe {
            let empty = acl_init(1);
            if !empty.is_null() {
                acl_set_link_np(name.as_ptr(), ACL_TYPE_EXTENDED, empty);
                acl_free(empty);
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn clear_flags_and_access_list(_path: &std::path::Path) {}

#[cfg(target_os = "macos")]
fn sysctl_memsize() -> Option<String> {
    let out = std::process::Command::new("sysctl")
        .args(["-n", "hw.memsize"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(not(target_os = "macos"))]
fn sysctl_memsize() -> Option<String> {
    None
}

/// From `key: value` lines.
pub(crate) fn sysctl_value<'a>(output: &'a str, key: &str) -> Option<&'a str> {
    output.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix(':')).map(str::trim).filter(|v| !v.is_empty())
}

/// Level 0 first. Empty when any level is unread: part of a machine is not its config.
pub(crate) fn perf_levels_from_sysctl(output: &str, levels: usize) -> Vec<(String, u32)> {
    (0..levels)
        .map(|i| {
            let name = sysctl_value(output, &format!("hw.perflevel{i}.name"))?;
            let cores = sysctl_value(output, &format!("hw.perflevel{i}.physicalcpu"))?.parse::<u32>().ok()?;
            (cores > 0).then(|| (name.to_string(), cores))
        })
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default()
}

/// From `"gpu-core-count" = 40`.
pub(crate) fn gpu_cores_from_ioreg(output: &str) -> Option<u32> {
    output.lines().find_map(|l| l.trim().strip_prefix("\"gpu-core-count\" = ")?.trim().parse().ok()).filter(|n| *n > 0)
}

pub(crate) fn parse_memsize(output: &str) -> Option<u64> {
    output.trim().parse().ok()
}

#[cfg(target_os = "macos")]
fn sysctl_brand_string() -> Option<String> {
    let out = std::process::Command::new("sysctl")
        .args(["-n", "machdep.cpu.brand_string"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(not(target_os = "macos"))]
fn sysctl_brand_string() -> Option<String> {
    None
}

pub(crate) fn parse_brand_string(output: &str) -> Option<String> {
    let s = output.trim();
    (!s.is_empty()).then(|| s.to_string())
}

#[cfg(target_os = "macos")]
fn ioreg_platform_expert() -> Option<String> {
    let out = std::process::Command::new("ioreg")
        .args(["-rd1", "-c", "IOPlatformExpertDevice"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(not(target_os = "macos"))]
fn ioreg_platform_expert() -> Option<String> {
    None
}

pub(crate) fn parse_io_platform_uuid(ioreg_output: &str) -> Option<String> {
    parse_io_platform_value(ioreg_output, "IOPlatformUUID")
}

/// The quoted key is matched, so a sibling like `"IOPlatformUUIDExtra"` can't match.
pub(crate) fn parse_io_platform_value(ioreg_output: &str, key: &str) -> Option<String> {
    let quoted = format!("\"{key}\"");
    let line = ioreg_output.lines().find(|l| l.contains(&quoted))?;
    let eq = line.find('=')?;
    crate::trimmed(line[eq + 1..].trim().trim_matches('"'))
}

fn scutil_get(key: &str) -> Option<String> {
    run_trimmed("scutil", &["--get", key])
}

/// `None` when it fails or says nothing.
#[cfg(target_os = "macos")]
fn run_trimmed(program: &str, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new(program).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    crate::trimmed(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(not(target_os = "macos"))]
fn run_trimmed(_program: &str, _args: &[&str]) -> Option<String> {
    None
}

/// `None` when the kernel has no such name or the read fails.
#[cfg(target_os = "macos")]
fn sysctl_bytes(name: &str) -> Option<Vec<u8>> {
    let name = std::ffi::CString::new(name).ok()?;
    // Every value read here is an integer or `struct xsw_usage` (32 bytes).
    let mut buf = [0u8; 64];
    let mut len: libc::size_t = buf.len();
    // SAFETY: `buf` is `len` bytes, `len` says so, and the kernel writes at most that many; the return
    // value is checked before anything is read.
    let rc = unsafe { libc::sysctlbyname(name.as_ptr(), buf.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0) };
    (rc == 0 && len <= buf.len()).then(|| buf[..len].to_vec())
}

#[cfg(not(target_os = "macos"))]
fn sysctl_bytes(_name: &str) -> Option<Vec<u8>> {
    None
}

/// 4 or 8 native-endian bytes.
pub(crate) fn uint_from_sysctl(bytes: &[u8]) -> Option<u64> {
    match bytes.len() {
        4 => Some(u64::from(u32::from_ne_bytes(bytes.try_into().ok()?))),
        8 => Some(u64::from_ne_bytes(bytes.try_into().ok()?)),
        _ => None,
    }
}

/// Each `None` when the kernel did not answer it.
#[derive(Debug, Clone)]
pub(crate) struct PressureSysctls {
    pub(crate) level: Option<u64>,
    /// `struct xsw_usage`, as read.
    pub(crate) swapusage: Option<Vec<u8>>,
    /// `vm.compressor.segment.total` and `.limit`.
    pub(crate) segments: (Option<u64>, Option<u64>),
    /// `vm.compressor.pages_compressed` and `.pages_compressed_limit`.
    pub(crate) pages: (Option<u64>, Option<u64>),
}

/// `None` when the kernel answered none of them.
pub(crate) fn pressure_from_sysctls(raw: &PressureSysctls) -> Option<crate::MemoryPressure> {
    let level = raw.level.and_then(pressure_level_from);
    let swap = raw.swapusage.as_deref().and_then(swap_from_xsw_usage);
    let compressor_pct = fuller_pct(&[raw.segments, raw.pages]);
    if level.is_none() && swap.is_none() && compressor_pct.is_none() {
        return None;
    }
    Some(crate::MemoryPressure {
        level,
        swap_used_bytes: swap.map(|(used, _)| used),
        swap_free_bytes: swap.map(|(_, free)| free),
        compressor_pct,
        compressor_segments_pct: fuller_pct(&[raw.segments]),
    })
}

/// The kernel's `kVMPressure*` values. Any other is no reading, never "normal".
pub(crate) fn pressure_level_from(raw: u64) -> Option<crate::PressureLevel> {
    match raw {
        1 => Some(crate::PressureLevel::Normal),
        2 => Some(crate::PressureLevel::Warning),
        4 => Some(crate::PressureLevel::Critical),
        _ => None,
    }
}

/// `struct xsw_usage` starts with `xsu_total`, `xsu_avail` and `xsu_used`, each a u64.
pub(crate) fn swap_from_xsw_usage(bytes: &[u8]) -> Option<(u64, u64)> {
    let word = |i: usize| bytes.get(i * 8..i * 8 + 8).and_then(|b| b.try_into().ok()).map(u64::from_ne_bytes);
    let (_total, avail, used) = (word(0)?, word(1)?, word(2)?);
    Some((used, avail))
}

/// Of `(used, limit)` pairs, capped at 100. A pair with a figure missing or a zero limit is skipped.
pub(crate) fn fuller_pct(pairs: &[(Option<u64>, Option<u64>)]) -> Option<u8> {
    pairs
        .iter()
        .filter_map(|(used, limit)| match (used, limit) {
            (Some(used), Some(limit)) if *limit > 0 => Some((used.saturating_mul(100) / limit).min(100) as u8),
            _ => None,
        })
        .max()
}

#[cfg(target_os = "macos")]
fn vm_stat() -> Option<String> {
    let out = std::process::Command::new("vm_stat").output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(not(target_os = "macos"))]
fn vm_stat() -> Option<String> {
    None
}

/// 16K on Apple Silicon, 4K on Intel.
#[cfg(target_os = "macos")]
fn page_size() -> Option<u64> {
    let out = std::process::Command::new("pagesize").output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

#[cfg(not(target_os = "macos"))]
fn page_size() -> Option<u64> {
    None
}

/// A missing or unparseable line is unknown, never 0 bytes free: #3769.
pub(crate) fn reclaimable_from_vm_stat(vm_stat: &str, page_size: u64) -> Option<u64> {
    let mut free_pages = None;
    let mut inactive_pages = None;
    for line in vm_stat.lines() {
        if let Some(rest) = line.strip_prefix("Pages free:") {
            free_pages = Some(parse_pages_field(rest)?);
        } else if let Some(rest) = line.strip_prefix("Pages inactive:") {
            inactive_pages = Some(parse_pages_field(rest)?);
        }
    }
    Some((free_pages? + inactive_pages?).saturating_mul(page_size))
}

/// Such as `"   1234567."`.
pub(crate) fn parse_pages_field(s: &str) -> Option<u64> {
    let cleaned: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
    cleaned.parse().ok()
}

pub(crate) fn default_sandbox_given(sandbox_exec_present: bool) -> DefaultSandbox {
    if sandbox_exec_present {
        DefaultSandbox::Seatbelt
    } else {
        DefaultSandbox::Docker
    }
}
