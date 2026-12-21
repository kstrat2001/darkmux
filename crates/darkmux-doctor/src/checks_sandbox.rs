//! The sandbox every isolated run uses (`runtime.sandbox`), and whether it can run here. Docker's own rows
//! are asked only when the sandbox is Docker: #3112.

use crate::{not_applicable, Check, Status};
use darkmux_sandbox::BackendKind;
use darkmux_types::config_access::Source;

pub(crate) const SANDBOX_CHECK_NAME: &str = "sandbox";

pub(crate) const UNDECIDED_CHECK_NAME: &str = "undecided sandboxes";

/// Sandboxes that may still run but whose launcher darkmux cannot show is its own; `None` without any.
pub(crate) fn check_undecided_sandboxes() -> Option<Check> {
    if !darkmux_sandbox::SeatbeltBackend::available() {
        return None;
    }
    undecided_row(&darkmux_sandbox::seatbelt::undecided_sandboxes())
}

pub(crate) fn undecided_row(found: &[darkmux_sandbox::seatbelt::Undecided]) -> Option<Check> {
    if found.is_empty() {
        return None;
    }
    let names = found.iter().map(|u| format!("`{}`", u.name)).collect::<Vec<_>>().join(", ");
    Some(Check {
        name: UNDECIDED_CHECK_NAME.into(),
        status: Status::Warn,
        message: format!("{names} may still run, and darkmux cannot show it started them, so it will neither stop nor remove them"),
        hint: Some(found.iter().map(|u| u.remedy()).collect::<Vec<_>>().join("\n")),
    })
}

/// As every entry point that starts a sandbox resolves it.
pub(crate) fn configured() -> (Result<BackendKind, String>, Source) {
    // One read, so the backend and its tier agree. A refused value still names its tier, for the remedy.
    match darkmux_sandbox::selection() {
        Ok(s) => (Ok(s.kind), s.source),
        Err(why) => (Err(why), darkmux_types::config_access::sandbox_with_source().map_or(Source::BuiltIn, |(_, s)| s)),
    }
}

pub(crate) const SANDBOX_MEMORY_CHECK_NAME: &str = "sandbox memory";

/// Fails a size some backend cannot take: every entry point refuses it: #3112.
pub(crate) fn check_sandbox_memory() -> Check {
    let (value, source) = darkmux_types::config_access::sandbox_memory_with_source();
    sandbox_memory_row(&value, source)
}

