use super::*;
use std::io::{ErrorKind, Read, Write};

fn anybody() -> Admits {
    Arc::new(|_, _| true)
}

fn a_server() -> (TcpListener, String) {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let to = server.local_addr().unwrap().to_string();
    (server, to)
}

fn dial(port: u16) -> TcpStream {
    let c = TcpStream::connect(("127.0.0.1", port)).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    c
}

/// A read that times out is a connection left open.
fn is_dropped(c: &mut TcpStream) -> bool {
    matches!(c.read(&mut [0; 1]).map_err(|e| e.kind()), Ok(0) | Err(ErrorKind::ConnectionReset))
}

#[test]
fn a_relay_carries_both_ways_and_ends_when_dropped() {
    let (server, to) = a_server();
    let dir = tempfile::tempdir().unwrap();
    let relay = EndpointRelay::start(&to, anybody(), dir.path()).unwrap();
    let echo = std::thread::spawn(move || {
        let (mut s, _) = server.accept().unwrap();
        let mut said = String::new();
        s.read_to_string(&mut said).unwrap();
        s.write_all(format!("heard {said}").as_bytes()).unwrap();
    });
    let mut c = dial(relay.port);
    c.write_all(b"hello").unwrap();
    c.shutdown(Shutdown::Write).unwrap();
    let mut back = String::new();
    c.read_to_string(&mut back).unwrap();
    echo.join().unwrap();
    assert_eq!(back, "heard hello");

    let port = relay.port;
    drop(relay);
    let gone = (0..100).any(|_| {
        std::thread::sleep(Duration::from_millis(20));
        TcpStream::connect(("127.0.0.1", port)).is_err()
    });
    assert!(gone, "the relay still listens after its run");
}

/// Half an answer that reads as a whole one is a run that ends well. Why: #3312.
#[test]
fn a_connection_the_endpoint_breaks_is_broken_for_the_runtime_too() {
    let (server, to) = a_server();
    let dir = tempfile::tempdir().unwrap();
    let relay = EndpointRelay::start(&to, anybody(), dir.path()).unwrap();
    let (half_read, go_on) = std::sync::mpsc::channel();
    let breaking = std::thread::spawn(move || {
        let (mut s, _) = server.accept().unwrap();
        let mut asked = [0; 5];
        s.read_exact(&mut asked).unwrap();
        s.write_all(b"half").unwrap();
        go_on.recv().unwrap();
        break_off(&s);
    });
    let mut c = dial(relay.port);
    c.write_all(b"hello").unwrap();
    let mut half = [0; 4];
    c.read_exact(&mut half).unwrap();
    half_read.send(()).unwrap();
    breaking.join().unwrap();
    assert_eq!(c.read(&mut half).unwrap_err().kind(), ErrorKind::ConnectionReset);
}

/// The reason is there before the connection ends, and goes once the endpoint answers. Why: #3312.
#[test]
fn an_endpoint_that_cannot_be_reached_ends_the_connection_and_says_why() {
    let (server, to) = a_server();
    drop(server);
    let relays = Relays { launcher: Default::default(), notices: Some(tempfile::tempdir().unwrap()), all: Vec::new() };
    let dir = relays.given().notices.unwrap();
    let relay = EndpointRelay::start(&to, anybody(), &dir).unwrap();
    let mut back = Vec::new();
    assert_eq!(dial(relay.port).read_to_end(&mut back).unwrap(), 0);
    let notice = dir.join(relay.port.to_string());
    let said = std::fs::read_to_string(&notice).unwrap();
    assert!(said.starts_with(&format!("the model endpoint {to} cannot be reached: Connection refused")), "{said}");

    let server = TcpListener::bind(&to).unwrap();
    let c = dial(relay.port);
    let _held = server.accept().unwrap();
    assert!((0..200).any(|_| {
        std::thread::sleep(Duration::from_millis(10));
        !notice.exists()
    }), "an old reason would explain a later error");
    drop(c);
}

#[test]
fn what_may_not_pass_never_reaches_the_endpoint() {
    let (server, to) = a_server();
    let dir = tempfile::tempdir().unwrap();
    let relay = EndpointRelay::start(&to, Arc::new(|_, _| false), dir.path()).unwrap();
    for _ in 0..MAX_CARRIED + 1 {
        let mut c = dial(relay.port);
        let _ = c.write_all(b"GET / HTTP/1.1\r\nHost: other.example\r\n\r\n");
        assert!(is_dropped(&mut c));
    }
    server.set_nonblocking(true).unwrap();
    assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
}

