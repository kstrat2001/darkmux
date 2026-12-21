//! Daemon reachability probe and the every-dispatch nudge that records are not live.
//! Why it lives in flow, not serve: #463.

/// The built-in bottom tier only; call [`daemon_addr`]: #2765.
pub const DEFAULT_DAEMON_ADDR: &str = "127.0.0.1:8765";

/// Why a typed port: #907. This machine's port is [`daemon_port`]: #2765.
pub const DEFAULT_DAEMON_PORT: u16 = 8765;

pub fn daemon_addr() -> String {
    darkmux_types::config_access::serve_client_addr()
}

pub fn daemon_port() -> u16 {
    darkmux_types::config_access::serve_client_port()
}

pub const PROBE_TIMEOUT_MS: u64 = 300;

/// Why TCP only, and the address the nudge prints: #2765.
pub(crate) fn is_daemon_reachable_at(addr: &str) -> bool {
    let addr: std::net::SocketAddr = match addr.parse() {
        Ok(a) => a,
        Err(_) => return false,
    };
    is_addr_reachable(addr, std::time::Duration::from_millis(PROBE_TIMEOUT_MS))
}

fn is_addr_reachable(addr: std::net::SocketAddr, timeout: std::time::Duration) -> bool {
    std::net::TcpStream::connect_timeout(&addr, timeout).is_ok()
}

static RUNNING_INSIDE_DAEMON: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Why the nudge never runs inside the daemon: #3895.
pub fn mark_running_inside_daemon() {
    RUNNING_INSIDE_DAEMON.store(true, std::sync::atomic::Ordering::SeqCst);
}

fn running_inside_daemon() -> bool {
    RUNNING_INSIDE_DAEMON.load(std::sync::atomic::Ordering::SeqCst)
}

fn start_advice(exe: Option<&std::path::Path>) -> &'static str {
    let brewed = exe
        .map(|p| {
            let p = p.to_string_lossy();
            p.contains("/Cellar/") || p.starts_with("/opt/homebrew/") || p.starts_with("/usr/local/opt/")
        })
        .unwrap_or(false);
    if brewed {
        "start the daemon: `brew services start darkmux`."
    } else {
        "start the daemon: `darkmux serve`."
    }
}

fn nudge_message(
    verb_hint: &str,
    addr: &str,
    reachable: bool,
    inside_daemon: bool,
    exe: Option<&std::path::Path>,
) -> Option<String> {
    if inside_daemon || reachable {
        return None;
    }
    Some(format!(
        "[!] darkmux serve isn't reachable on {addr}. `{verb_hint}` will write flow records to disk \
         but you won't see them live. To enable live viewing, {}",
        start_advice(exe)
    ))
}

