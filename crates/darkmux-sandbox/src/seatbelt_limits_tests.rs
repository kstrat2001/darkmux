//! A Seatbelt sandbox's process and memory ceilings with small numbers, each with its inverse (#3643).
//! Skipped where `sandbox-exec` is missing.

use super::*;
use std::time::{Duration, Instant};

struct StateDir {
    _root: tempfile::TempDir,
    prev: Option<std::ffi::OsString>,
}

impl StateDir {
    fn new() -> Self {
        let root = tempfile::TempDir::new().unwrap();
        let prev = std::env::var_os(STATE_DIR_ENV);
        unsafe { std::env::set_var(STATE_DIR_ENV, root.path()) };
        StateDir { _root: root, prev }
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

fn perl(name: &str, limits: Limits, script: &str) -> SandboxPolicy {
    SandboxPolicy {
        name: name.into(),
        image: "unused".into(),
        network: Network::None,
        limits,
        labels: Vec::new(),
        mounts: Vec::new(),
        ports: Vec::new(),
        host_services: Vec::new(),
        refused_ports: Vec::new(),
        stdin: false,
        host_alias: None,
        user: None,
        env: Vec::new(),
        workdir: None,
        entrypoint: Some("/usr/bin/perl".into()),
        command: vec!["-e".into(), script.into()],
        local_server: false,
    }
}

/// Perl's `fork` fails at once where a shell retries for seconds.
const FORK_30: &str = "my $n = 0; for (1 .. 30) { my $p = fork(); last unless defined $p; if ($p == 0) { sleep 3; exit 0 } $n++ } print \"$n\\n\"; 1 while wait() > 0;";

const HOLD_128_MIB: &str = "my $x = \"a\" x (128 * 1024 * 1024); sleep 3; print \"survived\\n\";";

fn started(limits: Limits) -> (usize, String) {
    let _state = StateDir::new();
    let (mut cmd, _) = SeatbeltBackend.run(&perl("darkmux-limits-fork", limits, FORK_30));
    let out = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (stdout.parse().unwrap_or(usize::MAX), String::from_utf8_lossy(&out.stderr).into_owned())
}

/// RLIMIT_NPROC counts every process of the user, so others starting meanwhile move the limit a little (#3643).
#[test]
#[serial_test::serial]
fn a_sandbox_cannot_fork_past_its_process_limit() {
    if !SeatbeltBackend::available() {
        return;
    }
    let (n, stderr) = started(Limits { memory: None, pids: Some(8) });
    assert!(n < 30, "30 forks under a limit of 8; stderr: {stderr}");
    let (all, stderr) = started(Limits::default());
    assert_eq!(all, 30, "with no limit every fork is allowed; stderr: {stderr}");
}

fn held(memory: &str) -> (std::process::Output, Duration) {
    let _state = StateDir::new();
    let limits = Limits { memory: Some(memory.into()), pids: None };
    let (mut cmd, _) = SeatbeltBackend.run(&perl("darkmux-limits-memory", limits, HOLD_128_MIB));
    let began = Instant::now();
    let out = cmd.output().unwrap();
    (out, began.elapsed())
}

#[test]
#[serial_test::serial]
fn a_sandbox_over_its_memory_limit_is_stopped() {
    if !SeatbeltBackend::available() {
        return;
    }
    let (out, took) = held("64m");
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(!stdout.contains("survived"), "128 MiB held under a 64 MiB limit; stderr: {stderr}");
    assert!(!out.status.success(), "{out:?}");
    // The reason is the last line, the one a dispatch error's stderr tail shows.
    let last = stderr.lines().last().unwrap_or_default();
    assert!(last.starts_with("seatbelt: the job was stopped: its own program used "), "{stderr}");
    assert!(last.contains("over the 64 MiB sandbox memory limit (sandbox.memory)"), "{stderr}");
    assert!(last.contains("darkmux config set sandbox.memory <size>"), "{stderr}");
    assert!(!stderr.contains("Killed"), "the shell's notice is suppressed: {stderr}");
    assert!(took < Duration::from_secs(3), "stopped in {took:?}, not when the program ended");
    let (ok, _) = held("512m");
    assert!(String::from_utf8_lossy(&ok.stdout).contains("survived"), "under its limit it runs: {ok:?}");
}

fn shell(name: &str, memory: &str, script: &str) -> std::process::Output {
    let mut p = perl(name, Limits { memory: Some(memory.into()), pids: None }, "");
    p.entrypoint = Some("/bin/sh".into());
    let notice = SeatbeltBackend.memory_notice(name).unwrap();
    p.env = vec![("NOTICE".into(), notice.to_string_lossy().into_owned())];
    p.command = vec!["-c".into(), script.into()];
    SeatbeltBackend.run(&p).0.output().unwrap()
}

/// Why: #3999. As under Docker, where the kernel kills the largest process and the rest of the container goes on.
#[test]
#[serial_test::serial]
fn a_command_over_the_memory_limit_ends_alone_and_its_sandbox_reads_why() {
    if !SeatbeltBackend::available() {
        return;
    }
    let _state = StateDir::new();
    let hold = HOLD_128_MIB.replace('"', "\\\"");
    let script = format!("/usr/bin/perl -e \"{}\"; echo code $?; cat \"$NOTICE\"; (echo forged >> \"$NOTICE\") 2>/dev/null || echo unwritable", hold.replace('$', "\\$"));
    let out = shell("darkmux-limits-command", "64m", &script);
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "the sandbox ended with the command: {out:?}");
    assert!(stdout.starts_with("code 137\nperl was stopped while it held "), "{out:?}");
    assert!(stdout.contains("over the 64 MiB sandbox memory limit\nunwritable\n"), "{out:?}");
    assert!(stderr.contains("seatbelt: perl was stopped while it held ") && !stderr.contains("the job was stopped"), "{stderr}");
    assert!(stderr.lines().any(|l| l.contains("darkmux config set sandbox.memory <size>")), "the operator's remedy: {stderr}");
    let fits = shell("darkmux-limits-command", "512m", &script);
    assert!(String::from_utf8_lossy(&fits.stdout).starts_with("survived\ncode 0\nunwritable"), "under its limit: {fits:?}");
}

/// Why: #3999. Only as many as bring the sandbox back under its limit, the largest first.
#[test]
#[serial_test::serial]
fn only_the_processes_over_the_memory_limit_are_stopped() {
    if !SeatbeltBackend::available() {
        return;
    }
    let _state = StateDir::new();
    let hold = |mib: u32, name: &str| format!("/usr/bin/perl -e 'my $x = q(a) x ({mib} * 1024 * 1024); sleep 4; print qq({name} lived\\n)' & ");
    let out = shell("darkmux-limits-largest", "120m", &format!("{}{}wait; echo done", hold(20, "small"), hold(160, "large")));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("small lived") && stdout.contains("done") && !stdout.contains("large lived"), "{out:?}");
}