pub(crate) fn sandbox_memory_row(value: &str, source: Source) -> Check {
    let name = SANDBOX_MEMORY_CHECK_NAME.to_string();
    if let Some(problem) = darkmux_types::config_access::sandbox_memory_problem_of(value, source) {
        return Check { name, status: Status::Fail, message: format!("every entry point refuses it: {problem}"), hint: None };
    }
    let bytes = darkmux_types::size::sandbox_memory_bytes(value).unwrap_or_default();
    let from = match source {
        Source::Env => format!("`{}`", darkmux_types::config_access::SANDBOX_MEMORY_ENV),
        Source::Config => "`sandbox.memory` in config.json".to_string(),
        Source::BuiltIn => "the built-in default".to_string(),
    };
    Check {
        name,
        status: Status::Pass,
        message: format!(
            "`{value}` ({}, from {from}): a sandbox whose processes hold more is stopped. \
             `darkmux config set sandbox.memory <size>` changes it; a running `darkmux client serve` \
             keeps the value it started with for its previews until it is restarted",
            darkmux_types::size::human_bytes(bytes)
        ),
        hint: None,
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Here {
    /// So a Docker problem can name the way to need no Docker.
    pub(crate) on_host: Option<BackendKind>,
    pub(crate) landlock_abi: Option<u32>,
}

impl Here {
    pub(crate) fn now() -> Here {
        let on_host = if darkmux_sandbox::SeatbeltBackend::available() {
            Some(BackendKind::Seatbelt)
        } else {
            darkmux_sandbox::LandlockBackend::available().ok().map(|()| BackendKind::Landlock)
        };
        Here { on_host, landlock_abi: darkmux_platform::current().confine_support().landlock_abi }
    }
}

/// `docker` is the `docker runtime` row, so Docker is never probed twice. `host_runtime` is the runtime a
/// dispatch would choose and identity-check; `None` reads as not checked: #3112.
pub(crate) fn sandbox_row(
    selected: &Result<BackendKind, String>,
    source: Source,
    docker: Option<&Check>,
    here: Here,
    host_runtime: Option<&Result<String, String>>,
) -> Check {
    let check = |status, message: String, hint: Option<String>| Check { name: SANDBOX_CHECK_NAME.into(), status, message, hint };
    let kind = match selected {
        Ok(kind) => *kind,
        Err(why) => return check(Status::Fail, format!("no sandbox can run, so nothing isolated (a dispatch, a lab run's tests, the mods gate) can start: {why}"), None),
    };
    let named = format!("`{}` ({})", darkmux_sandbox::setting_value(kind), from(source));
    match (kind, docker) {
        (BackendKind::Seatbelt, _) => {
            host_row(&named, &format!("macOS Seatbelt ({})", darkmux_sandbox::seatbelt::SANDBOX_EXEC), kind, host_runtime, source)
        }
        (BackendKind::Landlock, _) => {
            let abi = here.landlock_abi.map_or_else(|| "ABI unknown".to_string(), |abi| format!("ABI {abi}"));
            host_row(&named, &format!("Linux namespaces and Landlock ({abi})"), kind, host_runtime, source)
        }
        (BackendKind::Docker, Some(row)) if row.status == Status::Pass => {
            check(Status::Pass, format!("{named}: every isolated run here runs in a Docker container ({})", row.message), None)
        }
        (BackendKind::Docker, row) => check(
            row.map_or(Status::Warn, |r| r.status),
            format!("{named}: Docker cannot run isolated work here yet (see `docker runtime`)"),
            here.on_host.map(|alternative| match alternative {
                BackendKind::Landlock => {
                    "to need no Docker here, `darkmux config set runtime.sandbox landlock` (the kernel's own sandbox)".to_string()
                }
                _ => "to need no Docker on this Mac, `darkmux config set runtime.sandbox seatbelt` (macOS's own sandbox)".to_string(),
            }),
        ),
    }
}

/// The selection already refused a sandbox this host lacks, so only its runtime is judged.
fn host_row(named: &str, what: &str, kind: BackendKind, host_runtime: Option<&Result<String, String>>, source: Source) -> Check {
    let check = |status, message: String, hint: Option<String>| Check { name: SANDBOX_CHECK_NAME.into(), status, message, hint };
    match host_runtime {
        Some(Err(why)) => check(
            Status::Fail,
            format!("{named}: {what} is here, but no dispatch can start: its runtime cannot run: {why}"),
            Some(format!(
                "restart the darkmux process that will dispatch; or: {}",
                darkmux_sandbox::way_back_to_docker_given(darkmux_sandbox::setting_value(kind), source)
            )),
        ),
        Some(Ok(program)) => check(
            Status::Pass,
            format!(
                "{named}: {what}; a darkmux started now runs its runtime as `{program}`, so Docker is \
                 not needed. A darkmux process already running since this one was replaced (the daemon after an upgrade) \
                 is not seen here, and refuses until it restarts"
            ),
            None,
        ),
        None => check(Status::Pass, format!("{named}: {what} runs every isolated run here; Docker is not needed"), None),
    }
}

/// A machine with no pinned build warns: a sandbox for a project that declares the runtime is refused there.
/// Under Docker nothing is asked, since the image has its own runtimes: #3561.
pub(crate) fn managed_runtime_rows(
    selected: &Result<BackendKind, String>,
    statuses: impl FnOnce() -> Vec<(&'static darkmux_crew::managed_toolchain::Runtime, darkmux_crew::managed_toolchain::Status)>,
    c_library: Option<darkmux_platform::CLibrary>,
) -> Vec<Check> {
    let names = || darkmux_crew::managed_toolchain::RUNTIMES.iter().map(|r| format!("managed {}", r.name));
    match selected {
        Ok(kind) if kind.on_host() => statuses().into_iter().map(|(r, s)| runtime_row(*kind, r, s, c_library)).collect(),
        Ok(_) => names().map(|n| not_applicable(&n, "a container runs its image's own runtimes")).collect(),
        Err(_) => names().map(|n| not_applicable(&n, "no sandbox can run here (see `sandbox`)")).collect(),
    }
}

pub(crate) fn managed_runtimes_on(selected: &Result<BackendKind, String>, platform: &dyn darkmux_platform::Platform) -> Vec<Check> {
    managed_runtime_rows(selected, || darkmux_crew::managed_toolchain::statuses_on(platform), platform.c_library())
}

/// `c_library` names why no build is pinned, when it is musl.
fn runtime_row(
    kind: BackendKind,
    runtime: &darkmux_crew::managed_toolchain::Runtime,
    status: darkmux_crew::managed_toolchain::Status,
    c_library: Option<darkmux_platform::CLibrary>,
) -> Check {
    use darkmux_crew::managed_toolchain::Status as Rt;
    let check = |status, message: String, hint: Option<String>| Check { name: format!("managed {}", runtime.name), status, message, hint };
    let display = runtime.display;
    let others = "a project's own declaration (for Node `.nvmrc`, `.node-version` or `engines.node`) picks a pinned version \
                  and requires it (the sandbox is refused when it cannot be had); a project that declares no version gets \
                  this build when it can be had and otherwise runs without it";
    match status {
        Rt::Installed(i) => check(
            Status::Pass,
            format!(
                "{display} {} at {} (verified against its pinned SHA-256 when installed): first on the PATH of a \
                 sandbox darkmux starts here for a project that declares no version; {others}",
                i.pin.version,
                i.dir.display()
            ),
            None,
        ),
        Rt::WillFetch(pin) => check(
            Status::Pass,
            format!(
                "{display} {} is fetched from {} and verified against its pinned SHA-256 on first use, then first on \
                 the PATH of a sandbox darkmux starts here for a project that declares no version; {others}",
                pin.version,
                pin.url
            ),
            None,
        ),
        Rt::WhenDeclared(builds) => check(Status::Pass, when_declared_message(display, &builds), None),
        Rt::Unsupported => check(
            Status::Warn,
            format!(
                "darkmux pins no {display} build for this machine's {}: under `{}` a sandbox for a project that \
                 declares a {display} version is refused here, and one for a project that declares none runs without \
                 darkmux's {display}",
                match c_library {
                    Some(darkmux_platform::CLibrary::Musl) => "C library (musl: the official builds link glibc)",
                    _ => "CPU",
                },
                darkmux_sandbox::setting_value(kind)
            ),
            Some(format!(
                "to run in a container instead, `darkmux config set {} {}`",
                darkmux_sandbox::SANDBOX_KEY,
                darkmux_sandbox::setting_value(BackendKind::Docker)
            )),
        ),
    }
}

/// A pass even with none pinned here: only a lab workload that declares the runtime asks for it: #3831.
fn when_declared_message(display: &str, builds: &[(darkmux_crew::managed_toolchain::Pin, Option<darkmux_crew::managed_toolchain::Installed>)]) -> String {
    if builds.is_empty() {
        return format!(
            "supplied only to a lab run whose workload declares it (`workload.runtimes`), and no {display} build is \
             pinned for this machine: a lab workload that declares {display} is refused here, and nothing else needs it"
        );
    }
    let each: Vec<String> = builds
        .iter()
        .map(|(pin, got)| match got {
            Some(i) => format!("{display} {} at {} (verified against its pinned SHA-256 when installed)", pin.version, i.dir.display()),
            None => format!("{display} {}, fetched from {} and verified against its pinned SHA-256 on first use", pin.version, pin.url),
        })
        .collect();
    format!(
        "supplied only to a lab run whose workload declares it (`workload.runtimes`), first on its sandbox's PATH: {}; \
         a sandbox whose workload declares no {display} gets none from darkmux",
        each.join("; ")
    )
}

/// User mission configs whose step messages name `/workspace`, which only the container has: #3112.
pub(crate) fn check_mission_config_workspace_paths() -> Check {
    check_mission_config_workspace_paths_in(&darkmux_crew::loader::mission_configs_dir())
}

pub(crate) fn check_mission_config_workspace_paths_in(dir: &std::path::Path) -> Check {
    let name = "mission config workspace paths";
    let mut found: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .filter_map(|p| {
            let doc: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&p).ok()?).ok()?;
            let at = darkmux_crew::mission_config::workspace_paths::container_workspace_messages(&doc);
            (!at.is_empty()).then(|| format!("{} ({})", p.display(), at.join(", ")))
        })
        .collect();
    found.sort();
    if found.is_empty() {
        return Check { name: name.into(), status: Status::Pass, message: "no user mission config names `/workspace` in a step message".into(), hint: None };
    }
    Check {
        name: name.into(),
        status: Status::Warn,
        message: format!(
            "a step message names the container's `/workspace`: {}. Under a sandbox on the host the runtime renames it \
             at run time, but only in the text the model reads",
            found.join("; ")
        ),
        hint: Some(
            "write `${WORKSPACE_ROOT}` in its place: the step names the tree where its sandbox sees it, `/workspace` in a container"
                .into(),
        ),
    }
}

fn from(source: Source) -> &'static str {
    match source {
        Source::Env => "from DARKMUX_SANDBOX",
        Source::Config => "from config.json",
        _ => "this machine's default",
    }
}

