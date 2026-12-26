//! Previews in a sandbox on the host: no image and no published port, so the dev server binds host ports itself. Why: #3112.
//! The kernel holds it to its two ports but not to the loopback (#3559); a stop kills only its process group.

use super::{ContainerSpec, PreviewContainers, Recipe};
use crate::client_wire::PreviewStage;
use darkmux_platform::PortListener;
use darkmux_sandbox::toolchain::Toolchain;
use darkmux_sandbox::{BackendKind, SandboxHandle};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

/// darkmux's own toolchains (`managed`) come first on `path_var`. Why: #3561.
pub(crate) fn resolve_toolchain(
    recipe: &Recipe,
    kind: BackendKind,
    workdir: &Path,
    (path_var, home): (&str, Option<&Path>),
    managed: &[darkmux_sandbox::toolchain::Managed],
) -> Result<Toolchain, String> {
    use darkmux_sandbox::toolchain::{resolve, Ask};
    let backend = darkmux_sandbox::backend_of(kind);
    let commands = std::iter::once(recipe.command.as_str()).chain(recipe.install.as_ref().map(|i| i.command.as_str())).collect();
    resolve(&Ask {
        commands,
        workdir: Some(workdir),
        path_var,
        home,
        reads: &|p| backend.host_reads(p),
        managed: managed.to_vec(),
        placed: format!("a preview in {}", darkmux_sandbox::placed_in(kind)),
        runs_with: "`darkmux client serve`",
    })
}

/// Each fetched on first use; one the project does not declare and that cannot be had is skipped. Why: #3561.
fn managed_runtimes(workdir: &Path, stage: &dyn Fn(Option<PreviewStage>)) -> Result<Vec<darkmux_crew::managed_toolchain::Installed>, String> {
    use darkmux_crew::managed_toolchain::{for_sandbox, Note};
    for_sandbox(&[workdir], &darkmux_crew::managed_toolchain::NONE_DECLARED, darkmux_flow::payload::ToolchainUse::Preview, None, &mut |n| {
        if let (Some(line), Note::Unavailable { .. } | Note::Notice { .. }) = (darkmux_crew::managed_toolchain::said(n), n) {
            eprintln!("darkmux client serve: preview of {}: {line}", workdir.display());
        }
        stage(preview_stage(n));
    })
}

/// None once a fetch ended, however it ended, so a preview never sticks at it. Why: #3561.
pub(crate) fn preview_stage(n: &darkmux_crew::managed_toolchain::Note) -> Option<PreviewStage> {
    use darkmux_crew::managed_toolchain::Note;
    match n {
        Note::Fetching { runtime, pin } => Some(PreviewStage::getting(runtime.name, runtime.display, &pin.version.to_string())),
        Note::Ready { .. } | Note::Failed { .. } | Note::Unavailable { .. } | Note::Notice { .. } => None,
    }
}

/// Every address (`0.0.0.0`, `::`) or any other address not on the loopback.
pub(crate) fn beyond_loopback(listeners: &[PortListener]) -> Vec<PortListener> {
    listeners.iter().filter(|l| !l.on_loopback()).cloned().collect()
}

pub(crate) fn exposure_reason(kind: BackendKind, exposed: &[(u16, PortListener)], port: u16, hmr_port: u16) -> String {
    let named: Vec<String> = exposed
        .iter()
        .map(|(on, l)| {
            let at = l.named_at(*on);
            let role = if *on == port { "the app port" } else if *on == hmr_port { "the HMR port" } else { "a port" };
            match l.pid {
                Some(pid) => format!("{at} ({role}, pid {pid})"),
                None => format!("{at} ({role})"),
            }
        })
        .collect();
    format!(
        "stopped the preview: it listened beyond this machine's loopback, on {}. A preview in {} runs on this \
         machine, whose sandbox can hold it to its two ports but not to the loopback (#3559), so darkmux stops one \
         that reaches past it. Bind the dev server to 127.0.0.1 (the recipe's HOST `{{host}}` or `0.0.0.0` is \
         given as 127.0.0.1 here; a `--host 0.0.0.0` in its command is not), and a Vite HMR port too \
         (`server.hmr.host`)",
        named.join(", "),
        darkmux_sandbox::placed_in(kind),
    )
}