#[test]
#[serial_test::serial]
fn a_started_sandbox_is_held_to_its_memory_limit() {
    if !SeatbeltBackend::available() {
        return;
    }
    let _state = StateDir::new();
    let limits = Limits { memory: Some("64m".into()), pids: None };
    let policy = perl("darkmux-limits-start", limits, HOLD_128_MIB);
    let (mut create, handle) = SeatbeltBackend.create(&policy);
    assert!(create.status().unwrap().success());
    let out = SeatbeltBackend.start(&handle).output().unwrap();
    assert!(!String::from_utf8_lossy(&out.stdout).contains("survived"), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("over the 64 MiB sandbox memory limit"), "{out:?}");
}

#[test]
#[serial_test::serial]
fn a_memory_limit_that_is_not_a_size_is_refused() {
    let _state = StateDir::new();
    let limits = Limits { memory: Some("four gigs".into()), pids: None };
    let (mut cmd, _) = SeatbeltBackend.run(&perl("darkmux-limits-bad", limits, "print \"ran\\n\";"));
    let out = cmd.output().unwrap();
    assert_eq!(out.status.code(), Some(125), "{out:?}");
    assert!(out.stdout.is_empty(), "the program ran");
    assert!(String::from_utf8_lossy(&out.stderr).contains("`four gigs` is not a size"), "{out:?}");
}

