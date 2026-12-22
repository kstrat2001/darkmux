//! (#3561) The runtimes darkmux supplies to the host sandboxes it starts: one mechanism, one [`Runtime`] entry each.
//! Required where the project or a lab workload declares one (#3831), best effort otherwise; never a host binary.

pub mod declared;
mod install;
pub mod node;
mod node_version;
mod pins;
pub mod postgres;
pub mod python;

#[cfg(any(test, feature = "test-support"))]
pub mod fixture;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod declared_tests;

#[cfg(test)]
mod postgres_tests;

pub use install::{
    ensure, installed, remove_unpinned, Installed, Note, DOWNLOAD_BOUND, INSTALL_BOUND, MARKER,
    STALE_PARTIAL, UNUSED_FOR, USED, USE_STAMP_EVERY,
};
pub use declared::{Declarations, NONE_DECLARED};
pub use node::NODE;
pub use postgres::POSTGRES;
pub use python::PYTHON;
pub use node_version::{choose, declared_in, unread_package_json, Declared, Request};
pub use pins::{Pin, Version};

use darkmux_flow::payload::{ToolchainPayload, ToolchainUse};
use std::path::Path;

#[derive(Debug)]
pub struct Extra {
    /// Relative to the release folder.
    pub path: &'static str,
    pub content: &'static str,
    /// `(variable, flag)`: `<flag> "<path>"` is appended to the variable in every sandbox that runs the install.
    pub env: Option<(&'static str, &'static str)>,
}

pub struct Runtime {
    /// The pins' `runtime`, the install folder's prefix and the program in its `bin`.
    pub name: &'static str,
    /// How a message names it (`Node`).
    pub display: &'static str,
    pub pins: &'static [Pin],
    pub pick: for<'p> fn(&[&Path], &'p [Pin]) -> Result<&'p Pin, String>,
    /// Node: an `.nvmrc` or `.node-version` naming any version, or a readable `package.json`'s `engines.node`.
    /// A declared runtime is required; an undeclared one is best effort. Why: #3561.
    pub declares: fn(&[&Path]) -> bool,
    pub notice: fn(&[&Path]) -> Option<String>,
    pub extras: &'static [Extra],
    /// (#3831) Off: only a lab workload's declaration supplies it, and nothing is fetched otherwise.
    pub by_default: bool,
    /// (#3832) Probed by a Docker lab run (`node --version`).
    pub version_command: &'static str,
    /// (#3832) Leading numbers that mark a series the evals site keeps apart: Node's major (1), Python's major and minor (2).
    pub series_parts: usize,
    /// (#3834) How many numbers the version `version_command` prints has (PostgreSQL's server: 2).
    pub printed_parts: usize,
    /// (#3834) It runs its own server (PostgreSQL): its sandbox is a local server's.
    pub local_server: bool,
}

impl std::fmt::Debug for Runtime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name)
    }
}

pub const RUNTIMES: &[&Runtime] = &[&NODE, &PYTHON, &POSTGRES];

/// Why: #3846.
pub fn env_names() -> impl Iterator<Item = &'static str> {
    RUNTIMES.iter().flat_map(|r| r.extras.iter().filter_map(|x| x.env.map(|(var, _)| var)))
}

/// (#3429) Covers only the runtimes every sandbox gets by default: a fleet job never declares one (#3831).
pub const FIRST_USE_BOUND: std::time::Duration = first_use_bound(by_default_count(RUNTIMES));

const fn by_default_count(runtimes: &[&Runtime]) -> usize {
    let (mut i, mut n) = (0, 0);
    while i < runtimes.len() {
        if runtimes[i].by_default {
            n += 1;
        }
        i += 1;
    }
    n
}

const fn first_use_bound(runtimes: usize) -> std::time::Duration {
    std::time::Duration::from_secs(INSTALL_BOUND.as_secs() * runtimes as u64)
}

#[derive(Debug, Clone)]
pub struct Source {
    pub pins: Vec<Pin>,
}

impl Source {
    pub fn official(runtime: &Runtime) -> Source {
        Source {
            pins: runtime.pins.to_vec(),
        }
    }

