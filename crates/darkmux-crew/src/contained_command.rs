//! (#2973, #906) Running model-written code: a mod's test command, a lab
//! run's verify command, a grader's test suite. Each one executes whatever
//! the model wrote into the tree it runs in, so by default it runs in a
//! container: the tree mounted at `/workspace` (plus any mount the caller
//! names) and nothing else, `--network none`, `--cap-drop=ALL`, no new
//! privileges, the coder container's memory and pid limits, `sh` as the
//! entrypoint, removed when it exits and removed by name if the deadline or
//! a signal kills its client. [`Placement::Host`] runs it on this machine
//! as the darkmux user instead, which only an operator's explicit choice
//! should ever select.

use crate::bounded_command::{run_bounded, Bounded};
use darkmux_sandbox::{Access, DockerBackend, Limits, Mount, Network, Query, SandboxBackend, SandboxHandle, SandboxPolicy};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// Where model-written code runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Placement {
    /// In a sandbox of this backend (the caller's one read of
    /// `runtime.sandbox`), on this image
    /// (`host` for a sandbox on the host, which has none), with no network
    /// and only the named mounts.
    Container(String, darkmux_sandbox::BackendKind),
    /// `sh -c` on this machine, as the darkmux user.
    Host,
}

/// `docker run`'s exit code for "the container could not be run".
pub const DOCKER_RUN_FAILED: i32 = 125;

/// (#2973 review) A file the container checks for before running anything:
/// a Docker daemon that cannot see the host's paths (remote, or a VM
/// without that share) mounts empty directories, where a permissive command
/// would pass. (#3355 review) It lives in a directory of its own beside the
/// tree, never in it: the tree is the model's, so a file written there
/// could follow a link the model planted, and the command would see it.
pub const SENTINEL: &str = ".darkmux-gate";

/// Where the sentinel's directory is mounted, read-only.
const SENTINEL_AT: &str = "/darkmux-gate";

/// (#3355 review) The line the container prints before the command runs.
/// Its presence is what says the command ran: without it, any exit is
/// Docker's or the mount check's, and with it, any exit (125 included) is
/// the command's own. Removed from the output the caller sees.
const STARTED_LINE: &str = "darkmux-contained: started";

/// A run the container never started: Docker could not run it, or the tree
/// was not mounted. Never the command's own result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotRun(pub String);

impl std::fmt::Display for NotRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The label a container carries: the darkmux process that started it.
pub const PID_LABEL: &str = "darkmux.gate.pid";

/// One run's shape: the tree it runs in and what else the container sees.
#[derive(Debug, Clone)]
pub struct Run<'a> {
    /// The command, as `sh -c` text. In a container, paths in it must be the
    /// container's (`/workspace/...`, a mount's `at`).
    pub command: &'a str,
    /// The tree the command runs in, mounted at `/workspace`.
    pub tree: &'a Path,
    /// The working directory, relative to the tree (empty for its root).
    pub workdir: &'a str,
    /// Further host directories, each mounted read-write at its `at`.
    pub mounts: &'a [(PathBuf, String)],
    /// `--user` for the container (`None` keeps the image's user). A host
    /// run ignores it.
    pub user: Option<String>,
    /// The prefix of the container's name.
    pub name_prefix: &'a str,
    /// (#3831) The runtimes the lab workload declares: on the host (a sandbox
    /// there, or `runtime.tests_on_host`) each pinned build first on PATH, or
    /// the run is refused; a container keeps its image's.
    /// [`crate::managed_toolchain::NONE_DECLARED`] for every other run.
    pub runtimes: &'a crate::managed_toolchain::Declarations,
    /// (#3846 review) Variables the command is given, wherever it runs (the
    /// host's shell, or the sandbox's environment): how a caller names a
    /// path to the command (a lab verify's `${SANDBOX_DIR}`) without
    /// putting its text into the script, where a host path's quote or
    /// `$(` would be shell syntax. Never one darkmux sets itself
    /// ([`darkmux_sets`]): such a run is refused.
    pub env: &'a [(String, String)],
}

/// (#3112) What a run's container may see and do: the tree at `/workspace`,
/// the mount check beside it read-only, the named mounts read-write, no
/// network, the coder container's limits, the owner's pid as a label, and
/// [`policy`] for `backend`: the working directory and the mount check are
/// where it places the tree and the check's directory (#3112 step 2).
pub fn policy_for(image: &str, name: &str, run: &Run, backend: &dyn SandboxBackend) -> SandboxPolicy {
    policy_with(image, name, run, backend, &darkmux_sandbox::toolchain::Toolchain::default())
}

/// (#3561) [`policy_for`] with `toolchain` (a sandbox on the host's
/// managed runtimes): its PATH, its environment additions, and its folders
/// read-only where they are.
pub fn policy_with(
    image: &str,
    name: &str,
    run: &Run,
    backend: &dyn SandboxBackend,
    toolchain: &darkmux_sandbox::toolchain::Toolchain,
) -> SandboxPolicy {
    use crate::dispatch_internal::DOCKER_PIDS_LIMIT;
    let read_write = |host: &Path, at: &str| Mount { host: host.to_path_buf(), at: at.to_string(), access: Access::ReadWrite };
    let tree = read_write(run.tree, "/workspace");
    let tree_at = backend.place(&tree);
    let mut mounts = vec![tree];
    let mut sentinel_at = SENTINEL_AT.to_string();
    if let Some(sentinel_dir) = sentinel_dir_for(name, run.tree) {
        let check = Mount { host: sentinel_dir, at: SENTINEL_AT.to_string(), access: Access::ReadOnly };
        sentinel_at = backend.place(&check);
        mounts.push(check);
    }
    mounts.extend(run.mounts.iter().map(|(host, at)| read_write(host, at)));
    mounts.extend(toolchain_mounts(toolchain));
    // (#3846 review) The caller's own variables first, so darkmux's, set
    // after, win (a run naming one of darkmux's is refused before this).
    let mut env: Vec<(String, String)> = run
        .env
        .iter()
        .cloned()
        .chain(toolchain.path.iter().map(|p| ("PATH".to_string(), p.clone())))
        .chain(run.user.iter().map(|_| ("HOME".to_string(), "/tmp".to_string())))
        .collect();
    // (#3561) A managed runtime's additions (Node's listen preload).
    toolchain.append_env(&mut env);
    let workdir = match run.workdir.trim_matches('/') {
        "" => tree_at,
        rel => format!("{tree_at}/{rel}"),
    };
    SandboxPolicy {
        name: name.to_string(),
        image: image.to_string(),
        network: Network::None,
        // (#2973 review) The coder container's own limits: model-written
        // code here is no more trusted than the coder's.
        limits: Limits { memory: Some(darkmux_types::config_access::sandbox_memory()), pids: Some(DOCKER_PIDS_LIMIT) },
        labels: vec![(PID_LABEL.to_string(), std::process::id().to_string())],
        mounts,
        ports: Vec::new(),
        stdin: false,
        host_services: Vec::new(),
        refused_ports: Vec::new(),
        host_alias: None,
        user: run.user.clone(),
        // The image's home belongs to the image's own user.
        env,
        workdir: Some(workdir),
        // The image's own entrypoint never wraps the command (the darkmux
        // runtime image's would take `sh -c` as its arguments).
        entrypoint: Some("sh".to_string()),
        command: vec![
            "-c".to_string(),
            format!(
                "test -f {} || {{ echo '{}' >&2; exit {DOCKER_RUN_FAILED}; }}\n\
                 echo '{STARTED_LINE}'\n{}",
                // (#3846) A host backend's path is the host's: one word.
                darkmux_sandbox::sh_quote(&format!("{sentinel_at}/{SENTINEL}")),
                mount_check_failure(backend.kind()),
                run.command
            ),
        ],
        // (#3834) A managed runtime that runs a server of its own (PostgreSQL).
        local_server: toolchain.local_server,
    }
}

/// (#3561) A toolchain's folders, each read-only where it is on the host
/// (only a sandbox on the host has one).
pub fn toolchain_mounts(toolchain: &darkmux_sandbox::toolchain::Toolchain) -> impl Iterator<Item = Mount> + '_ {
    toolchain.read_only.iter().map(|p| Mount { host: p.clone(), at: p.display().to_string(), access: Access::ReadOnly })
}

