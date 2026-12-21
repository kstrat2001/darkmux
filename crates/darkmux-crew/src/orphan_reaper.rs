//! (#3200) Reaps dispatch and preview (#3456) containers whose host died without its handlers. Only a fully labeled
//! container on this machine and pid namespace whose host is provably gone is killed; fail safe otherwise (#3278).

use crate::bounded_command::{run_bounded, Bounded};
use darkmux_sandbox::{Having, Listed, Query, SandboxHandle};
use std::time::Duration;

/// Contract 4: the reaper touches only containers darkmux names this way.
pub const DISPATCH_CONTAINER_PREFIX: &str = "darkmux-dispatch-";
/// (#3456) Labeled with its host like a dispatch container, and reaped by the same rule under this prefix.
pub const PREVIEW_CONTAINER_PREFIX: &str = "darkmux-preview-";

pub const HOST_PID_LABEL: &str = "darkmux.dispatch.host-pid";
pub const HOST_START_LABEL: &str = "darkmux.dispatch.host-start";
pub const HOST_MACHINE_LABEL: &str = "darkmux.dispatch.host-machine";
pub const HOST_PID_NS_LABEL: &str = "darkmux.dispatch.host-pid-ns";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostIdentity {
    pub pid: u32,
    pub start: u64,
    pub machine: String,
    pub pid_ns: String,
}

impl HostIdentity {
    /// `None` when any part cannot be read: then nothing is labeled and nothing is reaped. Read once per process.
    pub fn this_process() -> Option<HostIdentity> {
        static THIS: std::sync::OnceLock<Option<HostIdentity>> = std::sync::OnceLock::new();
        THIS.get_or_init(|| {
            let pid = std::process::id();
            Some(HostIdentity {
                pid,
                start: darkmux_platform::current().process_start_stamp(pid)?,
                machine: darkmux_hardware::machine_uid()?.to_string(),
                pid_ns: darkmux_platform::current().pid_namespace()?,
            })
        })
        .clone()
    }
}

pub fn host_labels(host: &HostIdentity) -> Vec<String> {
    vec![
        format!("{HOST_PID_LABEL}={}", host.pid),
        format!("{HOST_START_LABEL}={}", host.start),
        format!("{HOST_MACHINE_LABEL}={}", host.machine),
        format!("{HOST_PID_NS_LABEL}={}", host.pid_ns),
    ]
}

/// The machine and pid namespace a container's labels must name for its host pid to mean anything here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalHost {
    pub machine: String,
    pub pid_ns: String,
}

impl LocalHost {
    pub fn this_host() -> Option<LocalHost> {
        Some(LocalHost {
            machine: darkmux_hardware::machine_uid()?.to_string(),
            pid_ns: darkmux_platform::current().pid_namespace()?,
        })
    }
}

