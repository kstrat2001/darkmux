//! (#3112) What every sandbox backend must do, run against each backend; opt-in (`--run-ignored only`) since it
//! starts real sandboxes. Its #3559 cases hold a listener beyond the loopback to darkmux's promise, not the kernel's.

use crate::bounded_command::{run_bounded, Bounded};
use darkmux_sandbox::{Access, Having, Limits, Mount, Network, Query, SandboxBackend, SandboxHandle, SandboxPolicy};
use std::path::Path;
use std::time::{Duration, Instant};

/// Its value the sandbox's name, so a listing finds only this suite's sandboxes.
const LABEL: &str = "darkmux.sandbox.conformance";

/// A second key, for a neighbor a listing by [`LABEL`] must not return.
const OTHER: &str = "darkmux.sandbox.conformance-other";

fn a_name() -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("darkmux-conformance-{}-{n}", std::process::id())
}

pub struct Host {
    pub image: &'static str,
    pub route_probe: &'static str,
    pub serve: fn(u16) -> String,
    pub tcp_probe: fn(u16) -> String,
    pub unix_probe: fn(&str) -> String,
    pub serve_any: fn(u16) -> String,
    /// (#3559) Recorded, not wanted, on a sandbox on the host: Seatbelt cannot tell a loopback bind from any other.
    pub every_address_reaches_the_lan: bool,
    /// (#3559) From a process group of its own; writes `listening <port>` (or `refused`) to `said`, then serves.
    pub listen_beyond: fn(u16) -> String,
    /// (#3559) Recorded, so a change in what a backend refuses shows.
    pub listens_beyond: bool,
    /// (#3567) `0` is a port the kernel picks; writes `listening <port>` (or `refused`) to `said`, then serves.
    pub listen_loopback: fn(u16) -> String,
    /// (#3559) `None` for a container: its processes cannot name a host group.
    pub join_group: Option<fn(u32) -> String>,
    pub new_group: fn(&str) -> String,
    /// Recorded, so a change shows: false since #3559 under Seatbelt, whose sandbox is its launcher's session.
    pub a_new_group_outlives_the_program: bool,
    pub host_group: fn(&str) -> Option<u32>,
    /// (#3112) Stops at the first fork refused, never a shell that retries a fork for seconds.
    pub fork_30: &'static str,
    pub hold_128_mib: &'static str,
    /// Renames `$w` to `$t` and prints `moved` or `refused`: one `rename(2)`, since GNU `mv` copies and deletes
    /// across mounts. Why: #3876.
    pub rename: &'static str,
    /// Recorded, so a change shows.
    pub holds_processes: bool,
    pub holds_memory: bool,
}

/// A zombie runs nothing and is not counted.
fn group_members(group: u32) -> usize {
    let ps = std::process::Command::new("/bin/ps").args(["-A", "-o", "pgid=,stat="]).output().unwrap();
    String::from_utf8_lossy(&ps.stdout)
        .lines()
        .filter(|l| {
            let mut f = l.split_whitespace();
            f.next() == Some(group.to_string().as_str()) && !f.next().is_some_and(|stat| stat.starts_with('Z'))
        })
        .count()
}

/// Its guard runs a moment after its launcher ends.
fn group_empties(group: u32, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    while group_members(group) > 0 {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

fn ws(backend: &dyn SandboxBackend, tree: &Path) -> String {
    backend.place(&Mount { host: tree.to_path_buf(), at: "/workspace".to_string(), access: Access::ReadWrite })
}

fn policy(backend: &dyn SandboxBackend, image: &str, tree: &Path, script: &str) -> SandboxPolicy {
    let name = a_name();
    SandboxPolicy {
        labels: vec![(LABEL.to_string(), name.clone())],
        name,
        image: image.to_string(),
        network: Network::None,
        limits: Limits { memory: Some("256m".to_string()), pids: Some(64) },
        mounts: vec![Mount { host: tree.to_path_buf(), at: "/workspace".to_string(), access: Access::ReadWrite }],
        ports: Vec::new(),
        stdin: false,
        host_services: Vec::new(),
        refused_ports: Vec::new(),
        host_alias: None,
        user: None,
        env: Vec::new(),
        workdir: Some(ws(backend, tree)),
        entrypoint: Some("sh".to_string()),
        command: vec!["-c".to_string(), script.to_string()],
        local_server: false,
    }
}

struct Removed<'a>(&'a dyn SandboxBackend, SandboxHandle);

impl Drop for Removed<'_> {
    fn drop(&mut self) {
        let _ = run_bounded(self.0.remove(&self.1), Duration::from_secs(30));
    }
}

fn run_ok(backend: &dyn SandboxBackend, policy: &SandboxPolicy) -> String {
    let (cmd, handle) = backend.run(policy);
    let _removed = Removed(backend, handle);
    match run_bounded(cmd, Duration::from_secs(60)) {
        Bounded::Finished { success: true, stdout, .. } => String::from_utf8_lossy(&stdout).into_owned(),
        other => panic!("{} did not succeed: {}", policy.name, describe(&other)),
    }
}

fn describe(ran: &Bounded) -> String {
    match ran {
        Bounded::Finished { code, stdout, stderr, .. } => format!(
            "exit {code:?}, stdout {:?}, stderr {:?}",
            String::from_utf8_lossy(stdout),
            String::from_utf8_lossy(stderr)
        ),
        other => format!("{other:?}"),
    }
}

fn listed(backend: &dyn SandboxBackend, key: &str) -> Vec<String> {
    let query = Query::labeled(key);
    let Bounded::Finished { success: true, stdout, .. } = run_bounded(backend.list(&query), Duration::from_secs(30)) else {
        panic!("the backend could not list its sandboxes");
    };
    backend.parse_list(&query, &String::from_utf8_lossy(&stdout)).into_iter().filter_map(|l| l.labels[0].clone()).collect()
}