    /// A test build uses [`fixture::source`] instead, so no test reaches the network.
    #[cfg(not(any(test, feature = "test-support")))]
    pub fn configured(runtime: &Runtime) -> Source {
        Source::official(runtime)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn configured(runtime: &Runtime) -> Source {
        fixture::source(runtime)
    }

    pub fn pins_for(&self, platform: &str) -> Vec<Pin> {
        self.pins
            .iter()
            .filter(|p| p.platform == platform)
            .copied()
            .collect()
    }
}

fn way_out() -> String {
    format!(
        "To run in a container instead (its image carries its own runtimes), `darkmux config set {} {}`",
        darkmux_sandbox::SANDBOX_KEY,
        darkmux_sandbox::setting_value(darkmux_sandbox::BackendKind::Docker)
    )
}

pub fn provide(
    runtime: &Runtime,
    platform: Option<&str>,
    root: &Path,
    source: &Source,
    dirs: &[&Path],
    note: &mut dyn FnMut(&Note),
) -> Result<Installed, String> {
    let pin = chosen(runtime, platform, source, dirs, None)?;
    ensure(runtime, &pin, root, source, note)
}

/// A lab workload's `declared` version wins over the project's own pick (#3831).
fn chosen(
    runtime: &Runtime,
    platform: Option<&str>,
    source: &Source,
    dirs: &[&Path],
    declared: Option<&str>,
) -> Result<Pin, String> {
    let pins = platform.map(|p| source.pins_for(p)).unwrap_or_default();
    if pins.is_empty() {
        return Err(format!(
            "darkmux pins no {} build for this machine ({}), and a sandbox on the host runs {} from darkmux",
            runtime.display,
            platform.unwrap_or("a CPU or C library, such as musl, that no pinned build runs on"),
            runtime.display,
        ));
    }
    match declared {
        Some(version) => declared::pick_declared(runtime, version, &pins).copied(),
        None => (runtime.pick)(dirs, &pins).copied(),
    }
}

pub struct Supply<'a> {
    pub declared: &'a Declarations,
    pub platform: Option<&'a str>,
    pub root: &'a Path,
    pub source: &'a dyn Fn(&Runtime) -> Source,
    pub needed_by: ToolchainUse,
    pub session: Option<&'a darkmux_types::session_id::SessionId>,
}

/// A declared runtime that cannot be had refuses the sandbox; an undeclared one is best effort and the sandbox
/// runs without it, with a warn-level `toolchain.error`. Why: #3561.
pub fn supply(
    ask: &Supply,
    dirs: &[&Path],
    stage: &mut dyn FnMut(&Note),
    sink: &mut dyn FnMut(darkmux_flow::FlowRecord),
) -> Result<Vec<Installed>, String> {
    refuse_undeliverable(ask.declared)?;
    let mut got = Vec::new();
    for runtime in RUNTIMES {
        got.extend(supply_one(ask, runtime, dirs, stage, sink)?);
    }
    Ok(got)
}

/// Every failure is recorded once: by the fetch's own `toolchain.error`, else by a [`Note::Unavailable`] record.
fn supply_one(
    ask: &Supply,
    runtime: &Runtime,
    dirs: &[&Path],
    stage: &mut dyn FnMut(&Note),
    sink: &mut dyn FnMut(darkmux_flow::FlowRecord),
) -> Result<Option<Installed>, String> {
    let declared = ask.declared.get(runtime.name).map(String::as_str);
    let required = declared.is_some() || (runtime.declares)(dirs);
    if !required && !runtime.by_default {
        return Ok(None);
    }
    if let Some(text) = declared.is_none().then(|| (runtime.notice)(dirs)).flatten() {
        stage(&Note::Notice {
            runtime,
            text: &text,
        });
    }
    let mut recorded = false;
    let source = (ask.source)(runtime);
    let pin = chosen(runtime, ask.platform, &source, dirs, declared);
    let got = pin.clone().and_then(|pin| {
        ensure(runtime, &pin, ask.root, &source, &mut |n| {
            recorded |= matches!(n, Note::Failed { .. });
            if let Some(r) = record(n, ask.needed_by, ask.session, required) {
                sink(r);
            }
            stage(n);
        })
    });
    let Err(why) = got else { return got.map(Some) };
    let unavailable = Note::Unavailable {
        runtime,
        pin: pin.as_ref().ok(),
        platform: ask.platform.unwrap_or("unknown"),
        reason: &why,
        required,
    };
    if !recorded {
        if let Some(r) = record(&unavailable, ask.needed_by, ask.session, required) {
            sink(r);
        }
    }
    if required {
        return Err(format!("{why}\n{}", way_out()));
    }
    stage(&unavailable);
    Ok(None)
}

