//! Test helpers shared by the runtime's tests. Why `GuardedMockServer`
//! (httpmock serves the first-registered match): #2599, #2541.
#![cfg(test)]
// The one place allowed to name `httpmock::MockServer` (clippy.toml forbids it): #2599.
#![allow(clippy::disallowed_types)]

use httpmock::{Mock, MockServer, Then, When};

/// One `.mock(...)` call recorded by [`GuardedMockServer`].
struct Registration {
    id: usize,
    location: &'static std::panic::Location<'static>,
    expect_zero: bool,
}

/// Fails at drop on a mock never served, unless `mock_expect_zero`: #2599.
/// Why no `Deref` to the inner server, and why ids, not `Mock`s: #3894.
pub struct GuardedMockServer {
    server: MockServer,
    registrations: std::cell::RefCell<Vec<Registration>>,
}

impl GuardedMockServer {
    pub fn start() -> Self {
        Self { server: MockServer::start(), registrations: std::cell::RefCell::new(Vec::new()) }
    }

    pub fn base_url(&self) -> String {
        self.server.base_url()
    }

    /// Panics at drop, naming this call site, if the mock is never served.
    #[track_caller]
    pub fn mock<F>(&self, config_fn: F) -> Mock<'_>
    where
        F: FnOnce(When, Then),
    {
        self.register(false, config_fn)
    }

    /// A mock legitimately never served. Panics at registration if a real mock is
    /// already registered here; the ordering rule and its limits: #2599.
    #[track_caller]
    pub fn mock_expect_zero<F>(&self, reason: &'static str, config_fn: F) -> Mock<'_>
    where
        F: FnOnce(When, Then),
    {
        let caller = std::panic::Location::caller();
        assert!(
            !reason.trim().is_empty(),
            "mock_expect_zero(...) at {caller} requires a non-empty reason explaining why \
             zero hits is legitimate here",
        );
        if let Some(real) = self.registrations.borrow().iter().find(|reg| !reg.expect_zero) {
            panic!(
                "mock_expect_zero(...) at {caller} was registered AFTER a real .mock(...) \
                 already exists on this server, registered at {} (#2599). httpmock serves \
                 the first-registered match — an expect-zero mock registered after a real \
                 one can be silently shadowed by it, and its matcher may never even be \
                 evaluated, which is exactly the defect class this type exists to prevent. \
                 Move the mock_expect_zero(...) call at {caller} to before the real \
                 .mock(...) call at {}.",
                real.location, real.location,
            );
        }
        self.register(true, config_fn)
    }

    #[track_caller]
    fn register<F>(&self, expect_zero: bool, config_fn: F) -> Mock<'_>
    where
        F: FnOnce(When, Then),
    {
        let location = std::panic::Location::caller();
        let mock = self.server.mock(config_fn);
        self.registrations.borrow_mut().push(Registration { id: mock.id, location, expect_zero });
        mock
    }
}

impl Drop for GuardedMockServer {
    fn drop(&mut self) {
        // Stand down while a test is already failing; a second panic would abort: #2599.
        if std::thread::panicking() {
            return;
        }
        let unhit: Vec<&'static std::panic::Location<'static>> = self
            .registrations
            .borrow()
            .iter()
            .filter(|reg| !reg.expect_zero)
            .filter(|reg| Mock::new(reg.id, &self.server).hits() == 0)
            .map(|reg| reg.location)
            .collect();
        assert!(
            unhit.is_empty(),
            "{} mock(s) registered on this GuardedMockServer were never hit (#2599: a \
             broader mock registered earlier may be shadowing them — httpmock serves the \
             first-registered match, not the most specific one, so a later mock whose \
             predicate is fully covered by an earlier one is silently unreachable). If this \
             mock is a deliberate exception (a trap, an untaken branch, an observe-only \
             matcher), register it with `mock_expect_zero` instead of `mock` — BEFORE any \
             real `.mock(...)` call on this server. Registered at:\n{}",
            unhit.len(),
            unhit.iter().map(|l| format!("  - {l}")).collect::<Vec<_>>().join("\n"),
        );
    }
}

/// A raw SSE server that plays a script of delayed `data:` payloads (or `:` comment
/// lines): #2889, #3210. Why a bare `TcpListener` and a drained request: #2889.
pub(crate) fn sse_server_scripted(script: Vec<(std::time::Duration, String)>) -> String {
    use std::io::{BufRead, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let mut head = std::io::BufReader::new(sock.try_clone().unwrap());
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            if head.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                break;
            }
            if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                content_length = v.trim().parse().unwrap_or(0);
            }
        }
        if content_length > 0 {
            let mut body = vec![0u8; content_length];
            let _ = std::io::Read::read_exact(&mut head, &mut body);
        }
        let _ = sock.write_all(
            b"HTTP/1.1 200 OK\r\n\
              Content-Type: text/event-stream\r\n\
              Transfer-Encoding: chunked\r\n\r\n",
        );
        let _ = sock.flush();
        for (delay, data) in script {
            std::thread::sleep(delay);
            let payload = if data.starts_with(':') { format!("{data}\n\n") } else { format!("data: {data}\n\n") };
            if sock
                .write_all(format!("{:x}\r\n{payload}\r\n", payload.len()).as_bytes())
                .is_err()
            {
                return;
            }
            let _ = sock.flush();
        }
        let done = "data: [DONE]\n\n";
        let _ = sock.write_all(format!("{:x}\r\n{done}\r\n0\r\n\r\n", done.len()).as_bytes());
        let _ = sock.flush();
    });
    format!("http://{addr}/v1")
}