fn until_listed_by(backend: &dyn SandboxBackend, key: &str, name: &str, want: bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let found = listed(backend, key).iter().any(|v| v == name);
        if found == want || Instant::now() > deadline {
            return found == want;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn until_listed(backend: &dyn SandboxBackend, name: &str, want: bool) -> bool {
    until_listed_by(backend, LABEL, name, want)
}

fn len(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn sees_the_mounted_tree_and_nothing_else(backend: &dyn SandboxBackend, host: &Host) {
    let image = host.image;
    let root = tempfile::TempDir::new().unwrap();
    let tree = root.path().join("tree");
    std::fs::create_dir(&tree).unwrap();
    std::fs::write(tree.join("a.txt"), "hello").unwrap();
    std::fs::write(root.path().join("secret.txt"), "keep out").unwrap();
    let at = ws(backend, &tree);
    let mut script = format!("cat '{at}/a.txt' && test ! -e '{}'", root.path().join("secret.txt").display());
    // A backend that cannot place a mount sees the tree at its own path.
    if Path::new(&at) != tree.canonicalize().unwrap() {
        script.push_str(&format!(" && test ! -e '{}'", tree.join("a.txt").display()));
    }
    assert_eq!(run_ok(backend, &policy(backend, image, &tree, &script)), "hello");
}

fn read_only_mounts_refuse_writes(backend: &dyn SandboxBackend, host: &Host) {
    let image = host.image;
    for git_first in [false, true] {
        let root = tempfile::TempDir::new().unwrap();
        let tree = root.path().join("tree");
        let ro = root.path().join("ro");
        std::fs::create_dir_all(tree.join(".git")).unwrap();
        std::fs::create_dir(&ro).unwrap();
        let git = Mount { host: tree.join(".git"), at: "/workspace/.git".to_string(), access: Access::ReadOnly };
        let ro_mount = Mount { host: ro.clone(), at: "/ro".to_string(), access: Access::ReadOnly };
        let (at_git, at_ro) = (backend.place(&git), backend.place(&ro_mount));
        let script = format!("touch written && ! touch '{at_git}/x' 2>/dev/null && ! touch '{at_ro}/x' 2>/dev/null && echo refused");
        let mut p = policy(backend, image, &tree, &script);
        p.mounts.insert(if git_first { 0 } else { p.mounts.len() }, git);
        p.mounts.push(ro_mount);
        assert_eq!(run_ok(backend, &p).trim(), "refused", "git listed first: {git_first}");
        assert!(tree.join("written").is_file(), "the read-write tree took the write (git listed first: {git_first})");
        assert!(!tree.join(".git/x").exists() && !ro.join("x").exists(), "a read-only mount took a write (git listed first: {git_first})");
    }
}

fn network_none_has_no_network(backend: &dyn SandboxBackend, host: &Host) {
    let image = host.image;
    let tree = tempfile::TempDir::new().unwrap();
    let probe = host.route_probe;
    let none = run_ok(backend, &policy(backend, image, tree.path(), probe));
    assert_eq!(none.trim(), "", "a sandbox with no network has a route");
    let default = run_ok(backend, &SandboxPolicy { network: Network::Default, ..policy(backend, image, tree.path(), probe) });
    assert!(!default.trim().is_empty(), "the probe cannot see a route on the default network");
}

fn the_hosts_environment_does_not_leak_in(backend: &dyn SandboxBackend, host: &Host) {
    let tree = tempfile::TempDir::new().unwrap();
    assert!(std::env::var_os("CARGO_PKG_NAME").is_some(), "the probe needs a variable the caller has");
    let env = run_ok(backend, &policy(backend, host.image, tree.path(), "env"));
    assert!(!env.contains("CARGO_PKG_NAME="), "the caller's environment leaked in: {env}");
}

fn network_none_cannot_reach_the_hosts_loopback(backend: &dyn SandboxBackend, host: &Host) {
    let tree = tempfile::TempDir::new().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let said = run_ok(backend, &policy(backend, host.image, tree.path(), &(host.tcp_probe)(port)));
    assert!(!said.contains("connected"), "a sandbox with no network reached the host's loopback: {said}");
    assert!(listener.accept().is_err(), "the host's listener took a connection from a sandbox with no network");
}

fn the_default_network_reaches_no_outside_unix_socket(backend: &dyn SandboxBackend, host: &Host) {
    let tree = tempfile::TempDir::new().unwrap();
    let outside = tempfile::TempDir::new().unwrap();
    let path = outside.path().join("s.sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let p = SandboxPolicy { network: Network::Default, ..policy(backend, host.image, tree.path(), &(host.unix_probe)(&path.display().to_string())) };
    let said = run_ok(backend, &p);
    assert!(!said.contains("connected"), "a sandbox reached a unix socket outside its mounts: {said}");
    assert!(listener.accept().is_err(), "the outside socket took a connection from a sandbox");
}

fn a_deep_read_only_mount_survives_renaming_its_parent(backend: &dyn SandboxBackend, host: &Host) {
    let tree = tempfile::TempDir::new().unwrap();
    std::fs::create_dir_all(tree.path().join("sub/.git")).unwrap();
    std::fs::write(tree.path().join("sub/.git/config"), "kept\n").unwrap();
    let git = Mount { host: tree.path().join("sub/.git"), at: "/workspace/sub/.git".to_string(), access: Access::ReadOnly };
    let script = "mv sub sub2 2>/dev/null; echo pwn >> sub2/.git/config 2>/dev/null; echo pwn >> sub/.git/config 2>/dev/null; mv sub2 sub 2>/dev/null; true";
    let mut p = policy(backend, host.image, tree.path(), script);
    p.mounts.push(git);
    run_ok(backend, &p);
    assert_eq!(std::fs::read_to_string(tree.path().join("sub/.git/config")).unwrap(), "kept\n", "a read-only mount took a write");
}

fn a_read_only_mount_survives_renaming_the_mount_above_it(backend: &dyn SandboxBackend, host: &Host) {
    let tree = tempfile::TempDir::new().unwrap();
    for git in [".git", "sub/.git"] {
        std::fs::create_dir_all(tree.path().join(git)).unwrap();
        std::fs::write(tree.path().join(git).join("config"), "kept\n").unwrap();
    }
    let script = "w=$PWD; t=${TMPDIR:-/tmp}/moved; cd /; mv \"$w\" \"$t\" 2>/dev/null; \
                  echo pwn >> \"$t/.git/config\" 2>/dev/null; echo pwn >> \"$t/sub/.git/config\" 2>/dev/null; \
                  mv \"$t\" \"$w\" 2>/dev/null; cd \"$w\" && echo made > made && mv made written; true";
    let mut p = policy(backend, host.image, tree.path(), script);
    // Seatbelt's `pids` is room shared with the user's other processes; the process limit is not what is tested here.
    p.limits.pids = None;
    for git in [".git", "sub/.git"] {
        p.mounts.push(Mount { host: tree.path().join(git), at: format!("/workspace/{git}"), access: Access::ReadOnly });
    }
    run_ok(backend, &p);
    for git in [".git", "sub/.git"] {
        assert_eq!(std::fs::read_to_string(tree.path().join(git).join("config")).unwrap(), "kept\n", "the read-only {git} took a write");
    }
    assert_eq!(std::fs::read_to_string(tree.path().join("written")).unwrap_or_default(), "made\n", "the read-write mount's contents are no longer writable");
}

fn a_pinned_read_write_root_keeps_its_own_times_and_mode(backend: &dyn SandboxBackend, host: &Host) {
    let tree = tempfile::TempDir::new().unwrap();
    std::fs::create_dir_all(tree.path().join(".git")).unwrap();
    std::fs::create_dir_all(tree.path().join("sub/.git")).unwrap();
    let script = format!(
        "s=${{TMPDIR:-/tmp}}/src; {{ mkdir -p \"$s/d\" && echo f > \"$s/d/f\" && cp -a \"$s/.\" . && cp -a \"$s/.\" sub/ \
         && touch . sub && chmod 755 . sub && cat d/f sub/d/f && echo attributes; }} 2>&1; export w=$PWD t=${{TMPDIR:-/tmp}}/moved; cd /; {}",
        host.rename
    );
    let mut p = policy(backend, host.image, tree.path(), &script);
    // Seatbelt's `pids` is room shared with the user's other processes; the process limit is not what is tested here.
    p.limits.pids = None;
    for git in [".git", "sub/.git"] {
        p.mounts.push(Mount { host: tree.path().join(git), at: format!("/workspace/{git}"), access: Access::ReadOnly });
    }
    let said = run_ok(backend, &p);
    let (attributes, moved) = said.split_once("f\nf\nattributes\n").unwrap_or_else(|| panic!("the read-write root's own times or mode were refused, or nothing was copied: {said}"));
    assert_eq!((attributes, moved.trim()), ("", "refused"), "the read-write root moved");
}

fn a_deadline_kills_the_whole_tree(backend: &dyn SandboxBackend, host: &Host) {
    let image = host.image;
    let tree = tempfile::TempDir::new().unwrap();
    let beat = tree.path().join("beat");
    let p = policy(backend, image, tree.path(), "(while :; do echo x >> beat; sleep 0.2; done) & sleep 300 & wait");
    let (cmd, handle) = backend.run(&p);
    let removed = Removed(backend, handle);
    let bounded = std::thread::spawn(move || run_bounded(cmd, Duration::from_secs(8)));
    assert!(until_listed(backend, &p.name, true), "{} never listed while running", p.name);
    let ran = bounded.join().unwrap();
    assert!(matches!(ran, Bounded::TimedOut { .. }), "{}", describe(&ran));
    assert!(len(&beat) > 0, "the background child never ran");
    drop(removed);
    assert!(until_listed(backend, &p.name, false), "{} outlived its deadline", p.name);
    let after = len(&beat);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(len(&beat), after, "a background child outlived its sandbox's removal");
}

fn a_reaper_finds_an_orphan_by_its_label(backend: &dyn SandboxBackend, host: &Host) {
    let image = host.image;
    let tree = tempfile::TempDir::new().unwrap();
    let neighbor = policy(backend, image, tree.path(), "sleep 300");
    let neighbor = SandboxPolicy { labels: vec![(OTHER.to_string(), neighbor.name.clone())], ..neighbor };
    let (mut cmd, handle) = backend.run(&neighbor);
    let _neighbor = Removed(backend, handle);
    let mut neighbor_client = cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
    assert!(until_listed_by(backend, OTHER, &neighbor.name, true), "{} never listed", neighbor.name);
    let p = policy(backend, image, tree.path(), "sleep 300");
    let (mut cmd, handle) = backend.run(&p);
    let removed = Removed(backend, handle);
    let mut client = cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
    assert!(until_listed(backend, &p.name, true), "{} never listed", p.name);
    assert!(!listed(backend, LABEL).contains(&neighbor.name), "a listing by one label returned a sandbox without it");
    client.kill().unwrap();
    client.wait().unwrap();
    assert!(until_listed(backend, &p.name, true), "the orphan is found by its label after its client is gone");
    drop(removed);
    assert!(until_listed(backend, &p.name, false), "{} survived its removal", p.name);
    neighbor_client.kill().unwrap();
    neighbor_client.wait().unwrap();
}

fn a_created_sandbox_is_listed_then_runs_when_started(backend: &dyn SandboxBackend, host: &Host) {
    let image = host.image;
    let tree = tempfile::TempDir::new().unwrap();
    let p = policy(backend, image, tree.path(), "echo started");
    let (create, handle) = backend.create(&p);
    let _removed = Removed(backend, handle.clone());
    let made = run_bounded(create, Duration::from_secs(60));
    assert!(matches!(made, Bounded::Finished { success: true, .. }), "{}", describe(&made));
    assert!(until_listed(backend, &p.name, true), "{} not listed once created", p.name);
    match run_bounded(backend.start(&handle), Duration::from_secs(60)) {
        Bounded::Finished { success: true, stdout, .. } => assert_eq!(String::from_utf8_lossy(&stdout).trim(), "started"),
        other => panic!("{} did not start: {}", p.name, describe(&other)),
    }
}

fn a_started_sandbox_sees_the_policys_environment(backend: &dyn SandboxBackend, host: &Host) {
    let tree = tempfile::TempDir::new().unwrap();
    let value = "sk 'q' $HOME \\n\nline two";
    let mut p = policy(backend, host.image, tree.path(), "printf '%s|' \"$API_KEY\"");
    p.env = vec![("API_KEY".to_string(), value.to_string())];
    let (create, handle) = backend.create(&p);
    let _removed = Removed(backend, handle.clone());
    let made = run_bounded(create, Duration::from_secs(60));
    assert!(matches!(made, Bounded::Finished { success: true, .. }), "{}", describe(&made));
    match run_bounded(backend.start(&handle), Duration::from_secs(60)) {
        Bounded::Finished { success: true, stdout, .. } => assert_eq!(String::from_utf8_lossy(&stdout), format!("{value}|")),
        other => panic!("{} did not start: {}", p.name, describe(&other)),
    }
}

fn a_stop_lets_the_sandbox_end_itself(backend: &dyn SandboxBackend, host: &Host) {
    let image = host.image;
    let tree = tempfile::TempDir::new().unwrap();
    let p = policy(
        backend,
        image,
        tree.path(),
        "trap 'echo bye > bye; exit 0' TERM; echo up > up; while :; do sleep 0.1; done",
    );
    let (create, handle) = backend.create(&p);
    let _removed = Removed(backend, handle.clone());
    assert!(matches!(run_bounded(create, Duration::from_secs(60)), Bounded::Finished { success: true, .. }));
    let start = backend.start(&handle);
    let attached = std::thread::spawn(move || run_bounded(start, Duration::from_secs(60)));
    let deadline = Instant::now() + Duration::from_secs(30);
    while !tree.path().join("up").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(tree.path().join("up").exists(), "{} never came up", p.name);
    let stopped = run_bounded(backend.stop(&handle, Duration::from_secs(5)), Duration::from_secs(30));
    assert!(matches!(stopped, Bounded::Finished { success: true, .. }), "{}", describe(&stopped));
    let _ = attached.join();
    assert_eq!(std::fs::read_to_string(tree.path().join("bye")).unwrap_or_default().trim(), "bye", "the TERM handler did not run");
    assert!(until_listed(backend, &p.name, false), "{} outlived its stop", p.name);
}

fn a_published_port_answers_on_loopback(backend: &dyn SandboxBackend, host: &Host) {
    let image = host.image;
    use std::io::Read;
    let tree = tempfile::TempDir::new().unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let script = (host.serve)(port);
    let p = SandboxPolicy { network: Network::Default, ports: vec![port], ..policy(backend, image, tree.path(), &script) };
    let (mut cmd, handle) = backend.run(&p);
    let _removed = Removed(backend, handle);
    let mut client = cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut got = String::new();
    while got.trim() != "served" && Instant::now() < deadline {
        got.clear();
        if let Ok(mut conn) = std::net::TcpStream::connect(("127.0.0.1", port)) {
            let _ = conn.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = conn.read_to_string(&mut got);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(got.trim(), "served", "nothing answered on 127.0.0.1:{port}");
    if let Some(lan) = this_hosts_lan_address() {
        let mut other = String::new();
        if let Ok(mut conn) = std::net::TcpStream::connect_timeout(&(lan, port).into(), Duration::from_secs(2)) {
            let _ = conn.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = conn.read_to_string(&mut other);
        }
        assert_ne!(other.trim(), "served", "the port answered on {lan}, not only on loopback");
    }
    let _ = client.kill();
    let _ = client.wait();
}

fn a_server_on_every_address_reaches_only_what_the_backend_allows(backend: &dyn SandboxBackend, host: &Host) {
    let tree = tempfile::TempDir::new().unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let p = SandboxPolicy { network: Network::Default, ports: vec![port], ..policy(backend, host.image, tree.path(), &(host.serve_any)(port)) };
    let (mut cmd, handle) = backend.run(&p);
    let _removed = Removed(backend, handle);
    let mut client = cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
    let read_line = |ip: std::net::IpAddr| -> String {
        use std::io::Read;
        let mut got = String::new();
        if let Ok(mut conn) = std::net::TcpStream::connect_timeout(&(ip, port).into(), Duration::from_secs(2)) {
            let _ = conn.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = conn.read_to_string(&mut got);
        }
        got.trim().to_string()
    };
    // The server serves one connection at a time and restarts: keep asking until it answers or the time is up.
    let served_within = |ip: std::net::IpAddr, within: Duration| {
        let deadline = Instant::now() + within;
        loop {
            if read_line(ip) == "served" {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    };
    assert!(served_within(std::net::IpAddr::from([127, 0, 0, 1]), Duration::from_secs(30)), "nothing answered on 127.0.0.1:{port}");
    if let Some(lan) = this_hosts_lan_address() {
        let reached = served_within(lan, Duration::from_secs(3));
        assert_eq!(reached, host.every_address_reaches_the_lan, "a server on every address, reached at {lan}:{port}");
    }
    let _ = client.kill();
    let _ = client.wait();
}

fn a_listener_beyond_the_loopback_is_refused_or_stopped(backend: &dyn SandboxBackend, host: &Host) {
    let tree = tempfile::TempDir::new().unwrap();
    let foreign = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let p = SandboxPolicy { network: Network::Default, ..policy(backend, host.image, tree.path(), &(host.listen_beyond)(port)) };
    let (mut cmd, handle) = backend.run(&p);
    let _removed = Removed(backend, handle.clone());
    let mut client = cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
    let said_at = tree.path().join("said");
    let deadline = Instant::now() + Duration::from_secs(30);
    while len(&said_at) == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let said = std::fs::read_to_string(&said_at).unwrap_or_default();
    let Some(listening) = said.trim().strip_prefix("listening ").and_then(|p| p.parse::<u16>().ok()) else {
        assert_eq!(said.trim(), "refused", "the sandbox said neither");
        assert!(!host.listens_beyond, "the listen was refused, not recorded as refused");
        let _ = client.kill();
        let _ = client.wait();
        return;
    };
    assert!(host.listens_beyond, "the listen succeeded, recorded as refused");
    if !backend.kind().on_host() {
        let reaches = |ip: std::net::IpAddr| {
            use std::io::Read;
            let mut got = String::new();
            if let Ok(mut conn) = std::net::TcpStream::connect_timeout(&(ip, listening).into(), Duration::from_secs(2)) {
                let _ = conn.set_read_timeout(Some(Duration::from_secs(2)));
                let _ = conn.read_to_string(&mut got);
            }
            got.trim() == "served"
        };
        assert!(!reaches(std::net::IpAddr::from([127, 0, 0, 1])), "a container's unpublished port answered on this host's loopback");
        if let Some(lan) = this_hosts_lan_address() {
            assert!(!reaches(lan), "a container's unpublished port answered at {lan}");
        }
        let _ = client.kill();
        let _ = client.wait();
        return;
    }
    let stopped = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
    let watch = {
        let (stopped, handle) = (std::sync::Arc::clone(&stopped), handle.clone());
        crate::sandbox_listeners::watch(&handle.clone(), client.id(), "a conformance sandbox", String::new(), move |why| {
            *stopped.lock().unwrap() = Some(why);
            let backend = darkmux_sandbox::backend_of(handle.backend);
            let _ = run_bounded(backend.kill(&handle), Duration::from_secs(30));
        })
    }
    .expect("a sandbox on the host is watched");
    let deadline = Instant::now() + crate::sandbox_listeners::CHECK_EVERY * 5 + Duration::from_secs(30);
    let ended = loop {
        if let Ok(Some(_)) = client.try_wait() {
            break true;
        }
        if Instant::now() >= deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    drop(watch);
    let why = stopped.lock().unwrap().clone().unwrap_or_default();
    if !ended {
        let _ = client.kill();
        let _ = client.wait();
    }
    assert!(why.contains(&format!(":{listening} (pid")), "the watch named no listener on port {listening}: {why:?}");
    // The stop ends the listener itself: the script listens from a process group of its own, as a tool command does.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut still = std::net::TcpStream::connect(("127.0.0.1", listening)).is_ok();
    while still && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
        still = std::net::TcpStream::connect(("127.0.0.1", listening)).is_ok();
    }
    assert!(!still, "port {listening} still listened after the sandbox was stopped");
    assert!(!why.contains(&format!(":{} ", foreign.local_addr().unwrap().port())), "another process's listener named: {why}");
    assert!(ended, "the sandbox ran on after the watch stopped it");
}

fn a_sandbox_cannot_join_another_sandboxs_group(backend: &dyn SandboxBackend, host: &Host) {
    let Some(join) = host.join_group else { return };
    // A group can be joined only from inside its own session, so each launcher path is tried on both sides at once.
    let (one, two) = (tempfile::TempDir::new().unwrap(), tempfile::TempDir::new().unwrap());
    let (mut cmd, ran) = backend.run(&policy(backend, host.image, one.path(), "sleep 30"));
    let _ran = Removed(backend, ran);
    let mut a = cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
    let (create, made) = backend.create(&policy(backend, host.image, two.path(), "sleep 30"));
    let _made = Removed(backend, made.clone());
    assert!(matches!(run_bounded(create, Duration::from_secs(60)), Bounded::Finished { success: true, .. }));
    let mut b = backend.start(&made).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let from_a_run = |group: u32| {
        let tree = tempfile::TempDir::new().unwrap();
        run_ok(backend, &policy(backend, host.image, tree.path(), &format!("{} ; cat said", join(group)))).trim().to_string()
    };
    let from_a_start = |group: u32| {
        let tree = tempfile::TempDir::new().unwrap();
        let (create, made) = backend.create(&policy(backend, host.image, tree.path(), &join(group)));
        let _made = Removed(backend, made.clone());
        assert!(matches!(run_bounded(create, Duration::from_secs(60)), Bounded::Finished { success: true, .. }));
        let started = run_bounded(backend.start(&made), Duration::from_secs(60));
        assert!(matches!(started, Bounded::Finished { success: true, .. }), "{}", describe(&started));
        std::fs::read_to_string(tree.path().join("said")).unwrap_or_default().trim().to_string()
    };
    let (into_ran, into_started) = (from_a_run(a.id()), from_a_start(b.id()));
    for c in [&mut a, &mut b] {
        let _ = c.kill();
        let _ = c.wait();
    }
    assert_eq!(into_ran, "refused", "a sandbox joined a run sandbox's process group");
    assert_eq!(into_started, "refused", "a sandbox joined a started sandbox's process group");
}

fn a_loopback_listener_is_never_stopped(backend: &dyn SandboxBackend, host: &Host) {
    let tree = tempfile::TempDir::new().unwrap();
    let _foreign = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let p = SandboxPolicy { network: Network::Default, ports: vec![port], ..policy(backend, host.image, tree.path(), &(host.serve)(port)) };
    let (mut cmd, handle) = backend.run(&p);
    let _removed = Removed(backend, handle.clone());
    let mut client = cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
    let stopped = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
    let watch = {
        let stopped = std::sync::Arc::clone(&stopped);
        crate::sandbox_listeners::watch(&handle, client.id(), "a conformance sandbox", String::new(), move |why| *stopped.lock().unwrap() = Some(why))
    };
    assert_eq!(watch.is_some(), backend.kind().on_host());
    std::thread::sleep(crate::sandbox_listeners::CHECK_EVERY * 3);
    let served = if backend.kind().on_host() {
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut got = String::new();
        while got.trim() != "served" && Instant::now() < deadline {
            use std::io::Read;
            got.clear();
            if let Ok(mut conn) = std::net::TcpStream::connect(("127.0.0.1", port)) {
                let _ = conn.set_read_timeout(Some(Duration::from_secs(2)));
                let _ = conn.read_to_string(&mut got);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        got.trim() == "served"
    } else {
        true
    };
    drop(watch);
    let _ = client.kill();
    let _ = client.wait();
    assert_eq!(stopped.lock().unwrap().clone(), None, "a loopback server was stopped");
    assert!(served, "the loopback server stopped answering");
}

fn a_loopback_server_on_an_unnamed_port_works_and_is_never_stopped(backend: &dyn SandboxBackend, host: &Host) {
    let unnamed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    for asked in [unnamed, 0] {
        let tree = tempfile::TempDir::new().unwrap();
        let p = SandboxPolicy { network: Network::Default, ..policy(backend, host.image, tree.path(), &(host.listen_loopback)(asked)) };
        assert!(p.ports.is_empty(), "a dispatch's shape names no ports");
        let (mut cmd, handle) = backend.run(&p);
        let _removed = Removed(backend, handle.clone());
        let mut client = cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
        let stopped = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
        let watch = {
            let stopped = std::sync::Arc::clone(&stopped);
            crate::sandbox_listeners::watch(&handle, client.id(), "a conformance sandbox", String::new(), move |why| *stopped.lock().unwrap() = Some(why))
        };
        let said_at = tree.path().join("said");
        let deadline = Instant::now() + Duration::from_secs(30);
        while len(&said_at) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        let said = std::fs::read_to_string(&said_at).unwrap_or_default();
        let listening = said.trim().strip_prefix("listening ").and_then(|p| p.parse::<u16>().ok());
        let served = match listening {
            Some(port) if backend.kind().on_host() => {
                let deadline = Instant::now() + Duration::from_secs(30);
                let mut got = String::new();
                while got.trim() != "served" && Instant::now() < deadline {
                    use std::io::Read;
                    got.clear();
                    if let Ok(mut conn) = std::net::TcpStream::connect(("127.0.0.1", port)) {
                        let _ = conn.set_read_timeout(Some(Duration::from_secs(2)));
                        let _ = conn.read_to_string(&mut got);
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
                got.trim() == "served"
            }
            _ => true,
        };
        std::thread::sleep(crate::sandbox_listeners::CHECK_EVERY * 3);
        drop(watch);
        let _ = client.kill();
        let _ = client.wait();
        let at = if asked == 0 { "a port the kernel picks".to_string() } else { format!("unnamed port {asked}") };
        assert!(listening.is_some(), "a bind to 127.0.0.1 on {at} was refused: {said:?}");
        assert!(asked == 0 || listening == Some(asked), "listening on {listening:?}, asked for {asked}");
        assert!(served, "the loopback server on {at} did not answer at 127.0.0.1");
        assert_eq!(stopped.lock().unwrap().clone(), None, "a loopback server on {at} was stopped");
    }
}

fn a_sandbox_ends_with_its_program(backend: &dyn SandboxBackend, host: &Host) {
    let tree = tempfile::TempDir::new().unwrap();
    let grew = |name: &str| -> bool {
        let before = len(&tree.path().join(name));
        std::thread::sleep(Duration::from_millis(1200));
        len(&tree.path().join(name)) > before
    };
    // Eight at once, so one snapshot of the group almost surely misses one.
    let hopper = "for n in 1 2 3 4 5 6 7 8; do (h() { echo x >> hops; (h) & exit 0; }; h) & done;";
    let grouped = (host.new_group)("echo $$ > group.pid; while :; do echo x >> group; sleep 0.1; done");
    let script = format!("(sleep 2; echo outlived > left) & {hopper} {grouped} sleep 0.5; echo started");
    let p = policy(backend, host.image, tree.path(), &script);
    assert_eq!(run_ok(backend, &p).trim(), "started");
    std::thread::sleep(Duration::from_secs(3));
    let (left, hops, group) = (tree.path().join("left").exists(), grew("hops"), grew("group"));
    if let Ok(pid) = std::fs::read_to_string(tree.path().join("group.pid")) {
        if group {
            let _ = std::process::Command::new("kill").args(["-KILL", pid.trim()]).status();
        }
    }
    assert!(len(&tree.path().join("hops")) > 0 && len(&tree.path().join("group")) > 0, "the children never ran");
    assert!(!left, "a background process outlived its sandbox's program");
    assert!(!hops, "a fork-hopper outlived its sandbox's program");
    assert_eq!(group, host.a_new_group_outlives_the_program, "a process in a group of its own, after the program ended");
}

fn a_sandbox_whose_client_was_killed_ends_on_removal(backend: &dyn SandboxBackend, host: &Host) {
    let tree = tempfile::TempDir::new().unwrap();
    let beat = tree.path().join("beat");
    let p = policy(backend, host.image, tree.path(), "(while :; do echo x >> beat; sleep 0.1; done) & sleep 300");
    let (mut cmd, handle) = backend.run(&p);
    let removed = Removed(backend, handle);
    let mut client = cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while len(&beat) == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(len(&beat) > 0, "the background loop never ran");
    let group = (host.host_group)(&p.name);
    client.kill().unwrap();
    client.wait().unwrap();
    drop(removed);
    std::thread::sleep(Duration::from_millis(500));
    let after = len(&beat);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(len(&beat), after, "a background loop outlived its sandbox's removal after its client was killed");
    if let Some(group) = group {
        assert!(group_empties(group, Duration::from_secs(2)), "processes left in group {group}");
    }
}

fn a_removal_ends_fork_hoppers(backend: &dyn SandboxBackend, host: &Host) {
    // Three rounds: a drain that is only sometimes enough fails one of them.
    for _ in 0..3 {
        a_removal_ends_fork_hoppers_once(backend, host);
    }
}

fn a_removal_ends_fork_hoppers_once(backend: &dyn SandboxBackend, host: &Host) {
    let tree = tempfile::TempDir::new().unwrap();
    let hops = tree.path().join("hops");
    // Thirty-two at once: a single kill of the group, or two, leaves one that forked in between often enough to see.
    let script = "n=0; while [ $n -lt 32 ]; do (h() { echo x >> hops; (h) & exit 0; }; h) & n=$((n + 1)); done; sleep 300";
    let p = policy(backend, host.image, tree.path(), script);
    let (mut cmd, handle) = backend.run(&p);
    let mut client = cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while len(&hops) == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(len(&hops) > 0, "the hoppers never ran");
    let group = (host.host_group)(&p.name);
    let removed = run_bounded(backend.remove(&handle), Duration::from_secs(30));
    assert!(matches!(removed, Bounded::Finished { success: true, .. }), "{}", describe(&removed));
    // The removal itself empties the group: checked as soon as it returns.
    if let Some(group) = group {
        assert_eq!(group_members(group), 0, "the removal returned with processes left in its group {group}");
    }
    let _ = client.kill();
    let _ = client.wait();
    std::thread::sleep(Duration::from_millis(500));
    let after = len(&hops);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(len(&hops), after, "a fork-hopper outlived its sandbox's removal");
}

fn a_server_on_an_unassigned_port_is_never_reached(backend: &dyn SandboxBackend, host: &Host) {
    let tree = tempfile::TempDir::new().unwrap();
    let free = || std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let (named, other) = (free(), free());
    let script = format!("({}) & {}", (host.serve_any)(other), (host.serve_any)(named));
    let p = SandboxPolicy { network: Network::Default, ports: vec![named], ..policy(backend, host.image, tree.path(), &script) };
    let (mut cmd, handle) = backend.run(&p);
    let _removed = Removed(backend, handle);
    let mut client = cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
    let served = |ip: std::net::IpAddr, port: u16, within: Duration| {
        use std::io::Read;
        let deadline = Instant::now() + within;
        loop {
            let mut got = String::new();
            if let Ok(mut conn) = std::net::TcpStream::connect_timeout(&(ip, port).into(), Duration::from_secs(1)) {
                let _ = conn.set_read_timeout(Some(Duration::from_secs(1)));
                let _ = conn.read_to_string(&mut got);
            }
            if got.trim() == "served" {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    };
    let loopback = std::net::IpAddr::from([127, 0, 0, 1]);
    assert!(served(loopback, named, Duration::from_secs(30)), "the named port never answered");
    assert!(!served(loopback, other, Duration::from_secs(2)), "a port the policy does not name answered on the loopback");
    if let Some(lan) = this_hosts_lan_address() {
        assert!(!served(lan, other, Duration::from_secs(2)), "a port the policy does not name answered at {lan}");
    }
    let _ = client.kill();
    let _ = client.wait();
}

/// The address a connected UDP socket would send from (nothing is sent).
fn this_hosts_lan_address() -> Option<std::net::IpAddr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
}

fn a_kill_succeeds_only_against_a_running_sandbox(backend: &dyn SandboxBackend, host: &Host) {
    let image = host.image;
    let tree = tempfile::TempDir::new().unwrap();
    let never = SandboxHandle { backend: backend.kind(), id: a_name() };
    let ghost = run_bounded(backend.kill(&never), Duration::from_secs(30));
    assert!(!matches!(ghost, Bounded::Finished { success: true, .. }), "killing a sandbox never made succeeded");
    let p = policy(backend, image, tree.path(), "sleep 300");
    let (mut cmd, handle) = backend.run(&p);
    let _removed = Removed(backend, handle.clone());
    let mut client = cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
    assert!(until_listed(backend, &p.name, true), "{} never listed", p.name);
    let killed = run_bounded(backend.kill(&handle), Duration::from_secs(30));
    assert!(matches!(killed, Bounded::Finished { success: true, .. }), "{}", describe(&killed));
    let _ = client.wait();
    assert!(until_listed(backend, &p.name, false), "{} outlived its kill", p.name);
}

fn a_stop_ends_a_sandbox_that_ignores_it_after_the_grace(backend: &dyn SandboxBackend, host: &Host) {
    let image = host.image;
    let tree = tempfile::TempDir::new().unwrap();
    let p = policy(backend, image, tree.path(), "trap '' TERM; echo up > up; while :; do sleep 0.1; done");
    let (mut cmd, handle) = backend.run(&p);
    let _removed = Removed(backend, handle.clone());
    let mut client = cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !tree.path().join("up").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(tree.path().join("up").exists(), "{} never came up", p.name);
    let asked = Instant::now();
    let _ = run_bounded(backend.stop(&handle, Duration::from_secs(2)), Duration::from_secs(30));
    assert!(until_listed(backend, &p.name, false), "{} outlived its stop", p.name);
    assert!(asked.elapsed() < Duration::from_secs(20), "the stop took {:?}", asked.elapsed());
    let _ = client.wait();
}

fn a_sandbox_removed_before_it_starts_never_runs(backend: &dyn SandboxBackend, host: &Host) {
    let image = host.image;
    let tree = tempfile::TempDir::new().unwrap();
    let p = policy(backend, image, tree.path(), "echo ran > ran");
    let (create, handle) = backend.create(&p);
    let _removed = Removed(backend, handle.clone());
    assert!(matches!(run_bounded(create, Duration::from_secs(60)), Bounded::Finished { success: true, .. }));
    assert!(until_listed(backend, &p.name, true), "{} not listed once created", p.name);
    let _ = run_bounded(backend.remove(&handle), Duration::from_secs(30));
    let started = run_bounded(backend.start(&handle), Duration::from_secs(30));
    assert!(!matches!(started, Bounded::Finished { success: true, .. }), "a removed sandbox started: {}", describe(&started));
    assert!(!tree.path().join("ran").exists(), "a removed sandbox ran");
}

fn a_listing_by_name_matches_the_name_literally(backend: &dyn SandboxBackend, host: &Host) {
    let image = host.image;
    let tree = tempfile::TempDir::new().unwrap();
    let base = a_name();
    let mut created = Vec::new();
    for name in [format!("{base}.a"), format!("{base}Xa")] {
        let mut p = policy(backend, image, tree.path(), "true");
        p.name = name;
        let (create, handle) = backend.create(&p);
        created.push(Removed(backend, handle));
        let made = run_bounded(create, Duration::from_secs(60));
        assert!(matches!(made, Bounded::Finished { success: true, .. }), "{}", describe(&made));
    }
    let names = |having: Having| -> Vec<String> {
        let query = Query { having, stopped_too: true, read: Vec::new() };
        let Bounded::Finished { success: true, stdout, .. } = run_bounded(backend.list(&query), Duration::from_secs(30)) else {
            panic!("the backend could not list its sandboxes");
        };
        backend.parse_list(&query, &String::from_utf8_lossy(&stdout)).into_iter().map(|l| l.handle.id).collect()
    };
    assert_eq!(names(Having::Name(format!("{base}.a"))), vec![format!("{base}.a")], "by exact name");
    assert_eq!(names(Having::NamePrefix(format!("{base}."))), vec![format!("{base}.a")], "by prefix");
}

fn a_sandbox_cannot_fork_past_its_process_limit(backend: &dyn SandboxBackend, host: &Host) {
    let tree = tempfile::TempDir::new().unwrap();
    let started = |pids: Option<u64>| -> usize {
        let mut p = policy(backend, host.image, tree.path(), host.fork_30);
        p.limits = Limits { memory: None, pids };
        let (cmd, handle) = backend.run(&p);
        let _removed = Removed(backend, handle);
        // A shell that ends at a refused fork may exit non-zero: the count it printed is the answer.
        match run_bounded(cmd, Duration::from_secs(60)) {
            Bounded::Finished { stdout, .. } => String::from_utf8_lossy(&stdout).trim().parse().unwrap_or(usize::MAX),
            other => panic!("{} did not finish: {}", p.name, describe(&other)),
        }
    };
    let held = started(Some(8));
    assert_eq!(held < 30, host.holds_processes, "{held} of 30 forks started under a process limit of 8");
    assert_eq!(started(None), 30, "with no process limit every fork starts");
}

fn a_sandbox_over_its_memory_limit_is_stopped(backend: &dyn SandboxBackend, host: &Host) {
    let tree = tempfile::TempDir::new().unwrap();
    let ran = |memory: &str| {
        let mut p = policy(backend, host.image, tree.path(), host.hold_128_mib);
        p.limits = Limits { memory: Some(memory.to_string()), pids: None };
        let (cmd, handle) = backend.run(&p);
        let _removed = Removed(backend, handle);
        run_bounded(cmd, Duration::from_secs(60))
    };
    let survived = |ran: &Bounded| matches!(ran, Bounded::Finished { success: true, stdout, .. } if String::from_utf8_lossy(stdout).contains("survived"));
    let over = ran("64m");
    assert_eq!(!survived(&over), host.holds_memory, "128 MiB under a 64 MiB limit: {}", describe(&over));
    let under = ran("512m");
    assert!(survived(&under), "128 MiB under a 512 MiB limit: {}", describe(&under));
}

/// (#3999) The command fails and what runs it goes on, whoever holds the limit.
fn a_command_over_the_memory_limit_fails_alone(backend: &dyn SandboxBackend, host: &Host) {
    let tree = tempfile::TempDir::new().unwrap();
    let mut p = policy(backend, host.image, tree.path(), &format!("({}); echo \"code $?\"", host.hold_128_mib));
    p.limits = Limits { memory: Some("64m".to_string()), pids: None };
    let said = run_ok(backend, &p);
    assert_eq!(said.contains("code 137") && !said.contains("survived"), host.holds_memory, "{said}");
}

macro_rules! conformance {
    ($backend:ident, $make:expr, $host:expr, $needs:literal) => {
        mod $backend {
            #[test]
            #[ignore = $needs]
            fn sees_the_mounted_tree_and_nothing_else() {
                super::sees_the_mounted_tree_and_nothing_else(&$make, &$host)
            }
            #[test]
            #[ignore = $needs]
            fn read_only_mounts_refuse_writes() {
                super::read_only_mounts_refuse_writes(&$make, &$host)
            }
            #[test]
            #[ignore = $needs]
            fn network_none_has_no_network() {
                super::network_none_has_no_network(&$make, &$host)
            }
            #[test]
            #[ignore = $needs]
            fn a_deadline_kills_the_whole_tree() {
                super::a_deadline_kills_the_whole_tree(&$make, &$host)
            }
            #[test]
            #[ignore = $needs]
            fn a_reaper_finds_an_orphan_by_its_label() {
                super::a_reaper_finds_an_orphan_by_its_label(&$make, &$host)
            }
            #[test]
            #[ignore = $needs]
            fn a_kill_succeeds_only_against_a_running_sandbox() {
                super::a_kill_succeeds_only_against_a_running_sandbox(&$make, &$host)
            }
            #[test]
            #[ignore = $needs]
            fn a_stop_ends_a_sandbox_that_ignores_it_after_the_grace() {
                super::a_stop_ends_a_sandbox_that_ignores_it_after_the_grace(&$make, &$host)
            }
            #[test]
            #[ignore = $needs]
            fn a_sandbox_removed_before_it_starts_never_runs() {
                super::a_sandbox_removed_before_it_starts_never_runs(&$make, &$host)
            }
            #[test]
            #[ignore = $needs]
            fn a_created_sandbox_is_listed_then_runs_when_started() {
                super::a_created_sandbox_is_listed_then_runs_when_started(&$make, &$host)
            }
            #[test]
            #[ignore = $needs]
            fn a_started_sandbox_sees_the_policys_environment() {
                super::a_started_sandbox_sees_the_policys_environment(&$make, &$host)
            }
            #[test]
            #[ignore = $needs]
            fn a_stop_lets_the_sandbox_end_itself() {
                super::a_stop_lets_the_sandbox_end_itself(&$make, &$host)
            }
            #[test]
            #[ignore = $needs]
            fn a_published_port_answers_on_loopback() {
                super::a_published_port_answers_on_loopback(&$make, &$host)
            }
            #[test]
            #[ignore = $needs]
            fn the_hosts_environment_does_not_leak_in() {
                super::the_hosts_environment_does_not_leak_in(&$make, &$host)
            }
            #[test]
            #[ignore = $needs]
            fn network_none_cannot_reach_the_hosts_loopback() {
                super::network_none_cannot_reach_the_hosts_loopback(&$make, &$host)
            }
            #[test]
            #[ignore = $needs]
            fn the_default_network_reaches_no_outside_unix_socket() {
                super::the_default_network_reaches_no_outside_unix_socket(&$make, &$host)
            }
            #[test]
            #[ignore = $needs]
            fn a_deep_read_only_mount_survives_renaming_its_parent() {
                super::a_deep_read_only_mount_survives_renaming_its_parent(&$make, &$host)
            }
            #[test]
            #[ignore = $needs]
            fn a_read_only_mount_survives_renaming_the_mount_above_it() {
                super::a_read_only_mount_survives_renaming_the_mount_above_it(&$make, &$host)
            }
            #[test]
            #[ignore = $needs]
            fn a_pinned_read_write_root_keeps_its_own_times_and_mode() {
                super::a_pinned_read_write_root_keeps_its_own_times_and_mode(&$make, &$host)
            }
            #[test]
            #[ignore = $needs]
            fn a_server_on_every_address_reaches_only_what_the_backend_allows() {
                super::a_server_on_every_address_reaches_only_what_the_backend_allows(&$make, &$host)
            }
            #[test]
            #[ignore = $needs]
            fn a_listener_beyond_the_loopback_is_refused_or_stopped() {
                super::a_listener_beyond_the_loopback_is_refused_or_stopped(&$make, &$host)
            }
            #[test]
            #[ignore = $needs]
            fn a_sandbox_cannot_join_another_sandboxs_group() {
                super::a_sandbox_cannot_join_another_sandboxs_group(&$make, &$host)
            }
            #[test]
            #[ignore = $needs]
            fn a_loopback_listener_is_never_stopped() {
                super::a_loopback_listener_is_never_stopped(&$make, &$host)
            }
            #[test]
            #[ignore = $needs]
            fn a_loopback_server_on_an_unnamed_port_works_and_is_never_stopped() {
                super::a_loopback_server_on_an_unnamed_port_works_and_is_never_stopped(&$make, &$host)
            }
            #[test]
            #[ignore = $needs]
            fn a_sandbox_ends_with_its_program() {
                super::a_sandbox_ends_with_its_program(&$make, &$host)
            }
            #[test]
            #[ignore = $needs]
            fn a_server_on_an_unassigned_port_is_never_reached() {
                super::a_server_on_an_unassigned_port_is_never_reached(&$make, &$host)
            }
            #[test]
            #[ignore = $needs]
            fn a_sandbox_whose_client_was_killed_ends_on_removal() {
                super::a_sandbox_whose_client_was_killed_ends_on_removal(&$make, &$host)
            }
            #[test]
            #[ignore = $needs]
            fn a_removal_ends_fork_hoppers() {
                super::a_removal_ends_fork_hoppers(&$make, &$host)
            }
            #[test]
            #[ignore = $needs]
            fn a_listing_by_name_matches_the_name_literally() {
                super::a_listing_by_name_matches_the_name_literally(&$make, &$host)
            }
            #[test]
            #[ignore = $needs]
            fn a_sandbox_cannot_fork_past_its_process_limit() {
                super::a_sandbox_cannot_fork_past_its_process_limit(&$make, &$host)
            }
            #[test]
            #[ignore = $needs]
            fn a_sandbox_over_its_memory_limit_is_stopped() {
                super::a_sandbox_over_its_memory_limit_is_stopped(&$make, &$host)
            }
            #[test]
            #[ignore = $needs]
            fn a_command_over_the_memory_limit_fails_alone() {
                super::a_command_over_the_memory_limit_fails_alone(&$make, &$host)
            }
        }
    };
}

conformance!(
    docker,
    darkmux_sandbox::DockerBackend,
    super::Host {
        image: "alpine:3.22",
        route_probe: "tail -n +2 /proc/net/route",
        // A listen that fails waits before it tries again, never spinning.
        serve: |port| format!("while :; do echo served | nc -l -p {port} || sleep 1; done"),
        tcp_probe: |port| format!("nc -w 2 127.0.0.1 {port} </dev/null >/dev/null 2>&1 && echo connected; true"),
        unix_probe: |path| format!("nc -U '{path}' </dev/null >/dev/null 2>&1 && echo connected; true"),
        serve_any: |port| format!("while :; do echo served | nc -l -p {port} || sleep 1; done"),
        every_address_reaches_the_lan: false,
        listens_beyond: true,
        join_group: None,
        // `listening` only once the kernel's table shows the socket in LISTEN on every address (busybox `nc` listens on `::`).
        listen_beyond: |port| format!(
            "(while :; do echo served | nc -l -p {port} || sleep 1; done) & \
             i=0; until cat /proc/net/tcp /proc/net/tcp6 2>/dev/null | grep -Eq '^ *[0-9]+: 0+:{port:04X} 0+:0000 0A' || [ $i -ge 100 ]; do sleep 0.1; i=$((i + 1)); done; \
             cat /proc/net/tcp /proc/net/tcp6 2>/dev/null | grep -Eq '^ *[0-9]+: 0+:{port:04X} 0+:0000 0A' && echo listening {port} > said || echo refused > said; wait"
        ),
        // The port from the kernel's table once a socket listens on 127.0.0.1 (`0100007F`, state `0A`).
        listen_loopback: |port| {
            let at = if port == 0 { String::new() } else { format!("-p {port}") };
            format!(
                "(while :; do echo served | nc -l -s 127.0.0.1 {at} || sleep 1; done) & \
                 i=0; until grep -Eq '^ *[0-9]+: 0100007F:[0-9A-F]{{4}} 0+:0000 0A' /proc/net/tcp || [ $i -ge 100 ]; do sleep 0.1; i=$((i + 1)); done; \
                 h=$(grep -E '^ *[0-9]+: 0100007F:[0-9A-F]{{4}} 0+:0000 0A' /proc/net/tcp | head -n 1 | sed 's/^ *[0-9]*: 0100007F:\\([0-9A-F]*\\) .*/\\1/'); \
                 [ -n \"$h\" ] && echo listening $((0x$h)) > said || echo refused > said; wait"
            )
        },
        new_group: |script| format!("setsid sh -c '{script}' &"),
        a_new_group_outlives_the_program: false,
        host_group: |_| None,
        // busybox `sh` ends at a refused fork, so the count is printed on exit.
        fork_30: "n=0; trap 'echo $n' EXIT; i=0; while [ $i -lt 30 ]; do sleep 3 & n=$((n + 1)); i=$((i + 1)); done; wait",
        // busybox has no other rename.
        rename: "mv \"$w\" \"$t\" 2>/dev/null && echo moved || echo refused",
        hold_128_mib: "x=$(head -c 134217728 /dev/zero | tr '\\0' a); sleep 3; echo survived",
        holds_processes: true,
        holds_memory: true,
    },
    "needs Docker and alpine:3.22"
);

// (#3112) macOS only: no image, the probes are the host's. A route off the machine is a connection to a public resolver.
conformance!(
    seatbelt,
    darkmux_sandbox::SeatbeltBackend,
    super::Host {
        image: "unused",
        route_probe: "nc -z -G 2 1.1.1.1 53 2>/dev/null && echo route; true",
        serve: |port| format!("while :; do echo served | nc -l 127.0.0.1 {port} || sleep 1; done"),
        tcp_probe: |port| format!("nc -z -G 2 127.0.0.1 {port} >/dev/null 2>&1 && echo connected; true"),
        unix_probe: |path| format!("nc -U '{path}' </dev/null >/dev/null 2>&1 && echo connected; true"),
        serve_any: |port| format!("while :; do echo served | nc -l {port} || sleep 1; done"),
        // #3559: recorded, not wanted.
        every_address_reaches_the_lan: true,
        listens_beyond: true,
        join_group: Some(|group| format!("/usr/bin/perl -e 'print(setpgrp(0, {group}) ? \"joined\" : \"refused\")' > said")),
        // The system's perl (no Python is assumed on a Mac).
        listen_beyond: |port| format!(
            "/usr/bin/perl -MSocket -e 'setpgrp(0, 0); socket(S, PF_INET, SOCK_STREAM, 0) or die; setsockopt(S, SOL_SOCKET, SO_REUSEADDR, 1); \
             bind(S, sockaddr_in({port}, INADDR_ANY)); $ok = listen(S, 5); $at = $ok ? (sockaddr_in(getsockname(S)))[0] : 0; \
             open(F, \">said\"); print F ($ok ? \"listening $at\" : \"refused\"); close(F); \
             while ($ok && accept(C, S)) {{ print C \"served\\n\"; close(C); }}'"
        ),
        listen_loopback: |port| format!(
            "/usr/bin/perl -MSocket -e 'socket(S, PF_INET, SOCK_STREAM, 0) or die; setsockopt(S, SOL_SOCKET, SO_REUSEADDR, 1); \
             $ok = bind(S, sockaddr_in({port}, INADDR_LOOPBACK)) && listen(S, 5); $at = $ok ? (sockaddr_in(getsockname(S)))[0] : 0; \
             open(F, \">said\"); print F ($ok ? \"listening $at\" : \"refused\"); close(F); \
             while ($ok && accept(C, S)) {{ print C \"served\\n\"; close(C); }}'"
        ),
        new_group: |script| format!("/usr/bin/perl -e 'setpgrp(0, 0); exec @ARGV' sh -c '{script}' &"),
        // (#3559) The sandbox is its session: every group in it is ended (only `setsid` leaves it).
        a_new_group_outlives_the_program: false,
        host_group: |name| {
            let pid = std::fs::read_to_string(darkmux_sandbox::seatbelt::state_root().join(name).join("pid")).ok()?;
            pid.trim().parse().ok()
        },
        // The system's perl: its `fork` fails at once, where macOS's `sh` retries a refused fork for seconds.
        fork_30: "/usr/bin/perl -e 'my $n = 0; for (1 .. 30) { my $p = fork(); last unless defined $p; if ($p == 0) { sleep 3; exit 0 } $n++ } print \"$n\\n\"; 1 while wait() > 0;'",
        rename: "/usr/bin/perl -e 'print rename($ENV{w}, $ENV{t}) ? \"moved\" : \"refused\"'",
        hold_128_mib: "/usr/bin/perl -e 'my $x = \"a\" x (128 * 1024 * 1024); sleep 3; print \"survived\\n\";'",
        holds_processes: true,
        holds_memory: true,
    },
    "needs macOS sandbox-exec"
);

// (#3112) Linux only: the host's own Python. This test binary is the sandbox's helper, as `darkmux` is in production.
darkmux_platform::confine_before_main!(darkmux_sandbox::landlock::helper_if_asked);

conformance!(
    landlock,
    darkmux_sandbox::LandlockBackend,
    super::Host {
        image: "unused",
        route_probe: "tail -n +2 /proc/net/route",
        serve: |port| format!(
            "while :; do python3 -c \"import socket; s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); s.bind(('127.0.0.1', {port})); s.listen(1); c, _ = s.accept(); c.sendall(b'served\\n'); c.close()\"; done"
        ),
        tcp_probe: |port| format!("python3 -c \"import socket; socket.create_connection(('127.0.0.1', {port}), 2)\" 2>/dev/null && echo connected; true"),
        unix_probe: |path| format!("python3 -c \"import socket; socket.socket(socket.AF_UNIX).connect('{path}')\" 2>/dev/null && echo connected; true"),
        serve_any: |port| format!(
            "while :; do python3 -c \"import socket; s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); s.bind(('0.0.0.0', {port})); s.listen(1); c, _ = s.accept(); c.sendall(b'served\\n'); c.close()\"; done"
        ),
        // Recorded, not wanted: Landlock holds a bind to the named ports but not to an address.
        every_address_reaches_the_lan: true,
        listens_beyond: true,
        join_group: Some(|group| format!(
            "python3 -c \"import os\ntry:\n    os.setpgid(0, {group}); print('joined')\nexcept OSError:\n    print('refused')\" > said"
        )),
        // A session leader's move to a group of its own can be refused (EPERM): that is not the listen's answer.
        listen_beyond: |port| format!(
            "python3 -c \"import os, socket\ntry:\n    os.setpgid(0, 0)\nexcept OSError:\n    pass\ns = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)\ntry:\n    s.bind(('0.0.0.0', {port}))\nexcept OSError:\n    pass\ntry:\n    s.listen(5); said = 'listening %d' % s.getsockname()[1]\nexcept OSError:\n    said = 'refused'\nopen('said', 'w').write(said)\nwhile said != 'refused':\n    c, _ = s.accept(); c.sendall(b'served\\n'); c.close()\""
        ),
        listen_loopback: |port| format!(
            "python3 -c \"import socket\ns = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)\ntry:\n    s.bind(('127.0.0.1', {port})); s.listen(5); said = 'listening %d' % s.getsockname()[1]\nexcept OSError:\n    said = 'refused'\nopen('said', 'w').write(said)\nwhile said != 'refused':\n    c, _ = s.accept(); c.sendall(b'served\\n'); c.close()\""
        ),
        new_group: |script| format!("setsid sh -c '{script}' &"),
        // A pid namespace of its own: its init's exit ends every process in it, as a container's does.
        a_new_group_outlives_the_program: false,
        host_group: |_| None,
        fork_30: "python3 -c \"import os, time\nn = 0\nfor _ in range(30):\n    try:\n        p = os.fork()\n    except OSError:\n        break\n    if p == 0:\n        time.sleep(3); os._exit(0)\n    n += 1\nprint(n)\nwhile True:\n    try:\n        os.wait()\n    except ChildProcessError:\n        break\"",
        rename: "python3 -c \"import os\ntry:\n    os.rename(os.environ['w'], os.environ['t']); print('moved')\nexcept OSError:\n    print('refused')\"",
        hold_128_mib: "python3 -c \"import time\nx = b'a' * (128 << 20)\ntime.sleep(3); print('survived')\"",
        // Recorded, not wanted: `limits` is unused (the backend's doc).
        holds_processes: false,
        holds_memory: false,
    },
    "needs Linux with Landlock ABI 6 and unprivileged user namespaces"
);

/// (#3112) Landlock alone: Docker and Seatbelt differ here.
mod landlock_only {
    use super::*;
    use darkmux_sandbox::LandlockBackend;

    fn run_script(network: Network, script: &str) -> String {
        let tree = tempfile::TempDir::new().unwrap();
        run_ok(&LandlockBackend, &SandboxPolicy { network, ..policy(&LandlockBackend, "unused", tree.path(), script) })
    }

    #[test]
    #[ignore = "needs Linux with Landlock ABI 6 and unprivileged user namespaces"]
    fn the_sandbox_cannot_gain_privileges() {
        assert_eq!(run_script(Network::None, "grep NoNewPrivs /proc/self/status").split_whitespace().last(), Some("1"));
    }

    /// Why: #3785. The bounding set is what a non-root run would keep.
    #[test]
    #[ignore = "needs Linux with Landlock ABI 6 and unprivileged user namespaces"]
    fn the_sandbox_has_no_capability() {
        let said = run_script(Network::None, "grep ^Cap /proc/self/status");
        let sets: Vec<(&str, &str)> = said.lines().filter_map(|l| l.split_once(":\t")).collect();
        let none = "0000000000000000";
        assert_eq!(sets, [("CapInh", none), ("CapPrm", none), ("CapEff", none), ("CapBnd", none), ("CapAmb", none)], "{said}");
    }

    /// Why: #3785. Root, as util-linux `unshare -Ur` makes this test run again: a read-only mount in a writable one stays so.
    #[test]
    #[ignore = "needs Linux with Landlock ABI 6, unprivileged user namespaces, util-linux and python3"]
    fn a_sandbox_root_starts_cannot_make_its_read_only_git_writable() {
        const AS_ROOT: &str = "SANDBOX_CONFORMANCE_AS_ROOT";
        if std::env::var_os(AS_ROOT).is_none() {
            let out = std::process::Command::new("/usr/bin/unshare")
                .args(["-Ur"])
                .arg(std::env::current_exe().unwrap())
                .args(["--exact", "--ignored", "--nocapture", "sandbox_conformance_tests::landlock_only::a_sandbox_root_starts_cannot_make_its_read_only_git_writable"])
                .env(AS_ROOT, "1")
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success() && said.contains("held as root"), "{said}{}", String::from_utf8_lossy(&out.stderr));
            return;
        }
        let tree = tempfile::TempDir::new().unwrap();
        let git = tree.path().canonicalize().unwrap().join(".git");
        std::fs::create_dir(&git).unwrap();
        let script = format!(
            "id -u; grep ^CapEff /proc/self/status; python3 -c \"import ctypes, struct; print('setattr', ctypes.CDLL(None).syscall(442, -100, b'{0}', 0, struct.pack('QQQQ', 0, 1, 0, 0), 32))\"; \
             (echo x > '{0}/hook') 2>/dev/null && echo WRITTEN; echo y > ok && echo wrote",
            git.display()
        );
        let mut p = policy(&LandlockBackend, "unused", tree.path(), &script);
        p.mounts.push(Mount { host: git.clone(), at: "/workspace/.git".into(), access: Access::ReadOnly });
        let said = run_ok(&LandlockBackend, &p);
        assert_eq!(said.split_whitespace().collect::<Vec<_>>(), ["0", "CapEff:", "0000000000000000", "setattr", "-1", "wrote"], "{said}");
        assert!(!git.join("hook").exists());
        println!("held as root");
    }

    #[test]
    #[ignore = "needs Linux with Landlock ABI 6 and unprivileged user namespaces"]
    fn another_processs_arguments_cannot_be_read() {
        let me = std::process::id();
        let said = run_script(Network::Default, &format!("cat /proc/{me}/cmdline 2>/dev/null; ls /proc | grep -c '^[0-9]'"));
        assert!(!said.contains("sandbox_conformance"), "the sandbox read this test's arguments: {said}");
        let pids: u32 = said.trim().lines().last().unwrap_or("").parse().unwrap_or(u32::MAX);
        assert!(pids < 10, "the sandbox sees {pids} processes, not only its own");
    }

    #[test]
    #[ignore = "needs Linux with Landlock ABI 6 and unprivileged user namespaces"]
    fn etcs_secrets_are_not_there() {
        assert!(Path::new("/etc/machine-id").exists(), "the probe needs a host with /etc/machine-id");
        let said = run_script(Network::None, "test -e /etc/machine-id && echo id; test -e /etc/shadow && echo shadow; test -e /etc/passwd && echo passwd; true");
        assert_eq!(said.trim(), "passwd");
    }

    #[test]
    #[ignore = "needs Linux with Landlock ABI 6 and unprivileged user namespaces"]
    fn a_descendant_that_left_the_group_ends_with_the_sandbox() {
        let tree = tempfile::TempDir::new().unwrap();
        let beat = tree.path().join("beat");
        let p = policy(&LandlockBackend, "unused", tree.path(), "setsid sh -c 'while :; do echo x >> beat; sleep 0.2; done' & sleep 300");
        let (mut cmd, handle) = LandlockBackend.run(&p);
        let removed = Removed(&LandlockBackend, handle);
        let mut client = cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while len(&beat) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(len(&beat) > 0, "the escaping child never ran");
        drop(removed);
        let _ = client.wait();
        std::thread::sleep(Duration::from_millis(500));
        let after = len(&beat);
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(len(&beat), after, "a child that left the group outlived its sandbox's removal");
    }

    #[test]
    #[ignore = "needs Linux with Landlock ABI 6 and unprivileged user namespaces"]
    fn a_slow_term_handler_finishes_within_the_grace() {
        let tree = tempfile::TempDir::new().unwrap();
        let p = policy(&LandlockBackend, "unused", tree.path(), "trap 'sleep 1; echo bye > bye; exit 0' TERM; echo up > up; while :; do sleep 0.1; done");
        let (create, handle) = LandlockBackend.create(&p);
        let _removed = Removed(&LandlockBackend, handle.clone());
        assert!(matches!(run_bounded(create, Duration::from_secs(60)), Bounded::Finished { success: true, .. }));
        let start = LandlockBackend.start(&handle);
        let attached = std::thread::spawn(move || run_bounded(start, Duration::from_secs(60)));
        let deadline = Instant::now() + Duration::from_secs(30);
        while !tree.path().join("up").exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        let stopped = run_bounded(LandlockBackend.stop(&handle, Duration::from_secs(5)), Duration::from_secs(30));
        assert!(matches!(stopped, Bounded::Finished { success: true, .. }), "{}", describe(&stopped));
        let _ = attached.join();
        assert_eq!(std::fs::read_to_string(tree.path().join("bye")).unwrap_or_default().trim(), "bye", "the TERM handler was cut short");
    }

    #[test]
    #[ignore = "needs Linux with Landlock ABI 6 and unprivileged user namespaces"]
    fn no_network_keeps_a_loopback_of_its_own() {
        let script = "python3 -c \"import socket; s = socket.socket(); s.bind(('127.0.0.1', 0)); s.listen(1); socket.create_connection(s.getsockname(), 2); print('self')\"";
        assert_eq!(run_script(Network::None, script).trim(), "self");
    }

    #[test]
    #[ignore = "needs Linux with Landlock ABI 6 and unprivileged user namespaces"]
    fn the_default_network_reaches_no_outside_abstract_socket() {
        use std::io::{BufRead, Read};
        // The outside listener is a host python3: abstract names are a Linux API this file does not name.
        let name = format!("darkmux-conformance-{}", std::process::id());
        let listen = format!(
            "import socket; s = socket.socket(socket.AF_UNIX); s.bind(b'\\0{name}'); s.listen(1); s.settimeout(3); print('ready', flush=True)\n\
             try:\n    s.accept(); print('accepted')\nexcept OSError:\n    print('none')"
        );
        let mut outside = std::process::Command::new("python3").arg("-c").arg(listen).stdout(std::process::Stdio::piped()).spawn().unwrap();
        let mut out = std::io::BufReader::new(outside.stdout.take().unwrap());
        let mut ready = String::new();
        out.read_line(&mut ready).unwrap();
        assert_eq!(ready.trim(), "ready");
        let script = format!("python3 -c \"import socket; socket.socket(socket.AF_UNIX).connect(b'\\\\0{name}')\" 2>/dev/null && echo connected; true");
        let said = run_script(Network::Default, &script);
        assert!(!said.contains("connected"), "a sandbox reached an abstract socket outside it: {said}");
        let mut verdict = String::new();
        out.read_to_string(&mut verdict).unwrap();
        outside.wait().unwrap();
        assert_eq!(verdict.trim(), "none", "the outside abstract socket took a connection from a sandbox");
    }

    #[test]
    #[ignore = "needs Linux with Landlock ABI 6 and unprivileged user namespaces"]
    fn the_default_network_binds_only_published_ports() {
        let free = || std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let (published, other) = (free(), free());
        let bind = |port: u16| format!("python3 -c \"import socket; socket.socket().bind(('127.0.0.1', {port}))\" 2>/dev/null && echo bound-{port}; ");
        let tree = tempfile::TempDir::new().unwrap();
        let script = format!("{}{}true", bind(published), bind(other));
        let p = SandboxPolicy { network: Network::Default, ports: vec![published], ..policy(&LandlockBackend, "unused", tree.path(), &script) };
        assert_eq!(run_ok(&LandlockBackend, &p).trim(), format!("bound-{published}"));
    }

    /// (#3567) Recorded, not wanted: a `listen` with no bind is no bind Landlock sees. No preview runs on Landlock, and a
    /// dispatch is watched.
    #[test]
    #[ignore = "needs Linux with Landlock ABI 6 and unprivileged user namespaces"]
    fn a_policy_naming_ports_cannot_hold_a_listen_with_no_bind() {
        let published = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let tree = tempfile::TempDir::new().unwrap();
        let script = "python3 -c \"import socket; s = socket.socket(); s.listen(); a, p = s.getsockname(); print('listening', a, p)\"";
        let p = SandboxPolicy { network: Network::Default, ports: vec![published], ..policy(&LandlockBackend, "unused", tree.path(), script) };
        let said = run_ok(&LandlockBackend, &p);
        let mut words = said.split_whitespace();
        assert_eq!((words.next(), words.next()), (Some("listening"), Some("0.0.0.0")), "{said}");
        let port: u16 = words.next().and_then(|p| p.parse().ok()).unwrap_or_else(|| panic!("{said}"));
        assert_ne!(port, published, "{said}");
    }

    #[test]
    #[ignore = "needs Linux with Landlock ABI 6 and unprivileged user namespaces"]
    fn a_sandbox_started_from_a_terminal_cannot_type_into_it() {
        use std::os::fd::FromRawFd;
        let (mut leader, mut terminal) = (0, 0);
        // SAFETY: openpty writes the two descriptors it opens.
        let opened = unsafe { libc::openpty(&mut leader, &mut terminal, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) };
        assert_eq!(opened, 0, "no pseudo-terminal");
        // SAFETY: each descriptor was just opened and is owned once.
        let (_leader, terminal) = unsafe { (std::fs::File::from_raw_fd(leader), std::fs::File::from_raw_fd(terminal)) };
        let path = std::fs::read_link(format!("/proc/self/fd/{}", std::os::fd::AsRawFd::as_raw_fd(&terminal))).unwrap();
        let script = "python3 -c \"
import fcntl, termios
try:
    fcntl.ioctl(0, termios.TIOCSTI, b'X'); print('typed')
except OSError as e:
    print('no-typing', e.errno)
try:
    open('/dev/tty', 'rb'); print('tty-opened')
except OSError as e:
    print('no-tty', e.errno)
\"";
        let tree = tempfile::TempDir::new().unwrap();
        let p = SandboxPolicy { stdin: true, ..policy(&LandlockBackend, "unused", tree.path(), script) };
        let (planned, handle) = LandlockBackend.run(&p);
        let _removed = Removed(&LandlockBackend, handle);
        // The launcher as a terminal starts it: a session of its own, the terminal its controlling one (`setsid --ctty`).
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.arg("-c").arg(r#"t=$0; exec setsid -w --ctty "$@" <"$t""#).arg(&path);
        cmd.arg(planned.get_program()).args(planned.get_args()).env_clear();
        cmd.envs(planned.get_envs().filter_map(|(k, v)| v.map(|v| (k, v))));
        let ran = run_bounded(cmd, Duration::from_secs(60));
        let said = match &ran {
            Bounded::Finished { stdout, .. } => String::from_utf8_lossy(stdout).into_owned(),
            other => panic!("{}", describe(other)),
        };
        assert!(said.contains("no-typing") && said.contains("no-tty"), "{}", describe(&ran));
    }

    /// A test binary runs the helper before darkmux's runtime ignores SIGPIPE, so the launcher sets that up here instead.
    #[test]
    #[ignore = "needs Linux with Landlock ABI 6 and unprivileged user namespaces"]
    fn a_program_starts_with_no_signal_ignored_or_blocked() {
        use std::os::unix::process::CommandExt;
        let tree = tempfile::TempDir::new().unwrap();
        let p = policy(&LandlockBackend, "unused", tree.path(), "grep -E '^Sig(Blk|Ign)' /proc/self/status");
        let (mut cmd, handle) = LandlockBackend.run(&p);
        let _removed = Removed(&LandlockBackend, handle);
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                libc::signal(libc::SIGPIPE, libc::SIG_IGN);
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                libc::sigaddset(&mut set, libc::SIGUSR1);
                libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
                Ok(())
            });
        }
        let said = match run_bounded(cmd, Duration::from_secs(60)) {
            Bounded::Finished { success: true, stdout, .. } => String::from_utf8_lossy(&stdout).into_owned(),
            other => panic!("{}", describe(&other)),
        };
        assert_eq!(said, "SigBlk:\t0000000000000000\nSigIgn:\t0000000000000000\n");
    }

    #[test]
    #[ignore = "needs Linux with Landlock ABI 6 and unprivileged user namespaces"]
    fn the_kernel_calls_a_sandbox_never_needs_are_refused() {
        // Each call's number on the two architectures darkmux runs on.
        let script = r#"python3 -c "
import ctypes, os, platform
NR = {'aarch64': dict(unshare=97, setns=268, keyctl=219, add_key=217, request_key=218, bpf=280, perf_event_open=241, userfaultfd=282, clone=220, clone3=435),
      'x86_64': dict(unshare=272, setns=308, keyctl=250, add_key=248, request_key=249, bpf=321, perf_event_open=298, userfaultfd=323, clone=56, clone3=435)}[platform.machine()]
libc = ctypes.CDLL(None, use_errno=True)
CLONE_NEWUSER, CLONE_NEWNET, SIGCHLD = 0x10000000, 0x40000000, 17
# Each call in a child of its own: one that succeeds (a new namespace)
# changes what the next one sees. A child exits with the call's errno.
def errno_of(name, *args):
    child = os.fork()
    if child == 0:
        r = libc.syscall(ctypes.c_long(NR[name]), *[ctypes.c_long(a) for a in args])
        if r == 0 and name == 'clone':
            os._exit(0)
        if r > 0 and name == 'clone':
            os.waitpid(r, 0)
        os._exit(0 if r >= 0 else ctypes.get_errno())
    return os.waitstatus_to_exitcode(os.waitpid(child, 0)[1])
for label, name, args in (
    ('unshare', 'unshare', (CLONE_NEWUSER,)),
    ('unshare-net', 'unshare', (CLONE_NEWUSER | CLONE_NEWNET,)),
    ('setns', 'setns', (0, 0)),
    ('keyctl', 'keyctl', (0, -3, 0)),
    ('add_key', 'add_key', (0, 0, 0, 0, -3)),
    ('request_key', 'request_key', (0, 0, 0, 0)),
    ('bpf', 'bpf', (0, 0, 0)),
    ('perf_event_open', 'perf_event_open', (0, 0, -1, -1, 0)),
    # UFFD_USER_MODE_ONLY: allowed unprivileged even where vm.unprivileged_userfaultfd is 0.
    ('userfaultfd', 'userfaultfd', (1,)),
    ('clone3', 'clone3', (0, 0)),
    ('clone-newuser', 'clone', (CLONE_NEWUSER | SIGCHLD, 0, 0, 0, 0)),
    ('clone-fork', 'clone', (SIGCHLD, 0, 0, 0, 0)),
):
    print(label, errno_of(name, *args))
""#;
        let said = run_script(Network::None, script);
        let (eperm, enosys) = (libc::EPERM, libc::ENOSYS);
        let want = format!(
            "unshare {eperm}\nunshare-net {eperm}\nsetns {eperm}\nkeyctl {eperm}\nadd_key {eperm}\nrequest_key {eperm}\nbpf {eperm}\n\
             perf_event_open {eperm}\nuserfaultfd {eperm}\nclone3 {enosys}\nclone-newuser {eperm}\nclone-fork 0\n"
        );
        assert_eq!(said, want);
    }
}