pub fn for_sandbox(
    dirs: &[&Path],
    declared: &Declarations,
    needed_by: ToolchainUse,
    session: Option<&darkmux_types::session_id::SessionId>,
    stage: &mut dyn FnMut(&Note),
) -> Result<Vec<Installed>, String> {
    let root = darkmux_types::config_access::toolchains_dir();
    let source = |r: &Runtime| Source::configured(r);
    let ask = Supply {
        declared,
        platform: darkmux_platform::current().node_release_platform(),
        root: &root,
        source: &source,
        needed_by,
        session,
    };
    supply(&ask, dirs, stage, &mut |r| {
        let _ = darkmux_flow::record(r);
    })
}

/// (#3831) For `runtime.tests_on_host` and a lab run's preflight: each declared runtime is required, nothing undeclared
/// is fetched.
pub fn declared_on_host(
    declared: &Declarations,
    needed_by: ToolchainUse,
    stage: &mut dyn FnMut(&Note),
) -> Result<Vec<Installed>, String> {
    let root = darkmux_types::config_access::toolchains_dir();
    let source = |r: &Runtime| Source::configured(r);
    let ask = Supply {
        declared,
        platform: darkmux_platform::current().node_release_platform(),
        root: &root,
        source: &source,
        needed_by,
        session: None,
    };
    supply_declared(&ask, stage, &mut |r| {
        let _ = darkmux_flow::record(r);
    })
}

pub fn supply_declared(
    ask: &Supply,
    stage: &mut dyn FnMut(&Note),
    sink: &mut dyn FnMut(darkmux_flow::FlowRecord),
) -> Result<Vec<Installed>, String> {
    refuse_undeliverable(ask.declared)?;
    let mut got = Vec::new();
    for runtime in RUNTIMES.iter().filter(|r| ask.declared.contains_key(r.name)) {
        got.extend(supply_one(ask, runtime, &[], stage, sink)?);
    }
    Ok(got)
}

fn refuse_undeliverable(declared: &Declarations) -> Result<(), String> {
    match declared::problems(declared).into_iter().next() {
        Some(problem) => Err(format!("{problem}\n{}", way_out())),
        None => Ok(()),
    }
}

pub fn said(note: &Note) -> Option<String> {
    match note {
        Note::Fetching { runtime, pin } => {
            Some(format!("getting {} {} for sandboxes on this machine (first use only)", runtime.display, pin.version))
        }
        Note::Unavailable { runtime, reason, required: false, .. } => Some(format!(
            "running this sandbox without darkmux's {0} (or its listen preload): the project declares no {0} \
             version, and darkmux's default {0} could not be had here: {reason}",
            runtime.display
        )),
        Note::Notice { text, .. } => Some(text.to_string()),
        Note::Ready { .. } | Note::Failed { .. } | Note::Unavailable { .. } => None,
    }
}

/// (#3861) The builds one start got, by runtime name and exact version.
pub type Supplied = std::collections::BTreeMap<String, String>;

pub fn supplied(installed: &[Installed]) -> Supplied {
    installed.iter().map(|i| (i.pin.runtime.to_string(), i.pin.version.to_string())).collect()
}

pub fn managed(installed: &[Installed]) -> Vec<darkmux_sandbox::toolchain::Managed> {
    installed.iter().map(Installed::managed).collect()
}