/// `None` listeners: unknown.
pub(crate) fn not_ready_reason(kind: BackendKind, port: u16, listeners: Option<&[PortListener]>) -> String {
    let sandbox = darkmux_sandbox::placed_in(kind);
    let v6_loopback = std::net::IpAddr::from(std::net::Ipv6Addr::LOCALHOST);
    match listeners {
        None => format!("the dev server didn't answer on port {port} within 3 minutes; in {sandbox} it must listen on 127.0.0.1:{port}"),
        Some([]) => format!(
            "nothing listens on port {port} after 3 minutes: in {sandbox} the dev server runs on this machine and must \
             listen on 127.0.0.1 at $PORT (the recipe's `{{port}}`), the only port it may bind besides its HMR port"
        ),
        Some(all) if all.iter().all(|l| l.addr == Some(v6_loopback)) => format!(
            "the dev server listens on [::1]:{port} (IPv6 loopback) only; the preview is reached at 127.0.0.1: bind it \
             to 127.0.0.1 (the recipe's HOST `{{host}}`)"
        ),
        Some(_) => format!("the dev server listens on 127.0.0.1:{port} but never answered with a 2xx or 3xx within 3 minutes"),
    }
}

/// From the kernel's socket table, not by process (a forking one races); a second miss is an error. Why: #3112.
pub(crate) fn exposed_in(platform: &dyn darkmux_platform::Platform, kind: BackendKind, ports: [u16; 2]) -> Result<Vec<(u16, PortListener)>, String> {
    let mut exposed = Vec::new();
    for port in ports {
        let Some(all) = platform.tcp_port_listeners(port).or_else(|| platform.tcp_port_listeners(port)) else {
            return Err(format!(
                "stopped the preview: darkmux cannot read what listens on its port {port} here, and a preview in {} \
                 must be watched (its sandbox cannot hold a bind to the loopback, #3559). To run previews in a \
                 container instead, `darkmux config set {} {}`",
                darkmux_sandbox::placed_in(kind),
                darkmux_sandbox::SANDBOX_KEY,
                darkmux_sandbox::setting_value(BackendKind::Docker),
            ));
        };
        exposed.extend(beyond_loopback(&all).into_iter().map(|l| (port, l)));
    }
    Ok(exposed)
}

pub struct OnHost {
    kind: BackendKind,
    backend: &'static dyn darkmux_sandbox::SandboxBackend,
    pub(crate) ports: Mutex<HashMap<String, [u16; 2]>>,
}

const CALL_BOUND: Duration = Duration::from_secs(30);

impl OnHost {
    pub fn new(kind: BackendKind) -> Self {
        OnHost::with_backend(darkmux_sandbox::backend_of(kind))
    }

    pub(crate) fn with_backend(backend: &'static dyn darkmux_sandbox::SandboxBackend) -> Self {
        OnHost { kind: backend.kind(), backend, ports: Mutex::new(HashMap::new()) }
    }

    fn handle(&self, name: &str) -> SandboxHandle {
        SandboxHandle { backend: self.kind, id: name.to_string() }
    }
}

/// Reported, never killed: nothing ties a port's holder to the sandbox once it left its process group. Why: #3112.
pub(crate) fn lingering(platform: &dyn darkmux_platform::Platform, name: &str, ports: [u16; 2]) -> Vec<String> {
    ports
        .iter()
        .flat_map(|&port| platform.tcp_port_listeners(port).unwrap_or_default().into_iter().map(move |l| (port, l)))
        .map(|(port, l)| {
            format!(
                "darkmux client serve: preview sandbox {name} stopped, but {} still listens on its port {port}{}: left running (a process that left the sandbox's process group, or another program on that port)",
                l.text,
                l.pid.map(|p| format!(" (pid {p})")).unwrap_or_default()
            )
        })
        .collect()
}