/// (#3561) The toolchain a contained run in `backend` gets: on the host,
/// darkmux's verified runtimes (Node) for the tree (its working directory's
/// declaration, then the tree's), over the backend's own PATH, fetched on
/// first use and said so on stderr; a container keeps its image's.
fn toolchain_for(backend: &dyn SandboxBackend, run: &Run) -> Result<darkmux_sandbox::toolchain::Toolchain, NotRun> {
    if !backend.kind().on_host() {
        return Ok(darkmux_sandbox::toolchain::Toolchain::default());
    }
    let workdir = run.tree.join(run.workdir.trim_matches('/'));
    let installed = crate::managed_toolchain::for_sandbox(&[&workdir, run.tree], run.runtimes, darkmux_flow::payload::ToolchainUse::Command, None, &mut |n| {
        if let Some(line) = crate::managed_toolchain::said(n) {
            eprintln!("darkmux: {line}");
        }
    })
    .map_err(NotRun)?;
    let managed = crate::managed_toolchain::managed(&installed);
    Ok(darkmux_sandbox::toolchain::with_managed(&managed, backend.default_path().unwrap_or_default()))
}

/// (#3831) The PATH a run on the host gets when its workload declares
/// runtimes: each declared build (installed now if it is not yet) first,
/// then this process's own PATH. `None` when it declares none: the host's
/// PATH as it is.
fn host_path_with(declared: &crate::managed_toolchain::Declarations) -> Result<Option<String>, NotRun> {
    if declared.is_empty() {
        return Ok(None);
    }
    let installed = crate::managed_toolchain::declared_on_host(declared, darkmux_flow::payload::ToolchainUse::Command, &mut |n| {
        if let Some(line) = crate::managed_toolchain::said(n) {
            eprintln!("darkmux: {line}");
        }
    })
    .map_err(NotRun)?;
    let bins: Vec<PathBuf> = installed.iter().map(|i| i.bin()).collect();
    let host = std::env::var("PATH").unwrap_or_default();
    Ok(Some(darkmux_sandbox::toolchain::search_path(&bins, &host)))
}

/// (#3112) What a failed mount check says inside the sandbox: Docker's likely
/// cause only under Docker.
fn mount_check_failure(kind: darkmux_sandbox::BackendKind) -> &'static str {
    match kind {
        darkmux_sandbox::BackendKind::Docker => "the tree was not mounted: the Docker daemon cannot see the host path",
        _ => "the tree is not readable in the sandbox",
    }
}

/// `docker run` arguments for a run in a container.
pub fn container_args(image: &str, name: &str, run: &Run) -> Vec<String> {
    DockerBackend::run_args(&policy_for(image, name, run, &DockerBackend))
}

/// The command to spawn, and the sandbox's handle when it runs in one: in
/// the backend the placement names. The caller read the setting once for
/// the whole unit of work (a run, a regrade, a gate) and placed this
/// command with it, so everything that unit does agrees by construction
/// rather than by every read in one process happening to return the same
/// value.
pub fn command(placement: &Placement, run: &Run) -> Result<(Command, Option<SandboxHandle>), NotRun> {
    refuse_darkmux_names(run.env)?;
    match placement {
        Placement::Host => {
            let mut cmd = Command::new("sh");
            cmd.arg("-c").arg(run.command).current_dir(run.tree.join(run.workdir));
            cmd.envs(run.env.iter().map(|(k, v)| (k, v)));
            if let Some(path) = host_path_with(run.runtimes)? {
                cmd.env("PATH", path);
            }
            Ok((cmd, None))
        }
        Placement::Container(image, kind) => {
            let backend = darkmux_sandbox::backend_of(*kind);
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let name = format!("{}-{}-{n}", run.name_prefix, std::process::id());
            let toolchain = toolchain_for(backend, run)?;
            let (cmd, handle) = backend.run(&policy_with(image, &name, run, backend, &toolchain));
            Ok((cmd, Some(handle)))
        }
    }
}

/// (#3846 review) Whether darkmux sets variable `name` itself for a
/// contained command, in some placement: what a sandbox on the host
/// defaults ([`darkmux_sandbox::DEFAULTED_ENV`]; `PATH` and `HOME` are also
/// the container's, and `PATH` the host's with declared runtimes), what a
/// managed runtime adds ([`crate::managed_toolchain::env_names`]), and any
/// `DARKMUX_*`.
pub fn darkmux_sets(name: &str) -> bool {
    name.starts_with("DARKMUX_") || darkmux_sandbox::DEFAULTED_ENV.contains(&name) || crate::managed_toolchain::env_names().any(|n| n == name)
}

/// (#3846 review) A run's variables, refused when one is a name darkmux
/// sets itself ([`darkmux_sets`]), so darkmux's value holds everywhere.
fn refuse_darkmux_names(env: &[(String, String)]) -> Result<(), NotRun> {
    match env.iter().find(|(k, _)| darkmux_sets(k)) {
        Some((name, _)) => Err(NotRun(format!("the command's variable `{name}` is one darkmux sets itself; give it another name"))),
        None => Ok(()),
    }
}

/// The sentinel's directory for the container `name`: beside the tree, in
/// its parent, which darkmux made (the run directory, a scratch dir), never
/// inside the tree. `None` for a tree with no parent.
fn sentinel_dir_for(name: &str, tree: &Path) -> Option<PathBuf> {
    Some(tree.parent()?.join(format!("{SENTINEL}-{name}")))
}

/// Run `run` where `placement` says, bounded by `timeout`. In a container,
/// orphaned containers are reaped first, the sentinel is written beside the
/// tree for the run and removed after it, and a container whose client was
/// killed (deadline or signal) is removed by name. `Err` is a container that
/// never ran the command; `Finished` is always the command's own exit.
pub fn run(placement: &Placement, run: &Run, timeout: Duration) -> Result<Bounded, NotRun> {
    let (cmd, container) = command(placement, run)?;
    let Some(handle) = container else {
        return Ok(run_bounded(cmd, timeout));
    };
    reap_orphaned_containers_in(darkmux_sandbox::for_handle(&handle));
    let sentinel_dir = sentinel_dir_for(&handle.id, run.tree)
        .ok_or_else(|| NotRun(format!("{} has no parent directory to hold the mount check", run.tree.display())))?;
    if let Err(e) = write_sentinel(&sentinel_dir) {
        return Err(NotRun(format!("could not write the mount check in {}: {e}", sentinel_dir.display())));
    }
    let ran = run_bounded(cmd, timeout);
    if matches!(ran, Bounded::TimedOut { .. } | Bounded::Interrupted) {
        // Killing the `docker run` client does not stop its container.
        remove_container(&handle);
    }
    let _ = std::fs::remove_dir_all(&sentinel_dir);
    started(ran, handle.backend)
}

/// A fresh directory holding the sentinel. `create_dir` and `create_new`
/// refuse anything already there, a link included, so nothing is followed.
fn write_sentinel(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir(dir)?;
    std::fs::OpenOptions::new().write(true).create_new(true).open(dir.join(SENTINEL)).map(drop)
}

/// A container's result, read by whether it printed [`STARTED_LINE`].
fn started(ran: Bounded, made_in: darkmux_sandbox::BackendKind) -> Result<Bounded, NotRun> {
    match ran {
        Bounded::Finished { success, code, stdout, stderr } => match stdout.strip_prefix(format!("{STARTED_LINE}\n").as_bytes()) {
            Some(rest) => Ok(Bounded::Finished { success, code, stdout: rest.to_vec(), stderr }),
            None => {
                let said = String::from_utf8_lossy(&stderr).trim().to_string();
                let code = code.map_or("a signal".to_string(), |c| format!("exit {c}"));
                Err(NotRun(if said.is_empty() { format!("{} ended ({code}) before the command started", darkmux_sandbox::placed_in(made_in)) } else { said }))
            }
        },
        other => Ok(other),
    }
}

/// (#2973 review) The containers to remove: those whose owning darkmux
/// process is gone (a crash or SIGKILL kills the `docker run` client, never
/// its container). A live owner's container is left alone.
pub fn orphaned_containers(listed: &[(String, Option<u32>)], alive: impl Fn(u32) -> bool) -> Vec<String> {
    listed.iter().filter(|(_, pid)| pid.is_some_and(|p| !alive(p))).map(|(name, _)| name.clone()).collect()
}