/// `probe` never runs unless the sandbox is Docker: it can take seconds against a wedged daemon: #3112.
pub(crate) fn docker_only(selected: &Result<BackendKind, String>, name: &str, probe: impl FnOnce() -> Check) -> Check {
    match selected {
        Ok(BackendKind::Docker) => probe(),
        Ok(kind) => not_applicable(
            name,
            &format!("Docker is not needed: `runtime.sandbox` is `{}`", darkmux_sandbox::setting_value(*kind)),
        ),
        Err(_) => not_applicable(name, "no sandbox can run here, so Docker is not asked (see `sandbox`)"),
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn the_sandbox_memory_row_names_the_value_and_where_it_came_from() {
        let default = sandbox_memory_row("4g", Source::BuiltIn);
        assert_eq!(default.status, Status::Pass);
        assert!(default.message.contains("`4g` (4 GiB, from the built-in default)"), "{}", default.message);
        assert!(default.message.contains("`darkmux client serve` keeps the value it started with"), "{}", default.message);
        let config = sandbox_memory_row("16g", Source::Config);
        assert!(config.message.contains("16 GiB, from `sandbox.memory` in config.json"), "{}", config.message);
        let env = sandbox_memory_row("8g", Source::Env);
        assert!(env.message.contains("from `DARKMUX_SANDBOX_MEMORY`"), "{}", env.message);
        let bad = sandbox_memory_row("lots", Source::Config);
        assert_eq!(bad.status, Status::Fail);
        assert!(bad.message.contains("config.json key `sandbox.memory`") && bad.message.contains("`lots` is not a size"), "{}", bad.message);
    }

    use super::*;

    /// Why: #3112.
    #[test]
    fn a_user_mission_config_naming_workspace_is_named_with_the_placeholder() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("review-judged.json"),
            r#"{"phases":[{"tasks":[{"steps":[{"config":{"message":"mounted at `/workspace/<source>`"}}]}]}]}"#,
        )
        .unwrap();
        std::fs::write(dir.path().join("fine.json"), r#"{"message":"at `${WORKSPACE_ROOT}/<source>`"}"#).unwrap();
        let c = check_mission_config_workspace_paths_in(dir.path());
        assert_eq!(c.status, Status::Warn);
        assert!(c.message.contains("review-judged.json") && !c.message.contains("fine.json"), "{}", c.message);
        assert!(c.hint.as_deref().unwrap_or("").contains("${WORKSPACE_ROOT}"), "{:?}", c.hint);
        std::fs::remove_file(dir.path().join("review-judged.json")).unwrap();
        assert_eq!(check_mission_config_workspace_paths_in(dir.path()).status, Status::Pass);
        assert_eq!(check_mission_config_workspace_paths_in(&dir.path().join("none")).status, Status::Pass);
    }

    const MAC: Here = Here { on_host: Some(BackendKind::Seatbelt), landlock_abi: None };

    fn row(status: Status, message: &str) -> Check {
        Check { name: "docker runtime".into(), status, message: message.into(), hint: Some("Start Docker Desktop".into()) }
    }

    #[test]
    fn seatbelt_passes_and_needs_no_docker() {
        let c = sandbox_row(&Ok(BackendKind::Seatbelt), Source::BuiltIn, None, MAC, Some(&Ok("/x/darkmux runtime".into())));
        assert_eq!((c.name.as_str(), c.status), (SANDBOX_CHECK_NAME, Status::Pass));
        for part in ["`seatbelt`", "this machine's default", "Docker is not needed"] {
            assert!(c.message.contains(part), "missing `{part}` in: {}", c.message);
        }
    }

    /// Doctor asks a dispatch's own identity check, about this process's executable. Why: #3112.
    #[test]
    fn a_seatbelt_default_with_no_runnable_runtime_fails() {
        let why = "darkmux was replaced since this process started; Restart this darkmux process";
        let c = sandbox_row(&Ok(BackendKind::Seatbelt), Source::BuiltIn, None, MAC, Some(&Err(why.into())));
        assert_eq!(c.status, Status::Fail);
        assert!(c.message.contains(why) && c.message.contains("`seatbelt`"), "{}", c.message);
        assert!(c.hint.as_deref().unwrap_or("").contains("darkmux config set runtime.sandbox docker"), "{:?}", c.hint);
        // The way back is the env var's own: a `config set` under it would change nothing.
        let env = sandbox_row(&Ok(BackendKind::Seatbelt), Source::Env, None, MAC, Some(&Err(why.into())));
        assert!(env.hint.as_deref().unwrap_or("").contains("export DARKMUX_SANDBOX=docker"), "{:?}", env.hint);
        let ok = sandbox_row(&Ok(BackendKind::Seatbelt), Source::BuiltIn, None, MAC, Some(&Ok("/opt/homebrew/bin/darkmux runtime".into())));
        assert_eq!(ok.status, Status::Pass);
        assert!(ok.message.contains("/opt/homebrew/bin/darkmux runtime"), "{}", ok.message);
    }

    #[test]
    fn a_sandbox_that_cannot_run_here_fails() {
        let why = "runtime.sandbox is `seatbelt`, but this host has no /usr/bin/sandbox-exec";
        let c = sandbox_row(&Err(why.into()), Source::Config, None, Here::default(), None);
        assert_eq!(c.status, Status::Fail);
        assert!(c.message.contains(why), "{}", c.message);
    }

    #[test]
    fn landlock_passes_naming_its_abi() {
        let here = Here { on_host: Some(BackendKind::Landlock), landlock_abi: Some(9) };
        let c = sandbox_row(&Ok(BackendKind::Landlock), Source::BuiltIn, None, here, Some(&Ok("/usr/bin/darkmux runtime".into())));
        assert_eq!(c.status, Status::Pass);
        for part in ["`landlock`", "this machine's default", "Landlock (ABI 9)", "Docker is not needed"] {
            assert!(c.message.contains(part), "missing `{part}` in: {}", c.message);
        }
        let failed = sandbox_row(&Ok(BackendKind::Landlock), Source::Config, None, here, Some(&Err("replaced".into())));
        assert_eq!(failed.status, Status::Fail);
        assert!(failed.hint.as_deref().unwrap_or("").contains("`runtime.sandbox` is `landlock`"), "{:?}", failed.hint);
    }

    #[test]
    fn docker_is_as_ready_as_its_own_row_says() {
        let up = sandbox_row(&Ok(BackendKind::Docker), Source::Config, Some(&row(Status::Pass, "ready")), MAC, None);
        assert_eq!(up.status, Status::Pass);
        assert!(up.message.contains("`docker` (from config.json)"), "{}", up.message);

        let down = row(Status::Warn, "the daemon isn't reachable");
        let mac = sandbox_row(&Ok(BackendKind::Docker), Source::Config, Some(&down), MAC, None);
        assert_eq!(mac.status, Status::Warn);
        assert!(mac.message.contains("docker runtime"), "{}", mac.message);
        assert!(mac.hint.as_deref().unwrap_or("").contains("darkmux config set runtime.sandbox seatbelt"), "{:?}", mac.hint);
        let linux = sandbox_row(&Ok(BackendKind::Docker), Source::BuiltIn, Some(&down), Here::default(), None);
        assert!(!linux.hint.as_deref().unwrap_or("").contains("seatbelt"), "{:?}", linux.hint);
        let confinable = Here { on_host: Some(BackendKind::Landlock), landlock_abi: Some(9) };
        let landlock = sandbox_row(&Ok(BackendKind::Docker), Source::BuiltIn, Some(&down), confinable, None);
        assert!(landlock.hint.as_deref().unwrap_or("").contains("darkmux config set runtime.sandbox landlock"), "{:?}", landlock.hint);
    }

    #[test]
    fn a_docker_row_is_asked_only_under_docker() {
        let asked = std::cell::Cell::new(0);
        let probe = || {
            asked.set(asked.get() + 1);
            row(Status::Warn, "probed")
        };
        let skipped = docker_only(&Ok(BackendKind::Seatbelt), "docker runtime", probe);
        assert_eq!(asked.get(), 0, "the Docker probe ran under Seatbelt");
        assert_eq!((skipped.name.as_str(), skipped.status), ("docker runtime", Status::Pass));
        assert!(skipped.message.contains("Docker is not needed: `runtime.sandbox` is `seatbelt`"), "{}", skipped.message);
        assert!(skipped.hint.is_none());

        let refused = docker_only(&Err("bad".into()), "docker runtime", probe);
        assert_eq!(asked.get(), 0);
        assert!(refused.message.contains("see `sandbox`"), "{}", refused.message);

        let ran = docker_only(&Ok(BackendKind::Docker), "docker runtime", probe);
        assert_eq!(asked.get(), 1);
        assert_eq!(ran.message, "probed");
    }

    /// Why: #3561.
    #[test]
    fn the_managed_runtime_rows_name_the_verified_install_or_the_first_use_fetch() {
        use darkmux_crew::managed_toolchain::{Installed, Status as Rt, NODE};
        let pin = NODE.pins[0];
        let seatbelt = Ok(BackendKind::Seatbelt);
        let installed = Installed { pin, dir: std::path::PathBuf::from("/h/.darkmux/toolchains/node-26.13.1-darwin-arm64"), env: Vec::new() };
        let rows = managed_runtime_rows(&seatbelt, || vec![(&NODE, Rt::Installed(installed.clone()))], None);
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].name.as_str(), rows[0].status), ("managed node", Status::Pass));
        assert!(rows[0].message.contains("Node 26.13.1") && rows[0].message.contains("/h/.darkmux/toolchains/node-26.13.1-darwin-arm64") && rows[0].message.contains("verified"), "{}", rows[0].message);
        let rows = managed_runtime_rows(&seatbelt, || vec![(&NODE, Rt::WillFetch(pin))], None);
        assert_eq!(rows[0].status, Status::Pass);
        assert!(rows[0].message.contains("Node 26.13.1") && rows[0].message.contains("first use") && rows[0].message.contains("nodejs.org"), "{}", rows[0].message);
        assert!(rows[0].message.contains("declares no version") && rows[0].message.contains("runs without it"), "{}", rows[0].message);
        let rows = managed_runtime_rows(&Ok(BackendKind::Landlock), || vec![(&NODE, Rt::Unsupported)], Some(darkmux_platform::CLibrary::Glibc));
        assert_eq!(rows[0].status, Status::Warn, "only a project that declares Node is refused here");
        assert!(rows[0].message.contains("declares a Node version is refused") && rows[0].message.contains("declares none runs without"), "{}", rows[0].message);
        assert!(rows[0].message.contains("CPU") && !rows[0].message.contains("musl"), "{}", rows[0].message);
        let rows = managed_runtime_rows(&Ok(BackendKind::Landlock), || vec![(&NODE, Rt::Unsupported)], Some(darkmux_platform::CLibrary::Musl));
        assert!(rows[0].message.contains("C library (musl") && !rows[0].message.contains("CPU"), "the reason is the C library: {}", rows[0].message);
        assert!(rows[0].hint.as_deref().unwrap_or("").contains("runtime.sandbox docker"), "{:?}", rows[0].hint);
        let asked = std::cell::Cell::new(false);
        let rows = managed_runtime_rows(&Ok(BackendKind::Docker), || {
            asked.set(true);
            Vec::new()
        }, None);
        assert_eq!(rows.len(), darkmux_crew::managed_toolchain::RUNTIMES.len(), "one row per runtime even when not applicable");
        assert!(rows[0].message.contains("not applicable") && !asked.get(), "{}", rows[0].message);
        assert!(managed_runtime_rows(&Err("no".into()), Vec::new, None)[0].message.contains("not applicable"));
    }

    /// Why: #3831.
    #[test]
    fn a_declared_only_runtime_row_names_its_builds_and_when_it_is_supplied() {
        use darkmux_crew::managed_toolchain::{Installed, Status as Rt, PYTHON};
        let pin = PYTHON.pins[0];
        let seatbelt = Ok(BackendKind::Seatbelt);
        let rows = managed_runtime_rows(&seatbelt, || vec![(&PYTHON, Rt::WhenDeclared(vec![(pin, None)]))], None);
        assert_eq!((rows[0].name.as_str(), rows[0].status), ("managed python", Status::Pass));
        let m = &rows[0].message;
        assert!(m.contains("workload.runtimes") && m.contains("Python 3.13.18") && m.contains(pin.url) && m.contains("first use"), "{m}");
        assert!(m.contains("declares no Python gets none"), "{m}");
        let installed = Installed { pin, dir: std::path::PathBuf::from("/h/.darkmux/toolchains/python-3.13.18-darwin-arm64"), env: Vec::new() };
        let rows = managed_runtime_rows(&seatbelt, || vec![(&PYTHON, Rt::WhenDeclared(vec![(pin, Some(installed))]))], None);
        assert!(rows[0].message.contains("/h/.darkmux/toolchains/python-3.13.18-darwin-arm64") && !rows[0].message.contains("first use"), "{}", rows[0].message);
        // Never a standing warning about "a project", which cannot declare Python.
        let rows = managed_runtime_rows(&seatbelt, || vec![(&PYTHON, Rt::WhenDeclared(Vec::new()))], None);
        assert_eq!(rows[0].status, Status::Pass);
        let m = &rows[0].message;
        assert!(m.contains("no Python build is pinned for this machine") && m.contains("a lab workload that declares Python is refused here"), "{m}");
        assert!(!m.contains("project"), "{m}");
        let names: Vec<String> = managed_runtime_rows(&Ok(BackendKind::Docker), Vec::new, None).into_iter().map(|r| r.name).collect();
        assert_eq!(names, ["managed node", "managed python", "managed postgres"], "one row per runtime under Docker too");
    }

    #[test]
    fn undecided_sandboxes_warn_with_their_remedies() {
        use darkmux_sandbox::seatbelt::Undecided;
        assert!(undecided_row(&[]).is_none());
        let u = |name: &str| Undecided { name: name.into(), dir: std::path::PathBuf::from(format!("/s/{name}")), pid: Some(9) };
        let row = undecided_row(&[u("a"), u("b")]).unwrap();
        assert_eq!((row.name.as_str(), row.status), (UNDECIDED_CHECK_NAME, Status::Warn));
        assert!(row.message.contains("`a`, `b`"), "{}", row.message);
        let hint = row.hint.unwrap();
        assert_eq!(hint.lines().count(), 2, "{hint}");
        assert!(hint.contains("rm -rf '/s/a'") && hint.contains("rm -rf '/s/b'"), "{hint}");
    }
}