pub fn nudge_if_daemon_unreachable(verb_hint: &str) {
    // Why resolve once: #2765.
    let addr = daemon_addr();
    let inside = running_inside_daemon();
    let reachable = inside || is_daemon_reachable_at(&addr);
    let exe = std::env::current_exe().ok();
    if let Some(msg) = nudge_message(verb_hint, &addr, reachable, inside, exe.as_deref()) {
        eprintln!("{msg}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Why apart from the closed-port test: the TIME_WAIT race in #188.
    #[test]
    fn is_addr_reachable_returns_true_for_listening_port() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
        let open_addr = listener.local_addr().expect("local_addr");
        assert!(is_addr_reachable(open_addr, std::time::Duration::from_millis(PROBE_TIMEOUT_MS)));
    }

    /// Why port 1: refused at once and never bound; an ephemeral port races TIME_WAIT (#188).
    #[test]
    fn is_addr_reachable_returns_false_for_closed_port() {
        let closed: std::net::SocketAddr = "127.0.0.1:1".parse().unwrap();
        assert!(!is_addr_reachable(closed, std::time::Duration::from_millis(PROBE_TIMEOUT_MS)));
    }

    #[test]
    fn is_addr_reachable_respects_probe_timeout_budget() {
        // TEST-NET-1 (RFC 5737), so the timeout path runs, not connect-refused.
        let dead: std::net::SocketAddr = "192.0.2.1:1".parse().unwrap();
        let timeout = std::time::Duration::from_millis(PROBE_TIMEOUT_MS);
        let start = std::time::Instant::now();
        let result = is_addr_reachable(dead, timeout);
        let elapsed = start.elapsed();

        assert!(!result, "unroutable address must report unreachable");
        // Why 4x, not 2x: #3895.
        assert!(
            elapsed < std::time::Duration::from_millis(PROBE_TIMEOUT_MS * 4),
            "probe should respect ~{}ms budget, took {:?}",
            PROBE_TIMEOUT_MS,
            elapsed
        );
    }

    #[test]
    fn default_daemon_addr_is_127_0_0_1_8765() {
        assert_eq!(DEFAULT_DAEMON_ADDR, "127.0.0.1:8765");
        let parsed: std::net::SocketAddr = DEFAULT_DAEMON_ADDR.parse().expect("must parse");
        assert_eq!(parsed.port(), 8765);
        assert!(parsed.ip().is_loopback());
        assert_eq!(parsed.port(), DEFAULT_DAEMON_PORT);
        // Why: #2765.
        assert_eq!(
            format!(
                "{}:{}",
                darkmux_types::config_access::SERVE_BIND_DEFAULT,
                darkmux_types::config_access::SERVE_PORT_DEFAULT
            ),
            DEFAULT_DAEMON_ADDR
        );
    }

    #[serial_test::serial]
    #[test]
    fn the_probe_follows_the_configured_port_not_the_built_in_literal() {
        let k = "DARKMUX_SERVE_PORT";
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k) };
        assert_eq!(daemon_addr(), DEFAULT_DAEMON_ADDR, "unset resolves to the built-in");

        unsafe { std::env::set_var(k, "8799") };
        assert_eq!(daemon_addr(), "127.0.0.1:8799", "the configured port wins");
        assert_eq!(daemon_port(), 8799);
        assert_ne!(
            daemon_addr(),
            DEFAULT_DAEMON_ADDR,
            "if this ever equals the literal again, every client is back to \
             probing a port the daemon may not be on"
        );

        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn a_listener_on_a_non_default_port_is_reachable_once_the_config_names_it() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
        let port = listener.local_addr().expect("local_addr").port();
        let k = "DARKMUX_SERVE_PORT";
        let prev = std::env::var(k).ok();

        unsafe { std::env::set_var(k, port.to_string()) };
        assert!(
            is_daemon_reachable_at(&daemon_addr()),
            "the resolved address must be the one actually probed"
        );

        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    #[test]
    fn no_nudge_inside_the_daemon_even_when_the_probe_would_fail() {
        assert_eq!(nudge_message("dispatch", "127.0.0.1:8765", false, true, None), None);
    }

    #[test]
    fn nudge_names_the_address_when_outside_and_unreachable() {
        let m = nudge_message("dispatch", "127.0.0.1:8765", false, false, None).unwrap();
        assert!(m.contains("127.0.0.1:8765"), "{m}");
        assert_eq!(nudge_message("dispatch", "127.0.0.1:8765", true, false, None), None);
    }

    #[test]
    fn brew_advice_only_for_a_brewed_binary() {
        let brewed = std::path::Path::new("/opt/homebrew/Cellar/darkmux/5.0/bin/darkmux");
        let cargo = std::path::Path::new("/Users/x/.cargo/bin/darkmux");
        assert!(start_advice(Some(brewed)).contains("brew services"));
        assert!(!start_advice(Some(cargo)).contains("brew"));
        assert!(!start_advice(None).contains("brew"));
    }

    #[test]
    fn marking_the_daemon_is_process_wide() {
        mark_running_inside_daemon();
        assert!(running_inside_daemon());
    }
}