/// Remove sandboxes whose owner is gone, in every backend this host can run
/// (#3112 review: one left from before `runtime.sandbox` changed is still
/// found). Best effort and bounded: a backend that cannot list them is the
/// next run's failure to name.
pub fn reap_orphaned_containers() {
    for backend in darkmux_sandbox::available_backends() {
        reap_orphaned_containers_in(backend);
    }
}

/// [`reap_orphaned_containers`] in `backend` alone. A contained run reaps
/// only its own backend before it starts (#3112 review): under Seatbelt it
/// makes no `docker` call, so a wedged Docker cannot add its timeout to
/// every run; a leftover in another backend is the daemon reaper's.
pub fn reap_orphaned_containers_in(backend: &dyn SandboxBackend) {
    let query = Query::labeled(PID_LABEL);
    let Bounded::Finished { success: true, stdout, .. } = run_bounded(backend.list(&query), Duration::from_secs(30)) else {
        return;
    };
    let listed: Vec<(String, Option<u32>)> = backend
        .parse_list(&query, &String::from_utf8_lossy(&stdout))
        .into_iter()
        .map(|l| (l.handle.id, l.labels[0].as_deref().and_then(|v| v.parse().ok())))
        .collect();
    for name in orphaned_containers(&listed, crate::host_sampler_lock::pid_alive) {
        remove_container(&SandboxHandle { backend: backend.kind(), id: name });
    }
}

/// Stop and remove a sandbox whose client was killed, in the backend that
/// made it. Best effort: a sandbox already gone is the goal, not an error.
pub fn remove_container(handle: &SandboxHandle) {
    let mut rm = darkmux_sandbox::for_handle(handle).remove(handle);
    rm.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    let _ = run_bounded(rm, Duration::from_secs(30));
}

/// (#906) The image a lab run's tests run in: the workload's declared image,
/// else the darkmux runtime image the dispatch itself runs (resolved and
/// version-checked the same way, pulled if absent). Refuses when Docker is
/// not reachable, naming the opt-out. `sandbox` is the backend the run
/// resolved: on the host there is no image. `read` is the run's own read of
/// the setting, for why Docker was needed (`None`, a placement built without
/// a read: no setting is named).
pub fn lab_test_image_in(
    sandbox: darkmux_sandbox::BackendKind,
    workload_image: Option<&str>,
    read: Option<darkmux_sandbox::Selection>,
) -> anyhow::Result<String> {
    use anyhow::Context;
    // (#3112 step 2) A Seatbelt sandbox runs this host's own toolchain: there
    // is no image to name, resolve or pull.
    if sandbox.on_host() {
        // (#3112 review) A pinned image is a toolchain pin the sandbox cannot
        // honor: the run says so here and records it in its manifest
        // (`isolation.image_not_used`) rather than being refused, which would
        // make Docker a requirement for every pinned workload on a Mac.
        if let Some(image) = workload_image {
            eprintln!("{}", image_not_used_note(image));
        }
        return Ok("host".to_string());
    }
    if let Some(image) = workload_image {
        crate::dispatch_internal::validate_image_ref(image)?;
        return Ok(image.to_string());
    }
    crate::dispatch_internal::resolved_runtime_image_with(read.and_then(|s| s.docker_remedy()))
        .with_context(|| tests_need_docker(read.and_then(|s| s.docker_needs())))
}

/// (#3112) Why a lab run's tests could not get the runtime image: Docker is
/// asked for only under `runtime.sandbox docker`, so the message says so,
/// and how to need no Docker where that can run.
fn tests_need_docker(needs: Option<String>) -> String {
    let remedy = needs.unwrap_or_else(|| "Docker must be installed and running".to_string());
    format!(
        "model-written tests run in {}: {remedy}; \
         to run them on this machine as your user instead, `darkmux config set runtime.tests_on_host true`",
        darkmux_sandbox::placed_in(darkmux_sandbox::BackendKind::Docker),
    )
}

/// (#3112 review) What a run says when its workload pins an image a
/// Seatbelt sandbox does not use.
pub fn image_not_used_note(image: &str) -> String {
    format!(
        "darkmux lab: the workload pins image `{image}`, but the seatbelt sandbox runs this machine's own \
         toolchain, so the image is not used (recorded as isolation.image_not_used in the run's manifest); \
         to run the tests in it, `darkmux config set runtime.sandbox docker`"
    )
}