/// A label is `None` where absent or unparseable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedContainer {
    pub name: String,
    pub host_pid: Option<u32>,
    pub host_start: Option<u64>,
    pub host_machine: Option<String>,
    pub host_pid_ns: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostLiveness {
    Gone,
    /// `start` is `None` when it could not be read.
    Running { start: Option<u64> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Orphan {
    pub name: String,
    pub host_pid: u32,
}

/// `local` `None` (the reaper cannot place itself) reaps nothing. Rule: #3200.
pub fn orphaned_dispatch_containers(
    listed: &[ListedContainer],
    local: Option<&LocalHost>,
    liveness: impl Fn(u32) -> HostLiveness,
) -> Vec<Orphan> {
    orphaned_containers_named(listed, DISPATCH_CONTAINER_PREFIX, local, liveness)
}

pub fn orphaned_containers_named(
    listed: &[ListedContainer],
    prefix: &str,
    local: Option<&LocalHost>,
    liveness: impl Fn(u32) -> HostLiveness,
) -> Vec<Orphan> {
    let Some(local) = local else {
        return Vec::new();
    };
    listed
        .iter()
        .filter_map(|c| orphan_of(c, prefix, local, &liveness))
        .collect()
}

fn orphan_of(
    c: &ListedContainer,
    prefix: &str,
    local: &LocalHost,
    liveness: &impl Fn(u32) -> HostLiveness,
) -> Option<Orphan> {
    let (pid, start) = local_host_of(c, prefix, local)?;
    host_is_gone(start, liveness(pid)).then(|| Orphan {
        name: c.name.clone(),
        host_pid: pid,
    })
}

fn local_host_of(c: &ListedContainer, prefix: &str, local: &LocalHost) -> Option<(u32, u64)> {
    if !c.name.starts_with(prefix) {
        return None;
    }
    let (pid, start, machine) = (c.host_pid?, c.host_start?, c.host_machine.as_deref()?);
    let pid_ns = c.host_pid_ns.as_deref()?;
    (machine == local.machine && pid_ns == local.pid_ns).then_some((pid, start))
}

/// An unreadable start time is not proof, so it keeps.
fn host_is_gone(labeled_start: u64, now: HostLiveness) -> bool {
    match now {
        HostLiveness::Gone => true,
        HostLiveness::Running { start: Some(now) } => now != labeled_start,
        HostLiveness::Running { start: None } => false,
    }
}

fn host_query(prefix: &str) -> Query {
    Query {
        having: Having::NamePrefix(prefix.to_string()),
        stopped_too: false,
        read: [HOST_PID_LABEL, HOST_START_LABEL, HOST_MACHINE_LABEL, HOST_PID_NS_LABEL]
            .map(String::from)
            .to_vec(),
    }
}

pub fn listed_containers(listed: Vec<Listed>) -> Vec<ListedContainer> {
    listed
        .into_iter()
        .map(|l| {
            let [pid, start, machine, pid_ns]: [Option<String>; 4] =
                l.labels.try_into().unwrap_or_default();
            ListedContainer {
                name: l.handle.id,
                host_pid: pid.and_then(|p| p.parse().ok()),
                host_start: start.and_then(|s| s.parse().ok()),
                host_machine: machine,
                host_pid_ns: pid_ns,
            }
        })
        .collect()
}

/// Only `ESRCH` is gone: `EPERM` is a live process owned by another user.
pub fn host_liveness(pid: u32) -> HostLiveness {
    if !darkmux_types::residency_lease::process_alive(pid) {
        return HostLiveness::Gone;
    }
    HostLiveness::Running {
        start: darkmux_platform::current().process_start_stamp(pid),
    }
}

/// A wedged Docker Desktop must not wedge the reaper thread.
const DOCKER_CALL_BOUND: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub enum ReapTick {
    Listed { reaped: Vec<(Orphan, bool)> },
    ListingUnavailable,
}

pub fn reap_tick(local: Option<&LocalHost>, liveness: impl Fn(u32) -> HostLiveness) -> ReapTick {
    reap_tick_named(DISPATCH_CONTAINER_PREFIX, local, liveness)
}

pub fn reap_tick_named(
    prefix: &str,
    local: Option<&LocalHost>,
    liveness: impl Fn(u32) -> HostLiveness,
) -> ReapTick {
    // (#3112) Every backend this host runs, not only the configured one: a sandbox made before `runtime.sandbox`
    // changed is still this host's to reap.
    let query = host_query(prefix);
    let mut answered = false;
    let mut reaped = Vec::new();
    for backend in darkmux_sandbox::available_backends() {
        let Bounded::Finished { success: true, stdout, .. } = run_bounded(backend.list(&query), DOCKER_CALL_BOUND) else {
            continue;
        };
        answered = true;
        let listed = listed_containers(backend.parse_list(&query, &String::from_utf8_lossy(&stdout)));
        for orphan in orphaned_containers_named(&listed, prefix, local, &liveness) {
            let handle = SandboxHandle { backend: backend.kind(), id: orphan.name.clone() };
            let ok = matches!(run_bounded(backend.kill(&handle), DOCKER_CALL_BOUND), Bounded::Finished { success: true, .. });
            reaped.push((orphan, ok));
        }
    }
    if !answered {
        return ReapTick::ListingUnavailable;
    }
    ReapTick::Listed { reaped }
}

#[cfg(test)]
#[path = "orphan_reaper_tests.rs"]
mod tests;