/// Fails when `f` has not returned within `limit`, instead of hanging the suite: #3833.
pub(crate) fn within<T: Send + 'static>(limit: std::time::Duration, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let out = f();
        let _ = tx.send(());
        out
    });
    match rx.recv_timeout(limit) {
        Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            worker.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            panic!("did not finish within {limit:?}: the loop under test never ended")
        }
    }
}

/// Answers each request with the next scripted reply and records every body: #3136.
/// Past the end of the script it answers 500.
pub(crate) fn json_server_sequenced(
    script: Vec<(std::time::Duration, &'static str, String)>,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    let mut replies = script.into_iter();
    json_server(move |_| replies.next())
}

/// Answers each request with what `reply` makes of its body, and records every body: #3764.
pub(crate) fn json_server(
    mut reply: impl FnMut(&str) -> Option<(std::time::Duration, &'static str, String)> + Send + 'static,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::{BufRead, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = requests.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut sock) = stream else { return };
            let mut head = std::io::BufReader::new(sock.try_clone().unwrap());
            let mut content_length = 0usize;
            loop {
                let mut line = String::new();
                if head.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_length = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0u8; content_length];
            let _ = head.read_exact(&mut body);
            let body = String::from_utf8_lossy(&body).to_string();
            seen.lock().unwrap().push(body.clone());
            let (status, content_type, payload) = match reply(&body) {
                Some((delay, ct, b)) => {
                    std::thread::sleep(delay);
                    ("200 OK", ct, b)
                }
                None => ("500 Internal Server Error", "text/plain", "script exhausted".to_string()),
            };
            let _ = sock.write_all(
                format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                )
                .as_bytes(),
            );
            let _ = sock.flush();
        }
    });
    (format!("http://{addr}/v1"), requests)
}

mod self_tests {
    use super::*;

    #[test]
    fn a_server_where_every_mock_is_hit_drops_cleanly() {
        let server = GuardedMockServer::start();
        let _m = server.mock(|when, then| {
            when.method(httpmock::Method::GET).path("/ok");
            then.status(200);
        });
        let response = raw_http_get(&format!("{}/ok", server.base_url()));
        assert_eq!(response, 200);
    }

    #[test]
    fn an_expect_zero_mock_left_unhit_drops_cleanly() {
        let server = GuardedMockServer::start();
        let _trap = server.mock_expect_zero("deliberate trap; this self-test never sends a request that should reach it", |when, then| {
            when.method(httpmock::Method::GET).path("/should-not-be-reached");
            then.status(500);
        });
        let _live = server.mock(|when, then| {
            when.method(httpmock::Method::GET).path("/ok");
            then.status(200);
        });
        let response = raw_http_get(&format!("{}/ok", server.base_url()));
        assert_eq!(response, 200);
    }