/// (#906) The user a lab run's test container runs as: the same answer the
/// dispatch container gets (the operator's `runtime.container_user`, else
/// the platform's), so files the tests write into a bind-mounted tree belong
/// to whoever owns the tree. `sandbox` is the backend the run resolved.
pub fn lab_test_user_in(sandbox: darkmux_sandbox::BackendKind) -> anyhow::Result<Option<String>> {
    // (#3112 step 2) A Seatbelt sandbox runs as the caller.
    if sandbox.on_host() {
        return Ok(None);
    }
    crate::dispatch_internal::runtime_container_user()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a_run<'a>(mounts: &'a [(PathBuf, String)], user: Option<String>) -> Run<'a> {
        Run { runtimes: &crate::managed_toolchain::NONE_DECLARED, command: "npm test", tree: Path::new("/tmp/s/tree"), workdir: "pkg", mounts, user, name_prefix: "darkmux-test", env: &[] }
    }

    /// The container sees the tree and the named mounts only: no network,
    /// no capabilities, no new privileges, the command last behind the
    /// sentinel check.
    #[test]
    fn a_container_mounts_only_the_tree_and_the_named_mounts() {
        let mounts = [(PathBuf::from("/tmp/s/report"), "/report".to_string())];
        let args = container_args("node:22", "darkmux-test-1", &a_run(&mounts, Some("501:20".into())));
        let joined = args.join(" ");
        for want in ["--network none", "--cap-drop=ALL", "--security-opt=no-new-privileges", "-v /tmp/s/tree:/workspace",
            "-v /tmp/s/report:/report", "-w /workspace/pkg", "--user=501:20 -e HOME=/tmp", "--entrypoint sh -- node:22 -c"] {
            assert!(joined.contains(want), "missing `{want}` in: {joined}");
        }
        // The tree, the named mount, and the mount check beside the tree, read-only.
        assert!(joined.contains(&format!("-v /tmp/s/{SENTINEL}-darkmux-test-1:{SENTINEL_AT}:ro")), "{joined}");
        assert_eq!(args.iter().filter(|a| *a == "-v").count(), 3, "{joined}");
        let script = args.last().unwrap();
        assert!(script.starts_with(&format!("test -f '{SENTINEL_AT}/{SENTINEL}' || {{")), "{script}");
        assert!(script.ends_with(&format!("\necho '{STARTED_LINE}'\nnpm test")), "{script}");
        assert!(!container_args("node:22", "n", &a_run(&[], None)).join(" ").contains("--user"));
    }

    /// (#3112 step 2) Under a backend that sees each mount at its host path,
    /// the command runs in the tree's own directory and checks the mount
    /// check where it is; Docker's paths are unchanged.
    #[test]
    fn a_backend_that_cannot_place_mounts_runs_in_the_trees_own_path() {
        let root = tempfile::TempDir::new().unwrap();
        let tree = root.path().join("tree");
        std::fs::create_dir_all(tree.join("pkg")).unwrap();
        let real = root.path().canonicalize().unwrap();
        let run = Run { runtimes: &crate::managed_toolchain::NONE_DECLARED, command: "npm test", tree: &tree, workdir: "pkg", mounts: &[], user: None, name_prefix: "darkmux-test", env: &[] };
        let p = policy_for("unused", "darkmux-test-1", &run, &darkmux_sandbox::SeatbeltBackend);
        assert_eq!(p.workdir, Some(real.join("tree/pkg").display().to_string()));
        let check = real.join(format!("{SENTINEL}-darkmux-test-1")).display().to_string();
        assert!(p.command[1].starts_with(&format!("test -f '{check}/{SENTINEL}' ||")), "{}", p.command[1]);
        // (#3112) A Seatbelt sandbox's failed mount check names no Docker.
        assert!(!p.command[1].contains("Docker") && p.command[1].contains("the tree is not readable in the sandbox"), "{}", p.command[1]);
        let at_root = Run { workdir: "", ..run.clone() };
        let p = policy_for("unused", "darkmux-test-1", &at_root, &darkmux_sandbox::SeatbeltBackend);
        assert_eq!(p.workdir, Some(real.join("tree").display().to_string()), "an empty workdir is the tree itself");
        let docker = policy_for("node:22", "darkmux-test-1", &run, &DockerBackend);
        assert_eq!(docker.workdir.as_deref(), Some("/workspace/pkg"));
        assert!(docker.command[1].starts_with(&format!("test -f '{SENTINEL_AT}/{SENTINEL}' ||")));
    }

    /// (#3112) A contained command is held to `sandbox.memory`, the
    /// default `4g` or what the operator set, under either backend.
    #[test]
    #[serial_test::serial]
    fn a_contained_command_is_held_to_the_sandbox_memory_setting() {
        let tree = tempfile::TempDir::new().unwrap();
        let run = Run { runtimes: &crate::managed_toolchain::NONE_DECLARED, command: "npm test", tree: tree.path(), workdir: "", mounts: &[], user: None, name_prefix: "darkmux-test", env: &[] };
        let k = darkmux_types::config_access::SANDBOX_MEMORY_ENV;
        let prev = std::env::var_os(k);
        unsafe { std::env::remove_var(k) };
        let default = policy_for("node:22", "darkmux-test-1", &run, &DockerBackend).limits.memory;
        unsafe { std::env::set_var(k, "12g") };
        let set = [policy_for("node:22", "darkmux-test-1", &run, &DockerBackend), policy_for("unused", "darkmux-test-1", &run, &darkmux_sandbox::SeatbeltBackend)];
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
        assert_eq!(default.as_deref(), Some("4g"));
        for p in set {
            assert_eq!(p.limits.memory.as_deref(), Some("12g"));
        }
    }

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    /// (#3112) The whole `docker run` argv, pinned before isolation became a
    /// seam: moving it behind the sandbox backend must not change one byte.
    /// Two deliberate changes since: `--` fences the image from the options,
    /// as dispatch's line always has (#907), and the mount check's path is
    /// one quoted word (#3846).
    #[test]
    fn the_container_argv_is_byte_for_byte_pinned() {
        let label = format!("darkmux.gate.pid={}", std::process::id());
        let script = "test -f '/darkmux-gate/.darkmux-gate' || { echo 'the tree was not mounted: the Docker daemon cannot see the \
                      host path' >&2; exit 125; }\necho 'darkmux-contained: started'\nnpm test";
        let mounts = [(PathBuf::from("/tmp/s/report"), "/report".to_string())];
        assert_eq!(
            container_args("node:22", "darkmux-test-1", &a_run(&mounts, Some("501:20".into()))),
            strings(&["run", "--rm", "--init", "--name", "darkmux-test-1", "--network", "none", "--cap-drop=ALL",
                "--security-opt=no-new-privileges", "--pids-limit=512", "--memory=4g", "--label", &label,
                "-v", "/tmp/s/tree:/workspace", "-v", "/tmp/s/.darkmux-gate-darkmux-test-1:/darkmux-gate:ro",
                "-v", "/tmp/s/report:/report", "--user=501:20", "-e", "HOME=/tmp", "-w", "/workspace/pkg",
                "--entrypoint", "sh", "--", "node:22", "-c", script]),
        );
        let bare = Run { workdir: "/", ..a_run(&[], None) };
        assert_eq!(
            container_args("node:22", "n", &bare),
            strings(&["run", "--rm", "--init", "--name", "n", "--network", "none", "--cap-drop=ALL",
                "--security-opt=no-new-privileges", "--pids-limit=512", "--memory=4g", "--label", &label,
                "-v", "/tmp/s/tree:/workspace", "-v", "/tmp/s/.darkmux-gate-n:/darkmux-gate:ro", "-w", "/workspace",
                "--entrypoint", "sh", "--", "node:22", "-c", script]),
        );
        // A tree with no parent has no mount check to mount.
        let rootless = Run { tree: Path::new("/"), ..bare.clone() };
        assert_eq!(
            container_args("node:22", "n", &rootless),
            strings(&["run", "--rm", "--init", "--name", "n", "--network", "none", "--cap-drop=ALL",
                "--security-opt=no-new-privileges", "--pids-limit=512", "--memory=4g", "--label", &label,
                "-v", "/:/workspace", "-w", "/workspace", "--entrypoint", "sh", "--", "node:22", "-c", script]),
        );
    }

    /// (#3112) The spawned program is `docker`, its arguments the pinned
    /// argv, and the container is named `<prefix>-<pid>-<seq>`.
    #[test]
    fn a_contained_command_spawns_docker_with_the_pinned_argv() {
        let (cmd, handle) = command(&Placement::Container("node:22".into(), darkmux_sandbox::BackendKind::Docker), &a_run(&[], None)).unwrap();
        let name = handle.expect("a container run is named").id;
        let prefix = format!("darkmux-test-{}-", std::process::id());
        assert!(name.strip_prefix(&prefix).is_some_and(|n| n.parse::<u64>().is_ok()), "{name}");
        assert_eq!(cmd.get_program(), "docker");
        let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(args, container_args("node:22", &name, &a_run(&[], None)));
    }

    /// A fake `docker` first on `PATH` that records each invocation's
    /// arguments NUL-separated (each invocation ended by `\x01`, since an
    /// argument may hold a newline), lists `ps_output`
    /// for `ps`, and for `run` prints the start line, or sleeps when `hang`.
    fn fake_docker(dir: &Path, ps_output: &str, hang: bool) -> (PathBuf, Option<String>) {
        let record = dir.join("invocations");
        let listing = dir.join("ps.txt");
        std::fs::write(&listing, ps_output).unwrap();
        let run = if hang { "exec sleep 30" } else { "echo 'darkmux-contained: started'; echo ran" };
        let docker = dir.join("docker");
        std::fs::write(
            &docker,
            format!(
                "#!/bin/sh\nprintf '%s\\0' \"$@\" >> {rec}\nprintf '\\001' >> {rec}\ncase \"$1\" in ps) cat {ls};; run) {run};; esac\n",
                rec = record.display(),
                ls = listing.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
        let prev = std::env::var("PATH").ok();
        // SAFETY: every caller is `#[serial]`.
        unsafe { std::env::set_var("PATH", format!("{}:{}", dir.display(), prev.clone().unwrap_or_default())) };
        (record, prev)
    }

    fn restore_path(prev: Option<String>) {
        // SAFETY: every caller is `#[serial]`.
        unsafe {
            match prev {
                Some(p) => std::env::set_var("PATH", p),
                None => std::env::remove_var("PATH"),
            }
        }
    }

    fn invocations(record: &Path) -> Vec<Vec<String>> {
        std::fs::read_to_string(record)
            .unwrap_or_default()
            .split_terminator('\u{1}')
            .map(|l| l.trim_end_matches('\0').split('\0').map(str::to_string).collect())
            .collect()
    }

    /// A pid no process holds: a child that has exited and been reaped.
    fn a_dead_pid() -> u32 {
        let mut child = Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    /// (#3112) A contained run's whole conversation with Docker, pinned: the
    /// orphan listing, the orphan's removal (a live owner's is left), then
    /// the run itself.
    #[test]
    #[serial_test::serial] // puts a fake docker first on PATH
    fn a_contained_run_speaks_the_pinned_docker_invocations_in_order() {
        let dir = tempfile::TempDir::new().unwrap();
        let ps = format!("orphan-c\t{}\nlive-c\t{}\nunlabeled-c\t\n", a_dead_pid(), std::process::id());
        let (record, prev) = fake_docker(dir.path(), &ps, false);
        let tree = dir.path().join("tree");
        std::fs::create_dir(&tree).unwrap();
        let run_ = Run { runtimes: &crate::managed_toolchain::NONE_DECLARED, command: "true", tree: &tree, workdir: "", mounts: &[], user: None, name_prefix: "darkmux-test", env: &[] };
        let ran = run(&Placement::Container("img:1".into(), darkmux_sandbox::BackendKind::Docker), &run_, Duration::from_secs(20));
        restore_path(prev);
        let Ok(Bounded::Finished { stdout, .. }) = ran else { panic!("{ran:?}") };
        assert_eq!(String::from_utf8_lossy(&stdout), "ran\n");
        let calls = invocations(&record);
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert_eq!(
            calls[0],
            strings(&["ps", "-a", "--filter", "label=darkmux.gate.pid", "--format", "{{.Names}}\t{{.Label \"darkmux.gate.pid\"}}"])
        );
        assert_eq!(calls[1], strings(&["rm", "-f", "orphan-c"]));
        let name = &calls[2][4];
        assert!(name.starts_with(&format!("darkmux-test-{}-", std::process::id())), "{name}");
        assert_eq!(calls[2], container_args("img:1", name, &run_));
    }

    /// (#3112) A run past its deadline removes its container by name.
    #[test]
    #[serial_test::serial] // puts a fake docker first on PATH
    fn a_contained_run_past_its_deadline_removes_its_container_by_name() {
        let dir = tempfile::TempDir::new().unwrap();
        let (record, prev) = fake_docker(dir.path(), "", true);
        let tree = dir.path().join("tree");
        std::fs::create_dir(&tree).unwrap();
        let run_ = Run { runtimes: &crate::managed_toolchain::NONE_DECLARED, command: "sleep 300", tree: &tree, workdir: "", mounts: &[], user: None, name_prefix: "darkmux-test", env: &[] };
        let ran = run(&Placement::Container("img:1".into(), darkmux_sandbox::BackendKind::Docker), &run_, Duration::from_secs(2));
        restore_path(prev);
        assert!(matches!(ran, Ok(Bounded::TimedOut { .. })), "{ran:?}");
        let calls = invocations(&record);
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert_eq!(calls[0][0], "ps");
        let name = calls[1][4].clone();
        assert_eq!(calls[1], container_args("img:1", &name, &run_));
        assert_eq!(calls[2], strings(&["rm", "-f", &name]));
    }

    /// A contained run runs in the backend its placement names, whatever
    /// `runtime.sandbox` says when it is built: the placement is the
    /// caller's one read, and this code never reads the setting itself.
    /// Here the placement says Seatbelt (image `host`) while the setting
    /// says Docker, then the reverse.
    #[test]
    #[serial_test::serial]
    fn a_contained_run_runs_where_its_placement_says_not_where_the_setting_says_now() {
        darkmux_types::run_in_own_process!();
        let root = tempfile::TempDir::new().unwrap();
        let tree = root.path().join("tree");
        std::fs::create_dir_all(&tree).unwrap();
        let r = Run { runtimes: &crate::managed_toolchain::NONE_DECLARED, command: "true", tree: &tree, workdir: "", mounts: &[], user: None, name_prefix: "darkmux-test", env: &[] };
        let program = |placement: &Placement, setting: &str| {
            under_sandbox(setting, || command(placement, &r).map(|(cmd, _)| cmd.get_program().to_string_lossy().into_owned()))
        };
        let on_host = program(&Placement::Container("host".into(), darkmux_sandbox::BackendKind::Seatbelt), "docker").unwrap();
        assert_ne!(on_host, "docker", "a Seatbelt placement ran `docker run ... host`");
        let in_docker = program(&Placement::Container("node:22".into(), darkmux_sandbox::BackendKind::Docker), "seatbelt").unwrap();
        assert_eq!(in_docker, "docker");
    }

    /// (#3112 review) A contained run under Seatbelt reaps only Seatbelt
    /// sandboxes before it starts: it makes no `docker` call at all, even
    /// with `docker` on PATH (a wedged Docker Desktop would otherwise add
    /// its timeout to every run). A Docker leftover from before the switch
    /// is the daemon reaper's.
    #[test]
    #[serial_test::serial]
    fn a_seatbelt_contained_run_makes_no_docker_call() {
        darkmux_types::run_in_own_process!();
        if !darkmux_sandbox::SeatbeltBackend::available() {
            return;
        }
        let shim = tempfile::TempDir::new().unwrap();
        let calls = shim.path().join("calls");
        let docker = shim.path().join("docker");
        std::fs::write(&docker, format!("#!/bin/sh\necho \"$@\" >> {}\nexit 1\n", calls.display())).unwrap();
        std::fs::set_permissions(&docker, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let tree = root.path().join("tree");
        std::fs::create_dir_all(&tree).unwrap();
        let state = tempfile::TempDir::new().unwrap();
        let (prev_path, prev_sb, prev_state) =
            (std::env::var_os("PATH"), std::env::var_os("DARKMUX_SANDBOX"), std::env::var_os(darkmux_sandbox::seatbelt::STATE_DIR_ENV));
        unsafe {
            std::env::set_var("PATH", format!("{}:/usr/bin:/bin", shim.path().display()));
            std::env::set_var("DARKMUX_SANDBOX", "seatbelt");
            std::env::set_var(darkmux_sandbox::seatbelt::STATE_DIR_ENV, state.path());
        }
        let r = Run { runtimes: &crate::managed_toolchain::NONE_DECLARED, command: "true", tree: &tree, workdir: "", mounts: &[], user: None, name_prefix: "darkmux-test", env: &[] };
        let ran = run(&Placement::Container("host".into(), darkmux_sandbox::BackendKind::Seatbelt), &r, Duration::from_secs(30));
        unsafe {
            match prev_path { Some(v) => std::env::set_var("PATH", v), None => std::env::remove_var("PATH") }
            match prev_sb { Some(v) => std::env::set_var("DARKMUX_SANDBOX", v), None => std::env::remove_var("DARKMUX_SANDBOX") }
            match prev_state { Some(v) => std::env::set_var(darkmux_sandbox::seatbelt::STATE_DIR_ENV, v), None => std::env::remove_var(darkmux_sandbox::seatbelt::STATE_DIR_ENV) }
        }
        assert!(matches!(ran, Ok(Bounded::Finished { success: true, .. })), "{ran:?}");
        assert!(!calls.exists(), "docker was called: {}", std::fs::read_to_string(&calls).unwrap_or_default());
    }

    /// (#3561) A contained run in a sandbox on the host runs darkmux's
    /// verified Node (here the test build's local fixture of it): the
    /// version the tree's `.nvmrc` names, first on the sandbox's PATH, its
    /// listen preload in `NODE_OPTIONS` and readable, and nothing else of
    /// darkmux's state beside it.
    #[test]
    #[serial_test::serial]
    fn a_seatbelt_contained_run_runs_the_managed_node_the_tree_declares() {
        darkmux_types::run_in_own_process!();
        if !darkmux_sandbox::SeatbeltBackend::available() {
            return;
        }
        let home = tempfile::TempDir::new().unwrap();
        let home_path = home.path().canonicalize().unwrap();
        // A test build installs toolchains in its isolated folder
        // (`toolchains_dir`): the secret sits beside them there.
        let toolchains = darkmux_types::config_access::toolchains_dir();
        let beside = toolchains.parent().unwrap().to_path_buf();
        std::fs::create_dir_all(&beside).unwrap();
        std::fs::write(beside.join("config-secret"), "scratch-secret").unwrap();
        // And one in the darkmux root the run is given (`DARKMUX_HOME`).
        std::fs::write(home_path.join("config-secret"), "home-secret").unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let tree = root.path().join("tree");
        std::fs::create_dir_all(tree.join("pkg")).unwrap();
        std::fs::write(tree.join(".nvmrc"), "22\n").unwrap();
        let state = tempfile::TempDir::new().unwrap();
        let saved: Vec<_> = ["DARKMUX_SANDBOX", "DARKMUX_HOME", darkmux_sandbox::seatbelt::STATE_DIR_ENV].iter().map(|k| (*k, std::env::var_os(k))).collect();
        unsafe {
            std::env::set_var("DARKMUX_SANDBOX", "seatbelt");
            std::env::set_var("DARKMUX_HOME", &home_path);
            std::env::set_var(darkmux_sandbox::seatbelt::STATE_DIR_ENV, state.path());
        }
        let secret = beside.join("config-secret");
        let home_secret = home_path.join("config-secret");
        let platform = darkmux_platform::current().node_release_platform().unwrap();
        let preload = toolchains.join(format!("node-22.23.5-{platform}/darkmux/listen-loopback.cjs"));
        let command = format!(
            "node; echo \"$PATH\"; cat {} {}; echo; test -r {} && echo 'PRELOAD READABLE'",
            secret.display(),
            home_secret.display(),
            preload.display()
        );
        let r = Run { runtimes: &crate::managed_toolchain::NONE_DECLARED, command: &command, tree: &tree, workdir: "pkg", mounts: &[], user: None, name_prefix: "darkmux-test", env: &[] };
        let ran = run(&Placement::Container("host".into(), darkmux_sandbox::BackendKind::Seatbelt), &r, Duration::from_secs(60));
        unsafe {
            for (k, v) in saved {
                match v { Some(v) => std::env::set_var(k, v), None => std::env::remove_var(k) }
            }
        }
        let Ok(Bounded::Finished { stdout, .. }) = ran else { panic!("{ran:?}") };
        let out = String::from_utf8_lossy(&stdout).into_owned();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.first(), Some(&"v22.23.5"), "{out}");
        let install = toolchains.join(format!("node-22.23.5-{platform}"));
        let preload = install.join("darkmux/listen-loopback.cjs");
        assert_eq!(lines[1], format!("--require \"{}\"", preload.display()), "the fixture node prints its NODE_OPTIONS: {out}");
        assert_eq!(lines[2].split(':').next(), install.join("bin").to_str(), "{out}");
        assert!(lines.contains(&"PRELOAD READABLE"), "the sandbox cannot read the preload: {out}");
        // (#3575 review) On the text itself: `cat`'s output has no newline
        // of its own, so a line-equality check could never fire.
        assert!(!out.contains("scratch-secret"), "the sandbox read darkmux state beside the toolchain: {out}");
        assert!(!out.contains("home-secret"), "the sandbox read the darkmux root: {out}");
    }

    /// The environment a run under a sandbox on the host reads, set for one
    /// call of `f` and put back after it.
    fn with_env<T>(pairs: &[(&str, &std::ffi::OsStr)], f: impl FnOnce() -> T) -> T {
        let saved: Vec<_> = pairs.iter().map(|(k, _)| (k.to_string(), std::env::var_os(k))).collect();
        unsafe {
            for (k, v) in pairs {
                std::env::set_var(k, v);
            }
        }
        let got = f();
        unsafe {
            for (k, v) in saved {
                match v { Some(v) => std::env::set_var(&k, v), None => std::env::remove_var(&k) }
            }
        }
        got
    }

    /// (#3831, the central claim) A contained run under Seatbelt whose
    /// workload declares `{"node": "24", "python": "3.13"}` runs Node 24 and
    /// Python 3.13 from darkmux's toolchains (the test build's local fixtures
    /// of them), never the host's and never the default Node 26: its own PATH
    /// starts with each declared build's `bin`, and `node` and `python3`
    /// resolve there, though the tree's `.nvmrc` asks for 22. A version with
    /// no pin refuses the run before it starts.
    #[test]
    #[serial_test::serial]
    fn a_seatbelt_contained_run_runs_the_runtimes_its_workload_declares() {
        darkmux_types::run_in_own_process!();
        let Some(platform) = darkmux_platform::current().node_release_platform() else { return };
        if !darkmux_sandbox::SeatbeltBackend::available() || !crate::managed_toolchain::PYTHON.pins.iter().any(|p| p.platform == platform) {
            return;
        }
        let toolchains = darkmux_types::config_access::toolchains_dir();
        let root = tempfile::TempDir::new().unwrap();
        let tree = root.path().join("tree");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(tree.join(".nvmrc"), "22\n").unwrap();
        let state = tempfile::TempDir::new().unwrap();
        let declared: crate::managed_toolchain::Declarations =
            [("node", "24"), ("python", "3.13")].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let command = "node; python3; echo \"$PATH\"; command -v node; command -v python3";
        let r = Run { command, tree: &tree, workdir: "", mounts: &[], user: None, name_prefix: "darkmux-test", env: &[], runtimes: &declared };
        let seatbelt = Placement::Container("host".into(), darkmux_sandbox::BackendKind::Seatbelt);
        let env = [("DARKMUX_SANDBOX", std::ffi::OsStr::new("seatbelt")), (darkmux_sandbox::seatbelt::STATE_DIR_ENV, state.path().as_os_str())];
        let ran = with_env(&env, || run(&seatbelt, &r, Duration::from_secs(60)));
        let Ok(Bounded::Finished { success: true, stdout, .. }) = ran else { panic!("{ran:?}") };
        let out = String::from_utf8_lossy(&stdout).into_owned();
        let lines: Vec<&str> = out.lines().collect();
        let node = toolchains.join(format!("node-24.22.3-{platform}/bin"));
        let python = toolchains.join(format!("python-3.13.18-{platform}/bin"));
        assert_eq!(lines[0], "v24.22.3", "Node 24, not the .nvmrc's 22 nor the default 26: {out}");
        assert_eq!(lines[2], "Python 3.13.18", "{out}");
        let path: Vec<&str> = lines[3].split(':').collect();
        assert_eq!(&path[..2], [node.to_str().unwrap(), python.to_str().unwrap()], "the declared builds lead the sandbox's PATH: {out}");
        assert_eq!(lines[4], node.join("node").display().to_string(), "{out}");
        assert_eq!(lines[5], python.join("python3").display().to_string(), "{out}");
        let unpinned: crate::managed_toolchain::Declarations = [("node".to_string(), "25".to_string())].into();
        let r = Run { runtimes: &unpinned, ..r };
        let refused = with_env(&env, || run(&seatbelt, &r, Duration::from_secs(60))).unwrap_err().0;
        assert!(refused.contains("Node 25") && refused.contains("runtime.sandbox docker"), "{refused}");
    }

    /// (#3834, the central claim) A contained run under Seatbelt whose
    /// workload declares `{"postgres": "17"}` runs darkmux's PostgreSQL 17
    /// (the test build's local fixture of it), never the host's, and its
    /// sandbox is a local server's: with no network it binds and reaches a
    /// Unix socket under its `TMPDIR`, which is short enough for one, though
    /// its own `tmp` is not. A run that declares nothing gets none of that.
    #[test]
    #[serial_test::serial]
    fn a_seatbelt_contained_run_that_declares_postgres_runs_it_as_a_local_server() {
        darkmux_types::run_in_own_process!();
        let Some(platform) = darkmux_platform::current().node_release_platform() else { return };
        if !darkmux_sandbox::SeatbeltBackend::available() || !crate::managed_toolchain::POSTGRES.pins.iter().any(|p| p.platform == platform) {
            return;
        }
        let root = tempfile::TempDir::new().unwrap();
        let tree = root.path().join("tree");
        std::fs::create_dir_all(&tree).unwrap();
        let state = tempfile::TempDir::new().unwrap();
        let declared: crate::managed_toolchain::Declarations = [("postgres".to_string(), "17".to_string())].into();
        let socket = r#"perl -MIO::Socket::UNIX -e 'my $p = "$ENV{TMPDIR}/.s.PGSQL.5432"; my $s = IO::Socket::UNIX->new(Type => SOCK_STREAM(), Local => $p, Listen => 1); print $s && IO::Socket::UNIX->new(Type => SOCK_STREAM(), Peer => $p) ? "reached\n" : "refused: $!\n"'"#;
        let command = format!("postgres --version; command -v postgres; echo \"$TMPDIR\"; {socket}");
        let r = Run { command: &command, tree: &tree, workdir: "", mounts: &[], user: None, name_prefix: "darkmux-test", runtimes: &declared };
        let seatbelt = Placement::Container("host".into(), darkmux_sandbox::BackendKind::Seatbelt);
        let env = [("DARKMUX_SANDBOX", std::ffi::OsStr::new("seatbelt")), (darkmux_sandbox::seatbelt::STATE_DIR_ENV, state.path().as_os_str())];
        let ran = with_env(&env, || run(&seatbelt, &r, Duration::from_secs(60)));
        let Ok(Bounded::Finished { success: true, stdout, .. }) = ran else { panic!("{ran:?}") };
        let out = String::from_utf8_lossy(&stdout).into_owned();
        let lines: Vec<&str> = out.lines().collect();
        let bin = darkmux_types::config_access::toolchains_dir().join(format!("postgres-17.12.0-{platform}/bin"));
        assert_eq!(lines[0], "postgres (PostgreSQL) 17.12", "{out}");
        assert_eq!(lines[1], bin.join("postgres").display().to_string(), "{out}");
        assert!(lines[2].starts_with("/tmp/dmx-"), "a short TMPDIR: {out}");
        assert_eq!(lines[3], "reached", "{out}");
        let plain = Run { runtimes: &crate::managed_toolchain::NONE_DECLARED, command: &format!("echo \"$TMPDIR\"; {socket}"), ..r };
        let ran = with_env(&env, || run(&seatbelt, &plain, Duration::from_secs(60)));
        let Ok(Bounded::Finished { stdout, .. }) = ran else { panic!("{ran:?}") };
        let out = String::from_utf8_lossy(&stdout).into_owned();
        assert!(!out.contains("/tmp/dmx-") && out.contains("refused"), "no local server without PostgreSQL: {out}");
    }

    /// (#3831) Tests run on the host (`runtime.tests_on_host`) get the
    /// declared builds first on PATH too, never only the host's; a run that
    /// declares nothing keeps the host's PATH as it is.
    #[test]
    #[serial_test::serial]
    fn a_host_run_puts_the_declared_runtimes_first_on_its_path() {
        darkmux_types::run_in_own_process!();
        let Some(platform) = darkmux_platform::current().node_release_platform() else { return };
        let tree = tempfile::TempDir::new().unwrap();
        let declared: crate::managed_toolchain::Declarations = [("node".to_string(), "24".to_string())].into();
        let r = Run { command: "node; command -v node", tree: tree.path(), workdir: "", mounts: &[], user: None, name_prefix: "darkmux-test", env: &[], runtimes: &declared };
        let ran = run(&Placement::Host, &r, Duration::from_secs(30));
        let Ok(Bounded::Finished { success: true, stdout, .. }) = ran else { panic!("{ran:?}") };
        let out = String::from_utf8_lossy(&stdout).into_owned();
        let node = darkmux_types::config_access::toolchains_dir().join(format!("node-24.22.3-{platform}/bin/node"));
        assert_eq!(out.lines().next(), Some("v24.22.3"), "{out}");
        assert_eq!(out.lines().last(), Some(node.to_str().unwrap()), "{out}");
        let (cmd, _) = command(&Placement::Host, &a_run(&[], None)).unwrap();
        assert!(cmd.get_envs().all(|(k, _)| k != "PATH"), "a run that declares nothing keeps the host's PATH");
    }

    /// On the host the command runs in the tree's working directory.
    #[test]
    fn a_host_run_is_sh_in_the_workdir() {
        let (cmd, name) = command(&Placement::Host, &a_run(&[], None)).unwrap();
        assert!(name.is_none());
        assert_eq!(cmd.get_current_dir(), Some(Path::new("/tmp/s/tree/pkg")));
    }

    /// (#3355 review) A container that printed the start line ran the
    /// command, so its exit is the command's own, 125 included; one that did
    /// not never ran it, whatever its exit, and says why.
    #[test]
    fn only_a_started_container_reports_the_commands_exit() {
        let finished = |stdout: &str, stderr: &str| Bounded::Finished {
            success: false,
            code: Some(125),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        };
        let Ok(Bounded::Finished { code, stdout, .. }) = started(finished(&format!("{STARTED_LINE}\nout"), ""), darkmux_sandbox::BackendKind::Docker) else {
            panic!("a started run is the command's")
        };
        assert_eq!((code, stdout), (Some(125), b"out".to_vec()), "the start line is not the command's output");
        assert_eq!(started(finished("", "Unable to find image"), darkmux_sandbox::BackendKind::Docker).unwrap_err(), NotRun("Unable to find image".into()));
        let silent = started(finished("", ""), darkmux_sandbox::BackendKind::Docker).unwrap_err().0;
        assert!(silent.contains("exit 125") && silent.contains("before the command started"), "{silent}");
        // (#3112) It names the configured sandbox (a test build's is Docker).
        assert!(silent.contains("a Docker container (`runtime.sandbox` is `docker`) ended"), "{silent}");
        assert!(started(Bounded::TimedOut { seconds: 3 }, darkmux_sandbox::BackendKind::Docker).is_ok());
    }

    /// (#3355 review) The mount check is written beside the tree, never in it,
    /// and refuses anything already at its path: a link there is not followed.
    #[test]
    fn the_mount_check_never_follows_a_link() {
        let root = tempfile::TempDir::new().unwrap();
        let tree = root.path().join("tree");
        std::fs::create_dir(&tree).unwrap();
        let dir = sentinel_dir_for("c-1", &tree).unwrap();
        assert_eq!(dir.parent(), Some(root.path()), "beside the tree, not in it");
        let target = root.path().join("precious");
        std::fs::write(&target, "keep").unwrap();
        std::os::unix::fs::symlink(&target, &dir).unwrap();
        assert!(write_sentinel(&dir).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
        std::fs::remove_file(&dir).unwrap();
        write_sentinel(&dir).unwrap();
        assert!(dir.join(SENTINEL).is_file());
    }

    /// A container run whose mount check has nowhere to go never starts:
    /// a tree with no parent, or a parent that is not a directory.
    #[test]
    fn a_container_run_without_room_for_the_mount_check_never_starts() {
        let contained = Placement::Container("darkmux-no-such-image:0".into(), darkmux_sandbox::BackendKind::Docker);
        let at_root = Run { tree: Path::new("/"), ..a_run(&[], None) };
        let err = run(&contained, &at_root, Duration::from_secs(5)).unwrap_err().0;
        assert!(err.contains("no parent directory"), "{err}");
        let root = tempfile::TempDir::new().unwrap();
        let file = root.path().join("not-a-dir");
        std::fs::write(&file, "").unwrap();
        let tree = file.join("tree");
        let under_a_file = Run { tree: &tree, ..a_run(&[], None) };
        let err = run(&contained, &under_a_file, Duration::from_secs(5)).unwrap_err().0;
        assert!(err.contains("could not write the mount check"), "{err}");
    }

    /// (#906) A run in a real container sees its tree and no network, and the
    /// sentinel is gone afterwards. Needs Docker and `node:22-bookworm-slim`.
    #[test]
    #[ignore = "needs Docker and node:22-bookworm-slim"]
    fn a_real_container_sees_the_tree_and_no_network() {
        let tree = tempfile::TempDir::new().unwrap();
        std::fs::write(tree.path().join("a.txt"), "hello").unwrap();
        let run_ = Run {
            runtimes: &crate::managed_toolchain::NONE_DECLARED,
            command: "cat a.txt && ! getent hosts example.com",
            tree: tree.path(),
            workdir: "",
            mounts: &[],
            user: None,
            name_prefix: "darkmux-test",
            env: &[],
        };
        let contained = Placement::Container("node:22-bookworm-slim".into(), darkmux_sandbox::BackendKind::Docker);
        let ran = run(&contained, &run_, Duration::from_secs(60));
        let Ok(Bounded::Finished { success, stdout, stderr, .. }) = ran else { panic!("{ran:?}") };
        assert!(success, "{} {}", String::from_utf8_lossy(&stdout), String::from_utf8_lossy(&stderr));
        assert_eq!(String::from_utf8_lossy(&stdout), "hello");
        let left: Vec<_> = std::fs::read_dir(tree.path().parent().unwrap()).unwrap()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|n| n.starts_with(SENTINEL))
            .collect();
        assert!(left.is_empty(), "the mount check is removed: {left:?}");
        // The command sees only the model's files, and its own exit 125 is its own.
        let own = Run { command: "ls -A; exit 125", ..run_.clone() };
        let Ok(Bounded::Finished { code, stdout, .. }) = run(&contained, &own, Duration::from_secs(60)) else { panic!() };
        assert_eq!((code, String::from_utf8_lossy(&stdout).trim().to_string()), (Some(125), "a.txt".to_string()));
        // A missing image never ran the command.
        let missing = run(&Placement::Container("darkmux-no-such-image:0".into(), darkmux_sandbox::BackendKind::Docker), &run_, Duration::from_secs(60));
        assert!(missing.is_err(), "{missing:?}");
    }

    /// `f`'s result with `DARKMUX_SANDBOX` set to `value`, then restored.
    /// Every caller is `#[serial]`.
    fn under_sandbox<T>(value: &str, f: impl FnOnce() -> T) -> T {
        let prev = std::env::var_os("DARKMUX_SANDBOX");
        // SAFETY: every caller is `#[serial]`.
        unsafe { std::env::set_var("DARKMUX_SANDBOX", value) };
        let out = f();
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_SANDBOX", v),
                None => std::env::remove_var("DARKMUX_SANDBOX"),
            }
        }
        out
    }

    /// (#906, #3112) The image a lab run's tests run in, by sandbox: a
    /// sandbox on the host runs them on the host whatever the workload pins;
    /// Docker runs the workload's pinned image when it names one (a ref
    /// Docker could read as a flag is refused), else the runtime image a
    /// dispatch resolves.
    #[test]
    fn a_lab_runs_its_tests_in_the_image_its_sandbox_uses() {
        use darkmux_sandbox::BackendKind::{Docker, Landlock, Seatbelt};
        for on_host in [Seatbelt, Landlock] {
            assert_eq!(lab_test_image_in(on_host, None, None).unwrap(), "host", "{on_host:?}");
            assert_eq!(lab_test_image_in(on_host, Some("node:22"), None).unwrap(), "host", "{on_host:?}: a pinned image is not used on the host");
        }
        assert_eq!(lab_test_image_in(Docker, Some("node:22"), None).unwrap(), "node:22");
        let why = lab_test_image_in(Docker, Some("--privileged"), None).unwrap_err().to_string();
        assert!(why.contains("starts with `-`"), "{why}");
        let runtime = crate::dispatch_internal::resolved_runtime_image_with(None).unwrap();
        assert_ne!(runtime, "host");
        assert_eq!(lab_test_image_in(Docker, None, None).unwrap(), runtime, "no pin: the dispatch's own runtime image");
    }

    /// (#3112) Tests that cannot get the runtime image say why Docker was
    /// needed and the way to run them on this machine instead, whether or not
    /// the run's read of the sandbox names a remedy.
    #[test]
    #[serial_test::serial] // sets DARKMUX_SANDBOX
    fn tests_without_docker_say_why_docker_and_the_way_to_run_them_here() {
        for sandbox in ["docker", "podman"] {
            let why = under_sandbox(sandbox, || tests_need_docker(darkmux_sandbox::selection().ok().and_then(|s| s.docker_needs())));
            assert!(
                why.starts_with("model-written tests run in a Docker container (`runtime.sandbox` is `docker`): Docker must be installed and running"),
                "{sandbox}: {why}"
            );
            assert!(why.ends_with("; to run them on this machine as your user instead, `darkmux config set runtime.tests_on_host true`"), "{sandbox}: {why}");
        }
    }

    /// (#3846 review) A run may not name a variable darkmux sets itself
    /// (`PATH`, `HOME`, `TMPDIR`, a managed runtime's `NODE_OPTIONS`, any
    /// `DARKMUX_*`): the run is refused on the host and in a container
    /// alike, naming it, so darkmux's own value always holds. A caller's own
    /// name passes.
    #[test]
    fn a_variable_darkmux_sets_is_refused_in_every_placement() {
        let tree = tempfile::TempDir::new().unwrap();
        let placements = [Placement::Host, Placement::Container("node:22".into(), darkmux_sandbox::BackendKind::Docker)];
        for name in ["PATH", "HOME", "TMPDIR", "NODE_OPTIONS", "DARKMUX_SANDBOX"] {
            let env = [(name.to_string(), "/mine".to_string())];
            let run = Run { runtimes: &crate::managed_toolchain::NONE_DECLARED, command: "true", tree: tree.path(), workdir: "", mounts: &[], user: None, name_prefix: "darkmux-test", env: &env };
            for placement in &placements {
                let why = command(placement, &run).err().map(|e| e.0).unwrap_or_default();
                assert!(why.contains(&format!("`{name}`")) && why.contains("darkmux sets"), "{name} under {placement:?}: {why:?}");
            }
        }
        let env = [("SANDBOX_DIR".to_string(), "/s".to_string())];
        let run = Run { runtimes: &crate::managed_toolchain::NONE_DECLARED, command: "true", tree: tree.path(), workdir: "", mounts: &[], user: None, name_prefix: "darkmux-test", env: &env };
        assert!(placements.iter().all(|p| command(p, &run).is_ok()), "a caller's own name passes");
    }

    /// (#3846 review) Below the refusal too, a policy's own variables come
    /// after the run's, so darkmux's `PATH` is the one a sandbox keeps and a
    /// managed runtime's preload is still in `NODE_OPTIONS`.
    #[test]
    fn darkmuxs_variables_follow_the_runs_in_a_policy() {
        let tree = tempfile::TempDir::new().unwrap();
        let env = [("PATH".to_string(), "/mine".to_string()), ("NODE_OPTIONS".to_string(), "--mine".to_string())];
        let run = Run { runtimes: &crate::managed_toolchain::NONE_DECLARED, command: "true", tree: tree.path(), workdir: "", mounts: &[], user: None, name_prefix: "darkmux-test", env: &env };
        let toolchain = darkmux_sandbox::toolchain::Toolchain { path: Some("/darkmux".into()), env: vec![("NODE_OPTIONS".into(), "--require \"/p.cjs\"".into())], ..Default::default() };
        let p = policy_with("unused", "darkmux-test-1", &run, &darkmux_sandbox::SeatbeltBackend, &toolchain);
        let last = |k: &str| p.env.iter().rev().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        assert_eq!(last("PATH").as_deref(), Some("/darkmux"), "{:?}", p.env);
        assert!(last("NODE_OPTIONS").is_some_and(|v| v.ends_with("--require \"/p.cjs\"")), "{:?}", p.env);
    }

    /// (#3846 review) A run's own variables reach its command wherever it
    /// runs: the host's shell, a container's environment, a sandbox's on
    /// the host (carried to its program).
    #[test]
    fn a_runs_variables_reach_its_command_in_every_placement() {
        let tree = tempfile::TempDir::new().unwrap();
        let env = [("SANDBOX_DIR".to_string(), "/a b/it's".to_string())];
        let run = Run { runtimes: &crate::managed_toolchain::NONE_DECLARED, command: "printf %s \"$SANDBOX_DIR\"", tree: tree.path(), workdir: "", mounts: &[], user: None, name_prefix: "darkmux-test", env: &env };
        let (mut host, _) = command(&Placement::Host, &run).unwrap();
        assert_eq!(String::from_utf8_lossy(&host.output().unwrap().stdout), "/a b/it's", "on the host");
        let docker = container_args("node:22", "darkmux-test-1", &run);
        assert!(docker.windows(2).any(|w| w[0] == "-e" && w[1] == "SANDBOX_DIR=/a b/it's"), "in a container: {docker:?}");
        let (seatbelt, _) = darkmux_sandbox::SeatbeltBackend.run(&policy_for("unused", "darkmux-test-1", &run, &darkmux_sandbox::SeatbeltBackend));
        assert!(darkmux_sandbox::SeatbeltBackend::program_environment(&seatbelt).contains(&env[0]), "in a sandbox on the host");
    }

    /// (#3846) Under a backend that sees the tree at its host path, a
    /// space, an apostrophe and `$(...)` in that path are a path to the
    /// mount check, never shell syntax: the check passes where the sentinel
    /// is, fails where it is not, and nothing in the path runs.
    #[test]
    fn a_host_path_with_shell_syntax_is_one_path_to_the_mount_check() {
        let root = tempfile::TempDir::new().unwrap();
        let evil = root.path().join("My Project's $(touch pwned) `touch pwned2`");
        let tree = evil.join("tree");
        std::fs::create_dir_all(&tree).unwrap();
        let cwd = tempfile::TempDir::new().unwrap();
        let run = Run { runtimes: &crate::managed_toolchain::NONE_DECLARED, command: "echo ran", tree: &tree, workdir: "", mounts: &[], user: None, name_prefix: "darkmux-test", env: &[] };
        let script = |p: &SandboxPolicy| p.command[1].clone();
        let shell = |s: &str| std::process::Command::new("/bin/sh").arg("-c").arg(s).current_dir(cwd.path()).output().unwrap();
        let p = policy_for("unused", "darkmux-test-1", &run, &darkmux_sandbox::SeatbeltBackend);
        let missing = shell(&script(&p));
        assert_eq!(missing.status.code(), Some(DOCKER_RUN_FAILED), "no sentinel yet: {missing:?}");
        assert!(String::from_utf8_lossy(&missing.stderr).contains("the tree is not readable in the sandbox"), "{missing:?}");
        write_sentinel(&sentinel_dir_for("darkmux-test-1", &tree).unwrap()).unwrap();
        let present = shell(&script(&p));
        assert!(present.status.success(), "{present:?}");
        assert!(String::from_utf8_lossy(&present.stdout).ends_with(&format!("{STARTED_LINE}\nran\n")), "{present:?}");
        for planted in ["pwned", "pwned2"] {
            assert!(!cwd.path().join(planted).exists() && !evil.join(planted).exists(), "the path ran `touch {planted}`");
        }
    }
}