#[test]
#[serial_test::serial]
fn a_program_killed_by_its_own_signal_keeps_the_shells_notice() {
    if !SeatbeltBackend::available() {
        return;
    }
    let _state = StateDir::new();
    for (signal, code, notice) in [("SEGV", 139, "Segmentation fault: 11"), ("ABRT", 134, "Abort trap: 6")] {
        let limits = Limits { memory: Some("512m".into()), pids: Some(64) };
        let (mut cmd, _) = SeatbeltBackend.run(&perl("darkmux-limits-signal", limits, &format!("kill(\"{signal}\", $$);")));
        let out = cmd.output().unwrap();
        assert_eq!(out.status.code(), Some(code), "{signal}: {out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains(notice), "{signal}: {out:?}");
    }
}

/// Why: #3112.
#[test]
#[serial_test::serial]
fn a_plan_refuses_a_bad_name_or_memory_and_otherwise_carries_the_limits() {
    let _state = StateDir::new();
    let mut p = perl("darkmux-plan-1", Limits { memory: Some("64m".into()), pids: Some(8) }, "1;");
    let (dir, limits) = SeatbeltBackend::planned(&p).unwrap_or_else(|_| panic!("a good policy was refused"));
    assert_eq!(dir.file_name().and_then(|n| n.to_str()), Some("darkmux-plan-1"));
    assert_eq!(limits, ["8".to_string(), (64u64 << 20).to_string(), "64 MiB".to_string()]);
    p.limits = Limits::default();
    assert!(matches!(SeatbeltBackend::planned(&p), Ok((_, l)) if l.iter().all(String::is_empty)));
    let stderr = |cmd: Box<Command>| -> String { cmd.get_args().last().map(|a| a.to_string_lossy().into_owned()).unwrap_or_default() };
    p.limits = Limits { memory: Some("lots".into()), pids: None };
    let bad_memory = SeatbeltBackend::planned(&p).expect_err("`lots` is refused");
    assert!(stderr(bad_memory).contains("`lots` is not a size"));
    p.name = "../escape".into();
    let bad_name = SeatbeltBackend::planned(&p).expect_err("an escaping name is refused");
    assert_eq!(stderr(bad_name), "../escape");
}

/// Why: #3112.
#[test]
#[serial_test::serial]
fn a_create_command_is_the_refusal_or_the_script_that_writes_the_sandbox() {
    let _state = StateDir::new();
    let args = |cmd: &Command| cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>();
    let refused = perl("darkmux-create-1", Limits { memory: Some("0".into()), pids: None }, "1;");
    let (cmd, handle) = SeatbeltBackend::create_command(&refused);
    assert_eq!((handle.backend, handle.id.as_str()), (BackendKind::Seatbelt, "darkmux-create-1"));
    assert!(args(&cmd).last().is_some_and(|m| m.contains("`0` is below the 6m")), "{:?}", args(&cmd));
    let good = perl("darkmux-create-2", Limits { memory: Some("64m".into()), pids: Some(8) }, "print 1;");
    let (cmd, handle) = SeatbeltBackend::create_command(&good);
    assert_eq!(handle.id, "darkmux-create-2");
    let a = args(&cmd);
    assert!(a[1].contains("\"$d/start.sh\""), "writes the start script: {}", a[1]);
    assert!(a[3].ends_with("darkmux-create-2"), "the sandbox's directory: {a:?}");
    assert!(a[4].starts_with("(version 1)"), "the profile: {}", a[4]);
    assert!(a[6].contains("'8' '67108864' '64 MiB' '/usr/bin/perl'"), "the start script carries the limits: {}", a[6]);
}

/// Why: #3112, #3848.
#[test]
fn a_start_script_carries_the_limits_between_the_workdir_and_the_program() {
    let mut p = perl("darkmux-start-1", Limits::default(), "print 1;");
    p.workdir = Some("/w d".into());
    let dir = Path::new("/s/darkmux-start-1");
    let script = SeatbeltBackend::start_script(&p, dir, ["8".into(), "67108864".into(), "64 MiB".into()]);
    let load = "[ -f '/s/darkmux-start-1/env' ] || { echo \"seatbelt: no environment file \"'/s/darkmux-start-1/env' >&2; exit 125; }\n\
                . '/s/darkmux-start-1/env' && rm -f '/s/darkmux-start-1/env' || exit 125\n";
    assert!(script.starts_with(&format!("{load}exec /bin/sh -c ")), "{script}");
    assert!(script.ends_with(" sh '/s/darkmux-start-1' '/w d' '8' '67108864' '64 MiB' '/usr/bin/perl' '-e' 'print 1;'\n"), "{script}");
    let env = SeatbeltBackend::env_file(&p, dir);
    assert!(env.starts_with(&format!("export PATH='{DEFAULT_PATH}'\n")), "{env}");
    assert!(env.contains(&format!("export {CARRIED}2='TMPDIR=/s/darkmux-start-1/tmp'\n")), "the sandbox's own tmp, carried: {env}");
    assert!(!env.contains("export TMPDIR="), "never the launcher's own: {env}");
}

/// Why: #3852.
#[test]
#[serial_test::serial]
fn a_zero_memory_limit_is_refused_by_every_backend() {
    let _state = StateDir::new();
    let limits = Limits { memory: Some("0".into()), pids: None };
    let policy = perl("darkmux-limits-zero", limits, "print \"ran\\n\";");
    let planned = [
        ("seatbelt", SeatbeltBackend.run(&policy)),
        ("docker", crate::DockerBackend.run(&policy)),
        ("docker create", crate::DockerBackend.create(&policy)),
        ("landlock", crate::LandlockBackend.run(&policy)),
        ("landlock create", crate::LandlockBackend.create(&policy)),
    ];
    for (name, (mut cmd, _)) in planned {
        assert_ne!(cmd.get_program(), "docker", "{name} would run docker");
        let out = cmd.output().unwrap();
        assert_eq!(out.status.code(), Some(125), "{name}: {out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("`0` is below the 6m"), "{name}: {out:?}");
    }
}

/// Why: #3848.
#[test]
#[serial_test::serial]
fn a_created_sandboxs_environment_is_on_no_argv() {
    let _state = StateDir::new();
    let mut p = perl("darkmux-env-1", Limits::default(), "print 1;");
    p.env = vec![("API_KEY".into(), "sk-live-s3cr3t".into())];
    let (create, handle) = SeatbeltBackend::create_command(&p);
    let start = SeatbeltBackend.start(&handle);
    for (name, cmd) in [("create", &create), ("start", &start)] {
        let argv: Vec<String> = std::iter::once(cmd.get_program()).chain(cmd.get_args()).map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(argv.iter().all(|a| !a.contains("sk-live-s3cr3t")), "{name} puts the value on its argv: {argv:?}");
    }
    let carried: Vec<String> = create.get_envs().filter_map(|(_, v)| Some(v?.to_string_lossy().into_owned())).collect();
    assert!(carried.iter().any(|v| v.contains(&format!("{CARRIED}0='API_KEY=sk-live-s3cr3t'"))), "create carries it in its environment: {carried:?}");
}

/// Why: #3848. The launcher removes the whole directory at its end, so the file is looked at from outside.
#[test]
#[serial_test::serial]
fn a_started_sandboxs_program_sees_the_policys_environment() {
    if !SeatbeltBackend::available() {
        return;
    }
    let _state = StateDir::new();
    // Made here, so no command line on this host can hold it by chance.
    let token = format!("tok{}x{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos());
    let secret = format!("{token} 'q' $HOME `x`\nline two");
    // Never the value on its argv.
    let marker = format!("mark{}x{}", std::process::id(), token.len() * 7919);
    let mut p = perl("darkmux-env-2", Limits::default(), &format!("sleep 1; print $ENV{{API_KEY}}; # {marker}"));
    p.env = vec![("API_KEY".into(), secret.clone())];
    let (mut create, handle) = SeatbeltBackend.create(&p);
    assert!(create.status().unwrap().success());
    let dir = dir_of("darkmux-env-2").unwrap();
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(dir.join("env")).unwrap().permissions().mode() & 0o777, 0o600, "only its owner reads it");
    let child = SeatbeltBackend.start(&handle).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !dir.join("pid").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let left = dir.join("env").exists();
    std::thread::sleep(Duration::from_millis(300));
    let ps = Command::new("/bin/ps").args(["-A", "-ww", "-o", "args="]).output().unwrap();
    let listing = String::from_utf8_lossy(&ps.stdout).into_owned();
    let out = child.wait_with_output().unwrap();
    assert!(listing.lines().any(|l| l.contains(&marker) && l.contains("perl")), "the listing did not show this sandbox's program");
    let carrying: Vec<&str> = listing.lines().filter(|l| l.contains(&token)).collect();
    assert!(carrying.is_empty(), "a process carries the value on its argv: {carrying:?}");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), secret, "{out:?}");
    assert!(!left, "the environment file outlived its loading");
}