impl PreviewContainers for OnHost {
    fn kind(&self) -> BackendKind {
        self.kind
    }

    /// No image: the sandbox's name stands in, and the toolchain's identity is what the install fingerprint counts.
    fn image_and_user(&self) -> Result<(String, Option<String>), String> {
        Ok((darkmux_sandbox::setting_value(self.kind).to_string(), None))
    }

    /// Why: #3561.
    fn toolchain(&self, recipe: &Recipe, workdir: &Path, stage: &dyn Fn(Option<PreviewStage>)) -> Result<Toolchain, String> {
        let installed = managed_runtimes(workdir, stage)?;
        let home = std::env::var_os("HOME").map(PathBuf::from).map(|h| h.canonicalize().unwrap_or(h));
        let path = std::env::var("PATH").unwrap_or_default();
        resolve_toolchain(recipe, self.kind, workdir, (&path, home.as_deref()), &darkmux_crew::managed_toolchain::managed(&installed))
    }

    fn host_labels(&self) -> Vec<String> {
        darkmux_crew::orphan_reaper::HostIdentity::this_process()
            .map(|h| darkmux_crew::orphan_reaper::host_labels(&h))
            .unwrap_or_default()
    }

    fn create(&self, spec: &ContainerSpec) -> Result<(), String> {
        use darkmux_crew::bounded_command::{run_bounded, Bounded};
        let (cmd, _) = self.backend.create(&super::preview_policy(spec));
        match run_bounded(cmd, CALL_BOUND) {
            Bounded::Finished { success: true, .. } => {
                self.ports.lock().unwrap().insert(spec.name.clone(), spec.ports);
                Ok(())
            }
            Bounded::Finished { stderr, .. } => {
                let msg = String::from_utf8_lossy(&stderr).trim().to_string();
                if !(msg.contains("sandbox ") && msg.ends_with(" exists")) {
                    self.remove(&spec.name);
                }
                Err(format!("making the preview's sandbox: {msg}"))
            }
            other => {
                // Killed/timed-out create may have left a state dir with `env`; clean it up: #3971.
                self.remove(&spec.name);
                Err(format!("making the preview's sandbox did not finish: {other:?}"))
            }
        }
    }

    fn start(&self, name: &str, log: &Path) -> Result<std::process::Child, String> {
        let out = std::fs::OpenOptions::new().append(true).create(true).open(log).map_err(|e| format!("opening {}: {e}", log.display()))?;
        let err = out.try_clone().map_err(|e| format!("opening {}: {e}", log.display()))?;
        let handle = self.handle(name);
        let mut cmd = self.backend.start(&handle);
        cmd.stdin(std::process::Stdio::null()).stdout(out).stderr(err);
        // No group set: under Seatbelt the launcher leads its own session, and a group leader cannot start one. Why: #3559.
        cmd.spawn().map_err(|e| format!("starting the preview's sandbox: {e}"))
    }

    fn listeners(&self, _name: &str) -> Option<String> {
        None
    }

    fn not_ready_reason(&self, _name: &str, port: u16) -> String {
        not_ready_reason(self.kind, port, darkmux_platform::current().tcp_port_listeners(port).as_deref())
    }

    fn exposed(&self, ports: [u16; 2]) -> Result<Vec<(u16, PortListener)>, String> {
        exposed_in(darkmux_platform::current(), self.kind, ports)
    }

    fn remove(&self, name: &str) {
        use darkmux_crew::bounded_command::run_bounded;
        let quiet = |mut c: std::process::Command| {
            c.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
            c
        };
        let handle = self.handle(name);
        let _ = run_bounded(quiet(self.backend.stop(&handle, Duration::from_secs(5))), CALL_BOUND);
        let _ = run_bounded(quiet(self.backend.remove(&handle)), CALL_BOUND);
        if let Some(ports) = self.ports.lock().unwrap().remove(name) {
            for line in lingering(darkmux_platform::current(), name, ports) {
                eprintln!("{line}");
            }
        }
    }

    fn reap_orphans(&self) -> Vec<String> {
        super::reap_preview_orphans()
    }
}