fn toolchain_payload(note: &Note, needed_by: ToolchainUse) -> Option<ToolchainPayload> {
    let (runtime, pin, platform, elapsed, error) = match note {
        Note::Notice { .. } => return None,
        Note::Fetching { runtime, pin } => (runtime.name, Some(*pin), pin.platform, None, None),
        Note::Ready {
            runtime,
            pin,
            elapsed,
        } => (runtime.name, Some(*pin), pin.platform, Some(*elapsed), None),
        Note::Failed {
            runtime,
            pin,
            elapsed,
            reason,
        } => (
            runtime.name,
            Some(*pin),
            pin.platform,
            Some(*elapsed),
            Some(reason.to_string()),
        ),
        Note::Unavailable {
            runtime,
            pin,
            platform,
            reason,
            ..
        } => (
            runtime.name,
            *pin,
            *platform,
            None,
            Some(reason.to_string()),
        ),
    };
    Some(ToolchainPayload {
        tool: runtime.to_string(),
        version: pin.map(|p| p.version.to_string()).unwrap_or_default(),
        platform: platform.to_string(),
        url: pin.map(|p| p.url.to_string()).unwrap_or_default(),
        needed_by,
        elapsed_ms: elapsed.map(|d| d.as_millis() as u64),
        error,
    })
}

pub fn record(
    note: &Note,
    needed_by: ToolchainUse,
    session: Option<&darkmux_types::session_id::SessionId>,
    required: bool,
) -> Option<darkmux_flow::FlowRecord> {
    use darkmux_flow::{Level, Payload};
    let payload = toolchain_payload(note, needed_by)?;
    // A failure is an error where it refuses the sandbox and a warning where the sandbox goes on, as `utility.error` is.
    let failed = if required { Level::Error } else { Level::Warn };
    let (level, payload) = match note {
        Note::Fetching { .. } => (Level::Info, Payload::ToolchainFetch(payload)),
        Note::Ready { .. } => (Level::Info, Payload::ToolchainReady(payload)),
        Note::Failed { .. } => (failed, Payload::ToolchainError(payload)),
        Note::Unavailable { .. } | Note::Notice { .. } => {
            (failed, Payload::ToolchainError(payload))
        }
    };
    let (category, stage, handle) = (
        darkmux_flow::Category::Machinery,
        darkmux_flow::Stage::Dispatch,
        "darkmux",
    );
    Some(match session {
        Some(s) => {
            darkmux_flow::FlowRecord::for_session_with(s, level, category, stage, payload, handle)
        }
        None => darkmux_flow::FlowRecord {
            ts: darkmux_flow::ts_utc_now(),
            level,
            category,
            tier: darkmux_flow::Tier::Darkmux,
            stage,
            action: payload.action(),
            handle: handle.to_string(),
            phase_id: None,
            session_id: None,
            execution_id: None,
            source: None,
            model: None,
            reasoning: None,
            mission_id: None,
            machine_id: None,
            machine_uid: None,
            prev_hash: None,
            hash: None,
            payload: Some(payload),
        },
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// The default build (for a project that declares no version) is installed and verified.
    Installed(Installed),
    WillFetch(Pin),
    /// (#3831) Empty on a machine with no pinned build: a workload that declares it is refused there.
    WhenDeclared(Vec<(Pin, Option<Installed>)>),
    Unsupported,
}

pub fn statuses_on(platform: &dyn darkmux_platform::Platform) -> Vec<(&'static Runtime, Status)> {
    let root = darkmux_types::config_access::toolchains_dir();
    let build = platform.node_release_platform();
    RUNTIMES
        .iter()
        .map(|r| (*r, status_in(r, build, &root, &Source::configured(r))))
        .collect()
}

/// It reads; it writes nothing.
pub fn status_in(
    runtime: &Runtime,
    platform: Option<&str>,
    root: &Path,
    source: &Source,
) -> Status {
    let pins = platform.map(|p| source.pins_for(p)).unwrap_or_default();
    // (#3831) Before the no-pin case: a runtime no sandbox gets by default is never missing for one.
    if !runtime.by_default {
        return Status::WhenDeclared(pins.iter().map(|p| (*p, verified_install(runtime, root, p))).collect());
    }
    if pins.is_empty() {
        return Status::Unsupported;
    }
    let Ok(pin) = (runtime.pick)(&[], &pins) else {
        return Status::Unsupported;
    };
    match verified_install(runtime, root, pin) {
        Some(installed) => Status::Installed(installed),
        None => Status::WillFetch(*pin),
    }
}

/// Read only: no stamp, no extras written.
fn verified_install(runtime: &Runtime, root: &Path, pin: &Pin) -> Option<Installed> {
    let dir = root.join(pin.dir_name());
    install::verified(&dir, pin).then(|| Installed {
        pin: *pin,
        env: install::extras_env(runtime, &dir),
        dir,
    })
}