    /// A shadowed real mock fails the test at drop with no assertion in the body: #2599.
    #[test]
    #[should_panic(expected = "1 mock(s) registered on this GuardedMockServer were never hit")]
    fn a_shadowed_mock_with_no_explicit_check_fails_at_teardown() {
        let server = GuardedMockServer::start();
        let _catch_all = server.mock(|when, then| {
            when.method(httpmock::Method::GET).path("/ok");
            then.status(200);
        });
        let _shadowed = server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/ok")
                .header("x-only-if-not-shadowed", "true");
            then.status(200);
        });
        let _ = raw_http_get(&format!("{}/ok", server.base_url()));
    }

    /// An exemption registered after a real mock panics at registration: #2599.
    #[test]
    #[should_panic(expected = "was registered AFTER a real .mock(...) already exists")]
    fn an_expect_zero_registered_after_a_real_mock_panics_at_registration() {
        let server = GuardedMockServer::start();
        let _catch_all = server.mock(|when, then| {
            when.method(httpmock::Method::GET).path("/ok");
            then.status(200);
        });
        let _would_be_shadowed = server.mock_expect_zero(
            "self-test: this call is expected to panic before it registers anything",
            |when, then| {
                when.method(httpmock::Method::GET)
                    .path("/ok")
                    .header("x-only-if-not-shadowed", "true");
                then.status(200);
            },
        );
    }

    /// The ordering panic names both call sites, the exemption's and the real mock's: #2599.
    #[test]
    #[serial_test::serial]
    fn the_panic_names_both_the_exemption_and_the_real_mock_it_was_shadowed_by() {
        let server = GuardedMockServer::start();
        let _catch_all = server.mock(|when, then| {
            when.method(httpmock::Method::GET).path("/ok");
            then.status(200);
        });
        let msg = capture_panic_message(std::panic::AssertUnwindSafe(|| {
            let _would_be_shadowed = server.mock_expect_zero(
                "self-test: expected to panic before registering, naming both sites",
                |when, then| {
                    when.method(httpmock::Method::GET)
                        .path("/ok")
                        .header("x-only-if-not-shadowed", "true");
                    then.status(200);
                },
            );
        }));
        // Serve `_catch_all` so its own drop check does not mask this assertion.
        let response = raw_http_get(&format!("{}/ok", server.base_url()));
        assert_eq!(response, 200, "sanity: the real mock must actually be reachable");
        let file = std::path::Path::new(file!())
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("test_support.rs");
        let prefix = format!("{file}:");
        let distinct_lines: std::collections::HashSet<&str> = msg
            .split(&prefix)
            .skip(1)
            .filter_map(|rest| rest.split(':').next())
            .collect();
        assert_eq!(
            distinct_lines.len(),
            2,
            "the panic must name TWO distinct locations — the mock_expect_zero call site \
             AND the real .mock(...) call site it was shadowed by — not the same location \
             twice over; found {} distinct line(s) in: {msg}",
            distinct_lines.len(),
        );
    }

    #[test]
    #[should_panic(expected = "requires a non-empty reason")]
    fn an_empty_reason_is_rejected() {
        let server = GuardedMockServer::start();
        let _ = server.mock_expect_zero("   ", |when, then| {
            when.method(httpmock::Method::GET).path("/never");
            then.status(500);
        });
    }

    /// A helper that registers on a caller's behalf must be `#[track_caller]`: #2599.
    #[track_caller]
    fn register_an_unhit_mock_via_helper(server: &GuardedMockServer) {
        server.mock(|when, then| {
            when.method(httpmock::Method::GET).path("/never-called-via-helper");
            then.status(200);
        });
    }

    /// Each server's drop panic names its own call site through the helper: #2599.
    /// Serial: it installs a process-global panic hook.
    #[test]
    #[serial_test::serial]
    fn a_helper_marked_track_caller_reports_the_calling_tests_own_line() {
        let server_a = GuardedMockServer::start();
        // The call and `line!()` must share one physical line.
        let call_a_line = { register_an_unhit_mock_via_helper(&server_a); line!() };
        let msg_a = capture_panic_message(std::panic::AssertUnwindSafe(|| drop(server_a)));

        let server_b = GuardedMockServer::start();
        let call_b_line = { register_an_unhit_mock_via_helper(&server_b); line!() };
        let msg_b = capture_panic_message(std::panic::AssertUnwindSafe(|| drop(server_b)));

        assert_ne!(
            call_a_line, call_b_line,
            "the two calls must be on different lines for this test to prove anything"
        );
        let file = std::path::Path::new(file!())
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("test_support.rs");
        let site_a = format!("{file}:{call_a_line}:");
        let site_b = format!("{file}:{call_b_line}:");
        assert!(
            msg_a.contains(&site_a),
            "server A's panic must name ITS OWN call site ({site_a}), not the helper's \
             internal line — got: {msg_a}"
        );
        assert!(
            !msg_a.contains(&site_b),
            "server A's panic must NOT name server B's call site ({site_b}) — got: {msg_a}"
        );
        assert!(
            msg_b.contains(&site_b),
            "server B's panic must name ITS OWN call site ({site_b}), not the helper's \
             internal line — got: {msg_b}"
        );
        assert!(
            !msg_b.contains(&site_a),
            "server B's panic must NOT name server A's call site ({site_a}) — got: {msg_b}"
        );
    }

    /// The panic's full formatted text, via a hook: `assert!`'s payload is not a `String`.
    fn capture_panic_message(f: impl FnOnce() + std::panic::UnwindSafe) -> String {
        use std::sync::{Arc, Mutex};
        let captured = Arc::new(Mutex::new(String::new()));
        let captured_in_hook = Arc::clone(&captured);
        let previous_hook = std::panic::take_hook();
        // The hook is process-global; capture only this thread's panic.
        let this_thread = std::thread::current().id();
        std::panic::set_hook(Box::new(move |info| {
            if std::thread::current().id() == this_thread {
                *captured_in_hook.lock().unwrap() = info.to_string();
            }
        }));
        let result = std::panic::catch_unwind(f);
        std::panic::set_hook(previous_hook);
        assert!(result.is_err(), "expected a panic, but the closure returned normally");
        let msg = captured.lock().unwrap().clone();
        assert!(!msg.is_empty(), "the panic hook never fired — nothing was captured");
        msg
    }

    fn raw_http_get(url: &str) -> u16 {
        use std::io::{Read, Write};
        use std::net::TcpStream;
        let after_scheme = url.trim_start_matches("http://");
        let (host_port, path) = after_scheme.split_once('/').unwrap_or((after_scheme, ""));
        let mut stream = TcpStream::connect(host_port).expect("connect to mock server");
        let request =
            format!("GET /{path} HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).expect("write request");
        let mut resp = String::new();
        stream.read_to_string(&mut resp).expect("read response");
        resp.split_whitespace()
            .nth(1)
            .and_then(|code| code.parse::<u16>().ok())
            .expect("parse status code")
    }
}

/// Per-thread allocation counters from a global allocator; a tool runs on its
/// caller's thread, so other tests do not skew [`peak_allocated_during`].
pub(crate) mod thread_alloc {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    thread_local! {
        static LIVE: Cell<isize> = const { Cell::new(0) };
        static PEAK: Cell<isize> = const { Cell::new(0) };
    }

    struct Counting;

    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let p = unsafe { System.alloc(layout) };
            if !p.is_null() {
                let _ = LIVE.try_with(|live| {
                    live.set(live.get() + layout.size() as isize);
                    let _ = PEAK.try_with(|peak| peak.set(peak.get().max(live.get())));
                });
            }
            p
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) };
            let _ = LIVE.try_with(|live| live.set(live.get() - layout.size() as isize));
        }
    }

    #[global_allocator]
    static ALLOC: Counting = Counting;

    pub(crate) fn peak_allocated_during<T>(f: impl FnOnce() -> T) -> (usize, T) {
        let start = LIVE.with(Cell::get);
        PEAK.with(|peak| peak.set(start));
        let out = f();
        let peak = PEAK.with(Cell::get);
        ((peak - start).max(0) as usize, out)
    }
}