/// Why: #3848. A failed `.` alone ends `sh` with 1.
#[test]
#[serial_test::serial]
fn a_created_sandbox_with_no_environment_file_is_refused() {
    let _state = StateDir::new();
    let p = perl("darkmux-env-3", Limits::default(), "print \"ran\\n\";");
    let (mut create, handle) = SeatbeltBackend.create(&p);
    assert!(create.status().unwrap().success());
    std::fs::remove_file(dir_of("darkmux-env-3").unwrap().join("env")).unwrap();
    let out = SeatbeltBackend.start(&handle).output().unwrap();
    let _ = SeatbeltBackend.remove(&handle).status();
    assert_eq!(out.status.code(), Some(125), "{out:?}");
    assert!(out.stdout.is_empty(), "the program ran: {out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("no environment file"), "{out:?}");
}

/// Why: #3854.
#[test]
#[serial_test::serial]
fn a_prepare_that_fails_leaves_no_directory() {
    let _state = StateDir::new();
    let bin = tempfile::TempDir::new().unwrap();
    let mut wrong = Vec::new();
    for (verb, blocked) in [("run", "profile.sb"), ("run", "tmp"), ("run", "labels"), ("create", "profile.sb"), ("create", "tmp"), ("create", "labels"), ("create", "env"), ("create", "start.sh")] {
        let p = perl("darkmux-prepare-1", Limits::default(), "1;");
        let (mut cmd, _) = if verb == "run" { SeatbeltBackend.run(&p) } else { SeatbeltBackend.create(&p) };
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
    let p = perl("darkmux-prepare-1", Limits::default(), "1;");
    let d = dir_of(&p.name).unwrap();
    let (mut cmd, handle) = SeatbeltBackend.create(&p);
    let out = cmd.env("PATH", crate::shells::path_with_mkdir(bin.path(), ":", "kill -KILL $PPID; exit 1")).output().unwrap();
    assert!(out.status.code().is_none() && d.is_dir(), "the probe did not cut the prepare short: {out:?}");
    assert!(SeatbeltBackend.remove(&handle).status().unwrap().success());
    assert!(!d.exists(), "remove left the directory");
}

/// Why: #3854.
#[test]
#[serial_test::serial]
fn a_taken_name_is_refused_with_its_directory_kept() {
    let _state = StateDir::new();
    let p = perl("darkmux-prepare-1", Limits::default(), "1;");
    let d = dir_of(&p.name).unwrap();
    std::fs::create_dir_all(d.join("tmp/work")).unwrap();
    for (mut cmd, _) in [SeatbeltBackend.run(&p), SeatbeltBackend.create(&p)] {
        let out = cmd.output().unwrap();
        assert_eq!(out.status.code(), Some(125), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("exists"), "{out:?}");
        assert!(d.join("tmp/work").is_dir(), "deleted another sandbox's directory");
    }
}

/// Why: #3848.
#[test]
fn a_create_that_fails_after_the_environment_file_removes_it() {
    let d = tempfile::TempDir::new().unwrap();
    let links = tempfile::TempDir::new().unwrap();
    let link = links.path().join("dmx-1");
    std::os::unix::fs::symlink(d.path().join("tmp"), &link).unwrap();
    std::fs::write(d.path().join("link"), link.to_string_lossy().as_bytes()).unwrap();
    std::fs::create_dir(d.path().join("start.sh")).unwrap();
    let out = Command::new(SH)
        .arg("-c")
        .arg(format!("d=$1\n{}", write_created(RM_DIR)))
        .args(["sh", &d.path().to_string_lossy(), "", "", "start"])
        .env(CREATED_ENV, "export SECRET='x'\n")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(125), "{out:?}");
    assert!(!d.path().join("env").exists(), "the environment file outlived the failed create");
    assert!(!d.path().exists(), "the directory outlived the failed create");
    assert!(!link.is_symlink(), "a local server's short TMPDIR outlived the failed create");
}

/// Why: #3847.
#[test]
fn a_mount_through_links_is_given_each_link_and_nothing_else() {
    let d = tempfile::TempDir::new().unwrap();
    let root = canonical(d.path());
    std::fs::create_dir_all(root.join("real/bin")).unwrap();
    std::os::unix::fs::symlink(root.join("real"), root.join("dotfiles")).unwrap();
    std::os::unix::fs::symlink("dotfiles/bin", root.join("local-bin")).unwrap();
    std::os::unix::fs::symlink("loop-b", root.join("loop-a")).unwrap();
    std::os::unix::fs::symlink("loop-a", root.join("loop-b")).unwrap();
    let mut p = perl("darkmux-links-1", Limits::default(), "1;");
    let mount = |host: PathBuf| Mount { host, at: String::new(), access: Access::ReadOnly };
    p.mounts = vec![mount(root.join("real/bin"))];
    assert_eq!(SeatbeltBackend::link_rule(&p), "", "no link on the way");
    p.mounts = vec![mount(root.join("local-bin")), mount(root.join("loop-a"))];
    let lit = |name: &str| format!("(literal {})", quote(&root.join(name).to_string_lossy()));
    assert_eq!(
        SeatbeltBackend::link_rule(&p),
        format!("(allow file-read-metadata {} {} {} {})\n", lit("dotfiles"), lit("local-bin"), lit("loop-a"), lit("loop-b")),
    );
}

/// Keeps ten children of 16 MiB each, forking another for each one stopped, for 12 seconds at most. Its size is a
/// variable, or Perl builds the string once in the parent.
const REFORK: &str = "my ($end, $mib, %kids) = (time + 12, 16); while (time < $end) { while (keys %kids < 10) { my $p = fork() // last; if (!$p) { my $x = q(a) x ($mib << 20); sleep 12; exit 0 } $kids{$p} = 1 } delete $kids{wait()} } print qq(outlived\\n);";

/// Why: #3999. Stopping the largest never helps here, as the one that forks is small.
#[test]
#[serial_test::serial]
fn a_command_that_starts_its_memory_again_is_stopped_and_its_sandbox_goes_on() {
    if !SeatbeltBackend::available() {
        return;
    }
    let _state = StateDir::new();
    let out = shell("darkmux-limits-refork", "64m", &format!("/usr/bin/perl -e '{REFORK}'; echo code $?"));
    assert!(out.status.success(), "the sandbox ended with the command: {out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "code 137\n", "{out:?}");
}

/// Why: #3999. Stopping the others cannot help when the program itself keeps starting them.
#[test]
#[serial_test::serial]
fn a_program_that_starts_its_memory_again_ends_with_its_sandbox() {
    if !SeatbeltBackend::available() {
        return;
    }
    let _state = StateDir::new();
    let (mut cmd, _) = SeatbeltBackend.run(&perl("darkmux-limits-program", Limits { memory: Some("64m".into()), pids: None }, REFORK));
    let out = cmd.output().unwrap();
    assert_eq!(out.status.code(), Some(137), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).trim_end().lines().last().unwrap_or_default().starts_with("seatbelt: the job was stopped: its processes used "), "{out:?}");
}

/// Why: #3999. A program over the limit alone is ended at once, and no other process is blamed for it.
#[test]
#[serial_test::serial]
fn a_program_over_the_limit_alone_is_not_blamed_on_its_children() {
    if !SeatbeltBackend::available() {
        return;
    }
    let _state = StateDir::new();
    let script = format!("if (!fork()) {{ sleep 6; exit 0 }} {HOLD_128_MIB}");
    let (mut cmd, _) = SeatbeltBackend.run(&perl("darkmux-limits-alone", Limits { memory: Some("64m".into()), pids: None }, &script));
    let out = cmd.output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(137), "{out:?}");
    assert!(stderr.contains("the job was stopped: its own program used ") && !stderr.contains("was stopped while it held"), "{stderr}");
}