#[test]
fn only_so_many_connections_are_carried_at_once() {
    let (server, to) = a_server();
    let dir = tempfile::tempdir().unwrap();
    let relay = EndpointRelay::start(&to, anybody(), dir.path()).unwrap();
    let mut held: Vec<_> = (0..MAX_CARRIED).map(|_| (dial(relay.port), server.accept().unwrap())).collect();
    assert!(is_dropped(&mut dial(relay.port)), "one too many");
    drop(held.pop());
    let carried_again = (0..200).any(|_| {
        std::thread::sleep(Duration::from_millis(10));
        let c = dial(relay.port);
        c.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        (&c).read(&mut [0; 1]).is_err()
    });
    assert!(carried_again, "a closed connection still counts");
}

/// An endpoint that answers each call and then keeps its side of the connection.
fn a_server_that_never_closes() -> (std::sync::mpsc::Receiver<TcpStream>, String) {
    let (server, to) = a_server();
    let (keep, kept) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for s in server.incoming() {
            let mut s = s.unwrap();
            s.read_exact(&mut [0; 1]).unwrap();
            s.write_all(b"a").unwrap();
            let _ = keep.send(s);
        }
    });
    (kept, to)
}

fn answered(relay: &EndpointRelay) -> std::io::Result<TcpStream> {
    let mut c = dial(relay.port);
    c.write_all(b"q")?;
    c.read_exact(&mut [0; 1])?;
    Ok(c)
}

/// Why: #3312. The 17th call of a run found every slot taken by calls that had ended.
#[test]
fn an_endpoint_that_never_closes_holds_no_slot_and_no_connection() {
    let (kept, to) = a_server_that_never_closes();
    let dir = tempfile::tempdir().unwrap();
    let relay = EndpointRelay::start(&to, anybody(), dir.path()).unwrap();
    let mut kept: Vec<TcpStream> = (1..=MAX_CARRIED * 2)
        .map(|n| {
            answered(&relay).unwrap_or_else(|e| panic!("call {n}: {e}"));
            kept.recv().unwrap()
        })
        .collect();
    let ended = |s: &mut TcpStream| (0..500).any(|_| {
        std::thread::sleep(Duration::from_millis(10));
        s.write_all(b"more").is_err()
    });
    assert!(kept.iter_mut().all(ended), "the endpoint's side is still open long after the runtime closed");
}

/// Why: #3312. A client that only stopped sending reads a break, never a short answer that looks whole.
#[test]
fn an_answer_cut_at_the_grace_reads_as_a_break() {
    let (_kept, to) = a_server_that_never_closes();
    let dir = tempfile::tempdir().unwrap();
    let relay = EndpointRelay::start(&to, anybody(), dir.path()).unwrap();
    let mut c = answered(&relay).unwrap();
    c.shutdown(Shutdown::Write).unwrap();
    assert_eq!(c.read(&mut [0; 1]).unwrap_err().kind(), ErrorKind::ConnectionReset);
}

/// The launcher's child is the runtime; the runtime's own is a command of the model's. Why: #3312.
#[test]
fn only_a_connection_the_launchers_own_child_holds_is_the_runtimes() {
    let at = |port: u16| SocketAddr::from(([127, 0, 0, 1], port));
    let fake = darkmux_platform::FakePlatform {
        process_table: Some(vec![(100, 50, 100, 100), (101, 100, 100, 100), (102, 101, 102, 102), (103, 1, 102, 102)]),
        tcp_peers: vec![(at(1), 101), (at(2), 102), (at(3), 103), (at(4), 50)],
        ..Default::default()
    };
    let passes = |port| is_the_runtimes(&fake, 100, at(port), at(9));
    assert_eq!([1, 2, 3, 4, 5].map(passes), [true, false, false, false, false]);
    assert!(!is_the_runtimes(&darkmux_platform::FakePlatform::default(), 100, at(1), at(9)), "an unreadable table lets nothing pass");
}

#[test]
fn nothing_passes_before_the_launcher_is_known() {
    let launcher = OnceLock::new();
    assert_eq!(known_within(&launcher, Duration::from_millis(20)), None);
    launcher.set(7).unwrap();
    assert_eq!(known_within(&launcher, Duration::ZERO), Some(7));
}
