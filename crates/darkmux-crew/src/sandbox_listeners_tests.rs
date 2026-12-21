use super::*;
use darkmux_platform::{FakePlatform, PortListener};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn at(addr: &str, pid: u32) -> PortListener {
    PortListener { addr: Some(addr.parse().unwrap()), text: addr.to_string(), scope: None, pid: Some(pid) }
}

/// Short enough that a test waits milliseconds; nothing below depends on the wall clock otherwise.
const FAST: Duration = Duration::from_millis(5);

fn watched(fake: FakePlatform, within: Duration) -> Vec<String> {
    let fake = Arc::new(fake);
    let stops = Arc::new(Mutex::new(Vec::new()));
    let watch = {
        let (fake, stops) = (Arc::clone(&fake), Arc::clone(&stops));
        ListenerWatch::start(FAST, move || look(&*fake, BackendKind::Seatbelt, "a dispatch", 100, &darkmux_sandbox::way_back_to_docker_given("seatbelt", darkmux_types::config_access::Source::Config)), move |why| stops.lock().unwrap().push(why))
    };
    let deadline = Instant::now() + within;
    while stops.lock().unwrap().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    drop(watch);
    let got = stops.lock().unwrap().clone();
    got
}

#[test]
fn a_listener_beyond_the_loopback_stops_the_sandbox_naming_it() {
    let fake = FakePlatform { held_listeners: vec![(100, vec![(4100, at("127.0.0.1", 7)), (4321, at("0.0.0.0", 8))])], ..Default::default() };
    let stops = watched(fake, Duration::from_secs(5));
    assert_eq!(stops.len(), 1, "{stops:?}");
    for part in [
        "the program listened on 0.0.0.0:4321 (pid 8)",
        "a server in a dispatch must listen on 127.0.0.1 (or localhost)",
        "A dispatch in the `seatbelt` sandbox",
        "#3559",
    ] {
        assert!(stops[0].contains(part), "{part} not in {}", stops[0]);
    }
    assert!(!stops[0].contains(":4100"), "a loopback listener named: {}", stops[0]);
}

#[test]
fn loopback_listeners_never_stop_the_sandbox() {
    let fake = FakePlatform { held_listeners: vec![(100, vec![(4100, at("127.0.0.1", 7)), (4101, at("::1", 7))])], ..Default::default() };
    assert_eq!(watched(fake, Duration::from_millis(200)), Vec::<String>::new());
}

#[test]
fn another_leaders_listener_does_not_stop_this_sandbox() {
    let fake = FakePlatform { held_listeners: vec![(200, vec![(4321, at("0.0.0.0", 9))])], ..Default::default() };
    assert_eq!(watched(fake, Duration::from_millis(200)), Vec::<String>::new());
}

fn reading(reads: &[bool]) -> FakePlatform {
    let fake = FakePlatform::default();
    *fake.held_listeners_reads.lock().unwrap() = reads.iter().copied().collect();
    fake
}

#[test]
fn an_unreadable_listing_twice_running_stops_the_sandbox() {
    assert_eq!(watched(reading(&[false]), Duration::from_millis(200)), Vec::<String>::new());
    assert_eq!(watched(reading(&[false, true, false, true, false]), Duration::from_millis(200)), Vec::<String>::new(), "misses a read separates");
    let twice = reading(&[false, false]);
    let stops = watched(twice, Duration::from_secs(5));
    assert_eq!(stops.len(), 1, "{stops:?}");
    for part in ["cannot read", "seatbelt", "#3559", "docker"] {
        assert!(stops[0].contains(part), "{part} not in {}", stops[0]);
    }
}

#[test]
fn a_dropped_watch_ends_at_once() {
    let looks = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let watch = {
        let looks = Arc::clone(&looks);
        ListenerWatch::start(Duration::from_secs(3600), move || {
            looks.fetch_add(1, Ordering::SeqCst);
            Look::Clear
        }, |_| panic!("no stop"))
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while looks.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    let dropped = Instant::now();
    drop(watch);
    assert!(dropped.elapsed() < Duration::from_secs(1), "{:?}", dropped.elapsed());
    assert_eq!(looks.load(Ordering::SeqCst), 1, "it looked once, then waited");
}

#[test]
fn only_a_sandbox_on_the_host_is_watched() {
    let handle = |backend| darkmux_sandbox::SandboxHandle { backend, id: "darkmux-dispatch-x".into() };
    assert!(watch(&handle(BackendKind::Docker), 1234, "a dispatch", String::new(), |_| {}).is_none());
    assert!(watch(&handle(BackendKind::Seatbelt), std::process::id(), "a dispatch", String::new(), |_| {}).is_some());
    assert!(watch(&handle(BackendKind::Landlock), std::process::id(), "a dispatch", String::new(), |_| {}).is_some());
}

#[test]
fn a_shared_listener_is_named_once_with_its_holders() {
    let why = exposure_reason(BackendKind::Landlock, "a dispatch", &[(80, at("::", 3)), (80, at("::", 4)), (81, at("192.168.1.5", 4))]).unwrap();
    assert_eq!(why.matches("[::]:80").count(), 1, "{why}");
    assert!(why.contains("[::]:80 (pids 3, 4)") && why.contains("192.168.1.5:81 (pid 4)") && why.contains("landlock"), "{why}");
    assert_eq!(exposure_reason(BackendKind::Landlock, "a dispatch", &[(80, at("127.0.0.1", 3))]), None);
}
