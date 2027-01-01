//! (#3448) `prepare` against a stand-in Tensorfold binary and a fake
//! machine: no real engine, no real LM Studio, no real memory reading.

use super::*;
use darkmux_types::engine_record::ServerState;
use std::cell::RefCell;
use std::path::PathBuf;
use std::time::Duration;

/// What the stand-in prints for `capabilities --json` and `serve --help`: a
/// few flags, `--keep-warm` taking a value.
const FAKE_CAPS: &str = r#"{"schema":1,"serve":{"flags":{"--drafter":{},"--host":{},"--port":{},"--name":{},"--context":{},"--allowed-host":{},"--no-update-check":{},"--keep-warm":{},"--slide":{}}}}"#;
const FAKE_USAGE: &str = "usage: tensorfold serve [-h] [--drafter DRAFTER] [--host HOST] [--port PORT] [--name NAME] [--allowed-host NAME] [--context CONTEXT] [--keep-warm SECONDS] [--slide] [--no-update-check] model";

/// A stand-in `tensorfold-native` whose `serve` runs a tiny server answering `GET /v1/models` with its `--name`.
fn fake_tensorfold(dir: &std::path::Path, version: &str, floor_gib: f64) -> PathBuf {
    fake_tensorfold_of(dir, version, GIB, floor_gib)
}

/// [`fake_tensorfold`], its `info` naming `weights_bytes` of weights.
fn fake_tensorfold_of(dir: &std::path::Path, version: &str, weights_bytes: u64, floor_gib: f64) -> PathBuf {
    // Stable scripts behind a per-test link (see `stable_script`): a freshly
    // written executable can wait seconds for macOS to assess it.
    let server = stable_script(
        "tf_serve.py",
        r#"
import json, sys
from http.server import BaseHTTPRequestHandler, HTTPServer
a = sys.argv[1:]
port = int(a[a.index("--port") + 1]); name = a[a.index("--name") + 1]
if "--slide" in a:
    # A slow start: the server answers 1.5 s after it is spawned.
    import time; time.sleep(1.5)
class H(BaseHTTPRequestHandler):
    def do_GET(self):
        body = json.dumps({"object": "list", "data": [{"id": name}]}).encode()
        self.send_response(200); self.send_header("Content-Type", "application/json"); self.end_headers(); self.wfile.write(body)
    def log_message(self, *args): pass
class S(HTTPServer):
    def server_bind(self):
        import socketserver
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = "localhost", self.server_address[1]
S(("127.0.0.1", port), H).serve_forever()
"#,
    );
    let stable = stable_script(
        &format!("tensorfold-native-{weights_bytes}"),
        &format!(
            "#!/bin/sh\ncase \"$1\" in\n  --version) echo 'tensorfold-native {version}' ;;\n  info) printf 'weights: 1.00 GiB ({weights_bytes} bytes)\\nmemory floor: {floor_gib:.2} GiB (weights plus a margin)\\n' ;;\n  capabilities) echo '{FAKE_CAPS}' ;;\n  serve) if [ \"$2\" = --help ]; then echo '{FAKE_USAGE}'; exit 0; fi; shift; exec python3 -u {} serve \"$@\" ;;\nesac\n",
            server.display()
        ),
    );
    let bin = dir.join("tensorfold-native");
    let _ = std::fs::remove_file(&bin);
    std::os::unix::fs::symlink(&stable, &bin).unwrap();
    bin
}

/// A fixture port reserved for this process's life, below every ephemeral range: a dropped `bind(0)`
/// could be handed to another test's server first.
fn free_port() -> u16 {
    darkmux_types::test_ports::fixture_port()
}

#[test]
fn a_fake_engines_port_cannot_be_handed_to_another_listener() {
    let port = free_port();
    assert!(darkmux_types::test_ports::FIXTURE_PORT_RANGE.contains(&port), "{port} is an ephemeral port another bind(0) can be given");
    assert!(darkmux_types::test_ports::reserve(port).is_none(), "{port} is not reserved, so another test process can be handed it");
}

fn target(model: &str, port: u16) -> crate::target::Target {
    target_with_args(model, port, &[])
}

fn target_with_args(model: &str, port: u16, engine_args: &[&str]) -> crate::target::Target {
    target_at(model, port, 8192, engine_args)
}

fn target_at(model: &str, port: u16, n_ctx: u32, engine_args: &[&str]) -> crate::target::Target {
    let mut reg: darkmux_types::ProfileRegistry = serde_json::from_value(serde_json::json!({
        "profiles": {"p": {"models": [{"id": model, "n_ctx": n_ctx, "endpoint": "tf", "engine_args": engine_args}]}},
        "endpoints": {"tf": {"managed": "tensorfold", "port": port}}
    }))
    .unwrap();
    reg.materialize_endpoints();
    let profile = reg.profiles["p"].clone();
    let m = profile.models[0].clone();
    crate::target::target_for("p".into(), profile, m).unwrap()
}

/// A machine whose memory and LM Studio the test sets.
#[derive(Default)]
struct FakeMachine {
    reclaimable: RefCell<Option<u64>>,
    /// Bytes each unload frees.
    frees_per_unload: u64,
    lms: RefCell<Vec<String>>,
    unloaded: RefCell<Vec<String>>,
    /// How many times LM Studio's residents were listed.
    listed: RefCell<u32>,
    leased: Vec<String>,
    /// The machine's memory; `None` = unknown.
    capacity: Option<u64>,
    /// The standing utility binding (#3507).
    utility: Option<String>,
    /// The memory pressure each reading finds, in order; the last one
    /// stays. Empty: none can be read.
    pressure: RefCell<Vec<darkmux_platform::MemoryPressure>>,
    /// How many times the pressure was read.
    pressure_reads: RefCell<u32>,
    /// `runtime.memory.pressure_gate`; `None` is its default.
    gate: Option<darkmux_types::config::PressureGate>,
}

/// A pressure reading at the kernel's `level`.
fn pressure_at(level: darkmux_platform::PressureLevel) -> darkmux_platform::MemoryPressure {
    darkmux_platform::MemoryPressure { level: Some(level), swap_used_bytes: Some(24 * GIB), swap_free_bytes: Some(GIB), compressor_pct: Some(40), compressor_segments_pct: Some(40) }
}

impl Machine for FakeMachine {
    fn reclaimable(&self) -> Option<u64> {
        *self.reclaimable.borrow()
    }
    fn footprint(&self, _pid: u32) -> Option<u64> {
        None
    }
    fn lmstudio_residents(&self) -> Vec<String> {
        *self.listed.borrow_mut() += 1;
        self.lms.borrow().clone()
    }
    fn lmstudio_unload(&self, identifier: &str) -> anyhow::Result<()> {
        self.lms.borrow_mut().retain(|m| m != identifier);
        self.unloaded.borrow_mut().push(identifier.to_string());
        let mut r = self.reclaimable.borrow_mut();
        *r = r.map(|b| b + self.frees_per_unload);
        Ok(())
    }
    fn leased(&self, _own: &LeaseGuard) -> Vec<String> {
        self.leased.clone()
    }
    fn capacity(&self) -> Option<u64> {
        self.capacity
    }
    fn utility(&self) -> Option<String> {
        self.utility.clone()
    }
    fn pressure(&self) -> Option<darkmux_platform::MemoryPressure> {
        *self.pressure_reads.borrow_mut() += 1;
        let mut readings = self.pressure.borrow_mut();
        if readings.len() > 1 {
            Some(readings.remove(0))
        } else {
            readings.first().copied()
        }
    }
    fn pressure_gate(&self) -> darkmux_types::config::PressureGate {
        self.gate.unwrap_or(darkmux_types::config::PressureGate::Warning)
    }
}

struct Rig {
    dir: tempfile::TempDir,
    dirs: Dirs,
    /// `DARKMUX_HOME` before the rig pointed it at `dir` (leases land there,
    /// never in the operator's real home).
    prev_home: Option<String>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        unsafe {
            match self.prev_home.take() {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
        // A failed assertion must leave no stand-in server up: kill each
        // running one's whole group (it leads one), then the pid itself.
        for rec in engine_record::list_in(&self.dirs.records).0 {
            if rec.state_now() == ServerState::Running {
                use darkmux_types::child_registry::{kill_group, kill_pid, SIGKILL};
                let _ = kill_group(rec.pid, SIGKILL).or_else(|_| kill_pid(rec.pid, SIGKILL));
            }
        }
    }
}

fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let dirs = Dirs { records: dir.path().join("run"), logs: dir.path().join("logs") };
    let prev_home = std::env::var("DARKMUX_HOME").ok();
    unsafe { std::env::set_var("DARKMUX_HOME", dir.path().join("home")) };
    Rig { dir, dirs, prev_home }
}

fn real_sleep(span: Duration) -> u64 {
    std::thread::sleep(span);
    span.as_millis() as u64
}

fn never_stopped() -> Option<String> {
    None
}

/// A dispatch with no timeout whose run is never stopped, on the real clock.
fn unhurried() -> Patience<'static> {
    Patience::new(&real_sleep, &never_stopped, None)
}

/// [`prepare_with`] for an [`unhurried`] dispatch, its refusal as the error.
fn prepare_in(
    target: &crate::target::Target,
    dirs: &Dirs,
    engine: &dyn ServerEngine,
    bounds: server::Bounds,
    machine: &dyn Machine,
    note: &mut dyn FnMut(Note, DispatchModelPayload),
) -> Result<EngineReady, EngineRefusal> {
    prepare_with(target, dirs, engine, bounds, machine, &unhurried(), note).map_err(|e| match e {
        NotResident::Refused(refusal) => refusal,
        NotResident::Stopped(why) => panic!("no stop was given: {why}"),
    })
}

/// What starts still paging in reserve, every footprint unread (so each
/// server's whole need).
fn reserved_now() -> u64 {
    reserved_with(&|_| None)
}

/// What they reserve, each server's footprint as `footprint` reads it.
fn reserved_with(footprint: &dyn Fn(u32) -> Option<u64>) -> u64 {
    residency_reservation::reserved(&residency_reservation::Servers { alive: &server::process_alive, footprint })
}

fn quick() -> server::Bounds {
    server::Bounds { start: Duration::from_secs(20), stop_grace: Duration::from_secs(2), poll: Duration::from_millis(50) }
}

const GIB: u64 = 1 << 30;

#[test]
#[serial_test::serial]
fn a_dispatch_starts_the_server_once_and_reuses_it_after() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 2.0).to_string_lossy().into_owned());
    let machine = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), ..Default::default() };
    let t = target("TensorFold/m", free_port());
    let mut notes = Vec::new();
    let ready = prepare_in(&t, &r.dirs, &tf, quick(), &machine, &mut |n, p| notes.push((n, p))).unwrap();
    assert!(ready.started);
    assert_eq!(*machine.listed.borrow(), 0, "with room already, LM Studio is never asked");
    let kinds: Vec<Note> = notes.iter().map(|(n, _)| *n).collect();
    assert_eq!(kinds.first(), Some(&Note::Start));
    assert_eq!(kinds.last(), Some(&Note::Ready));
    assert_eq!(notes[0].1.endpoint, "tf");
    assert_eq!(notes[0].1.model, "TensorFold/m");
    assert!(notes.last().unwrap().1.elapsed_ms.is_some());
    drop(ready);
    let mut again = Vec::new();
    let reused = prepare_in(&t, &r.dirs, &tf, quick(), &machine, &mut |n, p| again.push((n, p))).unwrap();
    assert!(!reused.started, "the same command is reused");
    assert!(again.is_empty(), "a resident model writes no model record: {again:?}");
}

/// Listed before the locks, so a slow folder holds up no other start; what changes in the wait is still seen. Why: #1257.
#[test]
#[serial_test::serial]
fn files_changed_while_a_start_waits_for_its_lock_are_not_recorded_as_loaded() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 2.0).to_string_lossy().into_owned());
    let machine = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), ..Default::default() };
    let config = r.dir.path().join("model").join("config.json");
    std::fs::create_dir(config.parent().unwrap()).unwrap();
    std::fs::write(&config, "{}").unwrap();
    let loaded_after = |in_the_wait: &dyn Fn()| {
        let held = RefCell::new(server::try_endpoint_lock(&r.dirs, "tf").unwrap());
        assert!(held.borrow().is_some());
        let sleep = |span: Duration| {
            in_the_wait();
            held.borrow_mut().take();
            real_sleep(span)
        };
        let t = target(config.parent().unwrap().to_str().unwrap(), free_port());
        let ready = prepare_with(&t, &r.dirs, &tf, quick(), &machine, &Patience::new(&sleep, &never_stopped, None), &mut |_, _| {});
        let ready = ready.unwrap_or_else(|_| panic!("started"));
        assert!(ready.started && held.borrow().is_none());
        assert_eq!(server::running(&r.dirs, "tf").as_ref(), Some(&ready.record), "what a later dispatch reads");
        ready.record.model_files.clone()
    };
    let before = darkmux_profiles::engine::model_folder::list(config.parent().unwrap());
    assert!(before.is_some());
    assert_eq!(loaded_after(&|| {}), before);
    assert_eq!(loaded_after(&|| std::fs::write(&config, "{ }").unwrap()), None);
}

#[test]
#[serial_test::serial]
fn an_unverified_release_is_engine_unavailable() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.3.0", 2.0).to_string_lossy().into_owned());
    let machine = FakeMachine::default();
    let err = prepare_in(&target("TensorFold/m", free_port()), &r.dirs, &tf, quick(), &machine, &mut |_, _| {})
        .err()
        .expect("refused");
    assert_eq!(err.code, "engine_unavailable");
    assert!(err.message.contains("1.3.0"), "{err}");
    assert_eq!(engine_record::list_in(&r.dirs.records).0.len(), 0);
}

#[test]
#[serial_test::serial]
fn room_is_made_from_darkmuxs_idle_residents_only() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 20.0).to_string_lossy().into_owned());
    let machine = FakeMachine {
        reclaimable: RefCell::new(Some(8 * GIB)),
        frees_per_unload: 8 * GIB,
        lms: RefCell::new(vec!["darkmux:held".into(), "darkmux:a".into(), "darkmux:b".into()]),
        leased: vec!["darkmux:held".into()],
        ..Default::default()
    };
    let mut notes = Vec::new();
    let ready = prepare_in(&target("TensorFold/m", free_port()), &r.dirs, &tf, quick(), &machine, &mut |n, p| notes.push((n, p)))
        .unwrap();
    assert!(ready.started);
    let unloaded = machine.unloaded.borrow().clone();
    assert_eq!(unloaded.len(), 2, "two 8 GiB unloads take 8 GiB free past the 20 GiB floor: {unloaded:?}");
    assert!(!unloaded.contains(&"darkmux:held".to_string()), "a held resident is never evicted");
    let start = &notes.iter().find(|(n, _)| *n == Note::Start).unwrap().1;
    assert_eq!(start.evicted.len(), 2, "{start:?}");
}

#[test]
#[serial_test::serial]
fn nothing_left_to_free_is_busy_or_memory_in_use_and_only_a_model_larger_than_the_machine_wont_fit() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 100.0).to_string_lossy().into_owned());
    let held = FakeMachine {
        reclaimable: RefCell::new(Some(8 * GIB)),
        lms: RefCell::new(vec!["darkmux:held".into()]),
        leased: vec!["darkmux:held".into()],
        ..Default::default()
    };
    let err = prepare_in(&target("TensorFold/m", free_port()), &r.dirs, &tf, quick(), &held, &mut |_, _| {})
        .err()
        .expect("refused");
    assert_eq!(err.code, "busy");
    assert!(err.message.contains("darkmux:held"), "{err}");
    // (#3510) Programs darkmux did not start hold the memory on a machine
    // the model fits: retryable, never `wont_fit`.
    let alone = FakeMachine { reclaimable: RefCell::new(Some(8 * GIB)), capacity: Some(128 * GIB), ..Default::default() };
    let err = prepare_in(&target("TensorFold/m", free_port()), &r.dirs, &tf, quick(), &alone, &mut |_, _| {})
        .err()
        .expect("refused");
    assert_eq!(err.code, "memory_in_use", "{err}");
    assert!(err.message.contains("100.0 GiB") && err.message.contains("did not start"), "{err}");
    // Only a model larger than the whole machine is `wont_fit`, and that is
    // decided before free memory is read: unread, it still says so.
    let small = FakeMachine { capacity: Some(64 * GIB), ..Default::default() };
    let err = prepare_in(&target("TensorFold/m", free_port()), &r.dirs, &tf, quick(), &small, &mut |_, _| {})
        .err()
        .expect("refused");
    assert_eq!(err.code, "wont_fit", "{err}");
    assert!(err.message.contains("64.0 GiB in all"), "{err}");
}

#[test]
#[serial_test::serial]
fn a_missing_memory_figure_refuses_rather_than_starting_blind() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 2.0).to_string_lossy().into_owned());
    let unread = FakeMachine { capacity: Some(128 * GIB), ..Default::default() };
    let err = prepare_in(&target("TensorFold/m", free_port()), &r.dirs, &tf, quick(), &unread, &mut |_, _| {})
        .err()
        .expect("refused");
    assert_eq!(err.code, "model_start_failed", "{err}");
    assert!(err.message.contains("free memory"), "{err}");
    let rec = fake_rec(r.dir.path(), "0.1.0");
    let bare = r.dir.path().join("share/rec/models/bb22");
    std::fs::create_dir_all(&bare).unwrap();
    std::fs::write(bare.join("flint-bare.json"), "{}").unwrap();
    let roomy = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), ..Default::default() };
    let err = prepare_in(&flint_target("flint-bare", free_port()), &r.dirs, &rec, quick(), &roomy, &mut |_, _| {})
        .err()
        .expect("refused");
    assert_eq!(err.code, "model_start_failed", "{err}");
    assert!(err.message.contains("no memory figure"), "{err}");
    assert!(engine_record::list_in(&r.dirs.records).0.is_empty(), "nothing started");
}

#[test]
#[serial_test::serial]
fn a_refusal_code_survives_the_error_chain() {
    let e: anyhow::Error = refuse(ClientCode::Busy, "x").into();
    let e = e.context("darkmux dispatch: making the model resident");
    assert_eq!(refusal_code(&e), Some("busy"));
    assert_eq!(refusal_code(&anyhow::anyhow!("other")), None);
}

#[test]
#[serial_test::serial]
fn a_resident_model_evicts_nothing_even_when_memory_is_short() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 20.0).to_string_lossy().into_owned());
    let t = target("TensorFold/m", free_port());
    let roomy = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), ..Default::default() };
    drop(prepare_in(&t, &r.dirs, &tf, quick(), &roomy, &mut |_, _| {}).unwrap());
    let short = FakeMachine {
        reclaimable: RefCell::new(Some(GIB)),
        frees_per_unload: 32 * GIB,
        lms: RefCell::new(vec!["darkmux:idle".into()]),
        ..Default::default()
    };
    let again = prepare_in(&t, &r.dirs, &tf, quick(), &short, &mut |_, _| {}).unwrap();
    assert!(!again.started);
    assert!(short.unloaded.borrow().is_empty(), "nothing evicted for a resident model: {:?}", short.unloaded.borrow());
}


#[test]
#[serial_test::serial]
fn a_held_server_on_the_same_endpoint_is_busy_never_replaced() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 2.0).to_string_lossy().into_owned());
    let port = free_port();
    let roomy = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), ..Default::default() };
    let a = prepare_in(&target("TensorFold/a", port), &r.dirs, &tf, quick(), &roomy, &mut |_, _| {}).unwrap();
    let held = FakeMachine {
        reclaimable: RefCell::new(Some(64 * GIB)),
        leased: vec!["darkmux:TensorFold/a".into()],
        ..Default::default()
    };
    let err = prepare_in(&target("TensorFold/b", port), &r.dirs, &tf, quick(), &held, &mut |_, _| {})
        .err()
        .expect("refused");
    assert_eq!(err.code, "busy");
    assert!(err.message.contains("TensorFold/a"), "{err}");
    assert!(server::alive(&a.record), "the held server is untouched");
}

#[test]
#[serial_test::serial]
fn an_idle_server_elsewhere_is_evicted_and_a_held_one_is_not() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 20.0).to_string_lossy().into_owned());
    let roomy = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), ..Default::default() };
    let mut other = target("TensorFold/o", free_port());
    other.endpoint.source = darkmux_types::endpoint::EndpointSource::Named("other".into());
    let o = prepare_in(&other, &r.dirs, &tf, quick(), &roomy, &mut |_, _| {}).unwrap();
    let o_rec = o.record.clone();
    drop(o);
    let held = FakeMachine {
        reclaimable: RefCell::new(Some(GIB)),
        leased: vec!["darkmux:TensorFold/o".into()],
        ..Default::default()
    };
    let err = prepare_in(&target("TensorFold/m", free_port()), &r.dirs, &tf, quick(), &held, &mut |_, _| {})
        .err()
        .expect("refused");
    assert_eq!(err.code, "busy", "{err}");
    assert!(server::alive(&o_rec), "a held server elsewhere is never evicted");
    // Idle now: the same need evicts it, and the start record names it.
    struct Frees<'a>(&'a FakeMachine, &'a EngineRecord);
    impl Machine for Frees<'_> {
        fn reclaimable(&self) -> Option<u64> {
            Some(if server::alive(self.1) { GIB } else { 64 * GIB })
        }
        fn footprint(&self, _pid: u32) -> Option<u64> {
            None
        }
        fn lmstudio_residents(&self) -> Vec<String> {
            self.0.lmstudio_residents()
        }
        fn lmstudio_unload(&self, id: &str) -> anyhow::Result<()> {
            self.0.lmstudio_unload(id)
        }
        fn leased(&self, own: &LeaseGuard) -> Vec<String> {
            let _ = own;
            Vec::new()
        }
        fn capacity(&self) -> Option<u64> {
            None
        }
    }
    let idle = FakeMachine::default();
    let mut notes = Vec::new();
    let ready = prepare_in(&target("TensorFold/m", free_port()), &r.dirs, &tf, quick(), &Frees(&idle, &o_rec), &mut |n, p| {
        notes.push((n, p))
    })
    .unwrap();
    assert!(ready.started);
    assert!(!server::alive(&o_rec), "the idle server elsewhere was evicted");
    let start = &notes.iter().find(|(n, _)| *n == Note::Start).unwrap().1;
    assert_eq!(start.evicted, ["TensorFold/o (other)"]);
}

#[test]
#[serial_test::serial]
fn a_model_larger_than_the_machine_is_wont_fit_and_evicts_nothing() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 200.0).to_string_lossy().into_owned());
    let machine = FakeMachine {
        reclaimable: RefCell::new(Some(8 * GIB)),
        lms: RefCell::new(vec!["darkmux:idle".into(), "darkmux:held".into()]),
        leased: vec!["darkmux:held".into()],
        capacity: Some(128 * GIB),
        ..Default::default()
    };
    let err = prepare_in(&target("TensorFold/m", free_port()), &r.dirs, &tf, quick(), &machine, &mut |_, _| {})
        .err()
        .expect("refused");
    assert_eq!(err.code, "wont_fit", "{err}");
    assert!(machine.unloaded.borrow().is_empty(), "nothing evicted for a model that cannot fit");
}

#[test]
#[serial_test::serial]
fn the_dispatch_holds_a_lease_on_its_model_while_it_runs() {
    let r = rig();
    let home = tempfile::tempdir().unwrap();
    let prev = std::env::var("DARKMUX_HOME").ok();
    unsafe { std::env::set_var("DARKMUX_HOME", home.path()) };
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 2.0).to_string_lossy().into_owned());
    let roomy = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), ..Default::default() };
    let ready = prepare_in(&target("TensorFold/m", free_port()), &r.dirs, &tf, quick(), &roomy, &mut |_, _| {}).unwrap();
    let sibling = LeaseGuard::acquire();
    let seen_while_running = sibling.all_live_leased_models();
    drop(ready);
    let seen_after = sibling.all_live_leased_models();
    unsafe {
        match prev {
            Some(v) => std::env::set_var("DARKMUX_HOME", v),
            None => std::env::remove_var("DARKMUX_HOME"),
        }
    }
    assert!(seen_while_running.contains(&"darkmux:TensorFold/m".to_string()), "{seen_while_running:?}");
    assert!(!seen_after.contains(&"darkmux:TensorFold/m".to_string()), "released when the dispatch ends");
}

#[test]
#[serial_test::serial]
fn this_machine_counts_a_sibling_dispatch_in_the_same_process() {
    let home = tempfile::tempdir().unwrap();
    let prev = std::env::var("DARKMUX_HOME").ok();
    unsafe { std::env::set_var("DARKMUX_HOME", home.path()) };
    let sibling = LeaseGuard::acquire();
    sibling.write(&["darkmux:sibling".to_string()]).unwrap();
    let own = LeaseGuard::acquire();
    let leased = ThisMachine { profiles_file: None }.leased(&own);
    drop(sibling);
    unsafe {
        match prev {
            Some(v) => std::env::set_var("DARKMUX_HOME", v),
            None => std::env::remove_var("DARKMUX_HOME"),
        }
    }
    assert!(leased.contains(&"darkmux:sibling".to_string()), "{leased:?}");
}


/// Written once per content: macOS assesses each freshly written executable (~0.1 s, machine-wide),
/// so tests link here and the link's `$0` says where its state is.
pub(crate) fn stable_script(name: &str, content: &str) -> PathBuf {
    use std::hash::{Hash, Hasher};
    use std::os::unix::fs::PermissionsExt;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    content.hash(&mut h);
    let dir = std::env::temp_dir().join("darkmux-test-stand-ins");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{:016x}-{name}", h.finish()));
    if !path.exists() {
        let tmp = dir.join(format!(".{name}.{}", std::process::id()));
        std::fs::write(&tmp, content).unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::rename(&tmp, &path).unwrap();
    }
    path
}

/// Answers `GET /v1/models` with `flint` and records each `POST` body in `$REQUESTS`; its wrapper `exec`s
/// Python, as rec's does, so the spawned pid is the server.
pub(crate) const REC_MLX_PY: &str = r#"
import json, os, sys
from http.server import BaseHTTPRequestHandler, HTTPServer
a = sys.argv[2:]
assert a[:2] == ["serve", "flint"], a
port = int(a[a.index("--port") + 1])
requests = sys.argv[1]
class H(BaseHTTPRequestHandler):
    def reply(self, doc):
        body = json.dumps(doc).encode()
        self.send_response(200); self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body))); self.end_headers(); self.wfile.write(body)
    def do_GET(self):
        self.reply({"object": "list", "data": [{"id": "flint"}]})
    def do_POST(self):
        req = self.rfile.read(int(self.headers.get("Content-Length", "0")))
        open(requests, "ab").write(req + b"\n")
        open(requests + ".auth", "ab").write(self.headers.get("Authorization", "").encode() + b"\n")
        self.reply({"choices": [{"message": {"content": "ok"}}], "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}})
    def log_message(self, *args): pass
# HTTPServer's server_bind looks up the host's FQDN, which can stall for
# tens of seconds on a CI runner; bind without it.
class S(HTTPServer):
    def server_bind(self):
        import socketserver
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = "localhost", self.server_address[1]
S(("127.0.0.1", port), H).serve_forever()
"#;

/// A stand-in rec 0.1.0 install under `dir`; writing `dir/version` or `dir/status.json` changes what `rec` says.
pub(crate) fn fake_rec(dir: &std::path::Path, version: &str) -> darkmux_profiles::engine::flint::Rec {
    let data = dir.join("share").join("rec");
    let runtime = data.join("runtimes").join("0906aa");
    std::fs::create_dir_all(&runtime).unwrap();
    let py = stable_script("rec_mlx.py", REC_MLX_PY);
    let wrapper = stable_script(
        "rec-mlx",
        &format!(
            "#!/bin/sh\nhere=$(dirname \"$0\")\nexec python3 -u {} \"$here/../../../../requests.jsonl\" \"$@\"\n",
            py.display()
        ),
    );
    let link = runtime.join("rec-mlx");
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(&wrapper, &link).unwrap();
    let model = data.join("models").join("fdc852");
    std::fs::create_dir_all(&model).unwrap();
    std::fs::write(model.join("flint-int4.json"), "{}").unwrap();
    std::fs::write(model.join("model-00000.safetensors"), vec![0u8; 1024]).unwrap();
    std::fs::write(dir.join("version"), version).unwrap();
    let rec = stable_script(
        "rec",
        "#!/bin/sh\nhere=$(dirname \"$0\")\ncase \"$1\" in\n  --version) echo \"rec $(cat \"$here/version\")\" ;;\n  status) cat \"$here/status.json\" 2>/dev/null ;;\n  auth) echo 'placeholder-key-for-tests' ;;\nesac\n",
    );
    let bin = dir.join("rec");
    let _ = std::fs::remove_file(&bin);
    std::os::unix::fs::symlink(&rec, &bin).unwrap();
    darkmux_profiles::engine::flint::Rec::at(bin.to_string_lossy().into_owned(), Some(data))
}

fn flint_target(id: &str, port: u16) -> crate::target::Target {
    let mut reg: darkmux_types::ProfileRegistry = serde_json::from_value(serde_json::json!({
        "profiles": {"p": {"models": [{"id": id, "n_ctx": 8192, "endpoint": "fl"}]}},
        "endpoints": {"fl": {"managed": "flint", "port": port}}
    }))
    .unwrap();
    reg.materialize_endpoints();
    let profile = reg.profiles["p"].clone();
    let m = profile.models[0].clone();
    crate::target::target_for("p".into(), profile, m).unwrap()
}

#[test]
fn a_flint_model_asking_more_context_than_its_manifest_states_is_refused_before_a_start() {
    let dir = tempfile::tempdir().unwrap();
    let rec = fake_rec(dir.path(), "0.1.0");
    let manifest = dir.path().join("share/rec/models/fdc852/flint-int4.json");
    let target = flint_target("flint-int4", 11_590);
    let plan = |limit: u64| {
        std::fs::write(&manifest, format!(r#"{{"model_id":"flint-int4","max_context":{limit}}}"#)).unwrap();
        ServerEngine::plan(&rec, "fl", 11_590, &target.model)
    };
    let refusal = plan(4_096).expect_err("8192 is beyond the manifest's 4096");
    assert_eq!(refusal.code, ClientCode::ModelStartFailed.as_str());
    for part in ["`flint-int4` takes at most 4096", "n_ctx=8192", "`n_ctx` to 4096 or less"] {
        assert!(refusal.message.contains(part), "{part}: {}", refusal.message);
    }
    let spec = plan(8_192).expect("a revision that takes 8192 plans at 8192");
    assert_eq!(spec.n_ctx, 8_192);
}

#[test]
#[serial_test::serial]
fn a_flint_dispatch_starts_recs_server_once_and_reuses_it() {
    let r = rig();
    let rec = fake_rec(r.dir.path(), "0.1.0");
    let roomy = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), ..Default::default() };
    let t = flint_target("flint-int4", free_port());
    let mut notes = Vec::new();
    let ready = prepare_in(&t, &r.dirs, &rec, quick(), &roomy, &mut |n, p| notes.push((n, p))).unwrap();
    assert!(ready.started);
    assert!(ready.record.argv[0].ends_with("runtimes/0906aa/rec-mlx"), "{:?}", ready.record.argv);
    assert_eq!(&ready.record.argv[1..3], ["serve", "flint"]);
    assert_eq!((ready.record.engine.as_str(), ready.record.model.as_str()), ("flint", "flint-int4"));
    assert_eq!(notes.first().map(|(n, p)| (*n, p.engine.as_str())), Some((Note::Start, "flint")));
    let sibling = LeaseGuard::acquire();
    assert!(sibling.all_live_leased_models().contains(&"flint".to_string()), "the lease names the served model `flint`");
    drop(ready);
    let again = prepare_in(&t, &r.dirs, &rec, quick(), &roomy, &mut |_, _| {}).unwrap();
    assert!(!again.started, "the same command is reused");
}

#[test]
#[serial_test::serial]
fn recs_own_server_running_refuses_the_dispatch_naming_rec_stop() {
    let r = rig();
    let rec = fake_rec(r.dir.path(), "0.1.0");
    std::fs::write(r.dir.path().join("status.json"), r#"{"ready":true,"endpoint":"http://127.0.0.1:11500/v1"}"#).unwrap();
    let machine = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), ..Default::default() };
    let err = prepare_in(&flint_target("flint-int4", free_port()), &r.dirs, &rec, quick(), &machine, &mut |_, _| {})
        .err()
        .expect("refused");
    assert_eq!(err.code, "engine_in_use");
    assert!(err.message.contains("rec stop") && err.message.contains("127.0.0.1:11500"), "{err}");
    assert!(engine_record::list_in(&r.dirs.records).0.is_empty(), "nothing started");
}

/// `rec status` for rec's own server, ready, serving `revision` at `context`.
fn recs_status(dir: &std::path::Path, revision: &str, context: u32) {
    std::fs::write(
        dir.join("status.json"),
        format!(r#"{{"ready":true,"endpoint":"http://127.0.0.1:11500/v1","revision":"{revision}","context":{context}}}"#),
    )
    .unwrap();
}

#[test]
#[serial_test::serial]
fn recs_own_server_serving_the_model_is_reused_starting_and_leasing_nothing() {
    let r = rig();
    let rec = fake_rec(r.dir.path(), "0.1.0");
    recs_status(r.dir.path(), "flint-int4", 262_144);
    let t = flint_target("flint-int4", free_port());
    let own = decide_own_with(&t, &r.dirs, &rec, false);
    let OwnRoute::Reuse(server) = &own else { panic!("rec's own server is reused: {own:?}") };
    assert_eq!(server.chat_url, "http://127.0.0.1:11500/v1/chat/completions");
    assert_eq!(own.auth(vec![]), [("Authorization".to_string(), "Bearer placeholder-key-for-tests".to_string())]);
    assert!(!format!("{own:?}").contains("placeholder-key-for-tests"), "the key never prints: {own:?}");
    let mut notes = Vec::new();
    let (session, execution) = (crate::test_session("n"), darkmux_types::execution_id::ExecutionId::mint());
    let wait = BusyWait::configured(5, crate::budget::BudgetCaller {
        session: &session,
        execution: &execution,
        role_id: None,
        model: None,
        phase_id: None,
        profiles_file: None,
    });
    let ready = prepare(&t, &own, &wait, &mut |n, p| notes.push((n, p))).expect("nothing to make resident");
    assert!(ready.is_none(), "no server of darkmux's");
    assert!(notes.is_empty(), "no `dispatch.model.*` record: {notes:?}");
    assert!(engine_record::list_in(&r.dirs.records).0.is_empty(), "nothing started");
    let sibling = LeaseGuard::acquire();
    assert!(!sibling.all_live_leased_models().contains(&"flint".to_string()), "no lease on rec's server");
}

#[test]
#[serial_test::serial]
fn recs_own_server_that_does_not_serve_the_model_or_a_lab_run_is_refused() {
    let r = rig();
    let rec = fake_rec(r.dir.path(), "0.1.0");
    let refused = |t: &crate::target::Target, lab: bool, says: &str| match decide_own_with(t, &r.dirs, &rec, lab) {
        OwnRoute::Refused(err) => {
            assert_eq!(err.code, "engine_in_use", "{err}");
            assert!(err.message.contains(says) && err.message.contains("rec stop"), "{err}");
        }
        other => panic!("{says}: {other:?}"),
    };
    let t = flint_target("flint-int4", free_port());
    recs_status(r.dir.path(), "flint-int8", 262_144);
    refused(&t, false, "`flint-int8`, not `flint-int4`");
    recs_status(r.dir.path(), "flint-int4", 4096);
    refused(&t, false, "4096");
    recs_status(r.dir.path(), "flint-int4", 262_144);
    let mut flagged = flint_target("flint-int4", free_port());
    flagged.model.engine_args = vec!["--enforce-tool-schemas".into()];
    refused(&flagged, false, "--enforce-tool-schemas");
    refused(&t, true, "a lab run never uses a server darkmux did not start");
    assert!(engine_record::list_in(&r.dirs.records).0.is_empty(), "nothing started");
}

#[test]
#[serial_test::serial]
fn decide_own_reuses_for_a_dispatch_and_refuses_for_a_lab_run() {
    let r = rig();
    let _rec = fake_rec(r.dir.path(), "0.1.0");
    recs_status(r.dir.path(), "flint-int4", 262_144);
    let keys = ["DARKMUX_FLINT_BIN", "XDG_DATA_HOME", "DARKMUX_HOME"];
    let saved: Vec<(&str, Option<String>)> = keys.iter().map(|k| (*k, std::env::var(k).ok())).collect();
    unsafe {
        std::env::set_var("DARKMUX_FLINT_BIN", r.dir.path().join("rec"));
        std::env::set_var("XDG_DATA_HOME", r.dir.path().join("share"));
        std::env::set_var("DARKMUX_HOME", r.dir.path().join("home"));
    }
    let t = flint_target("flint-int4", free_port());
    let lab = darkmux_types::session_id::SessionId::adhoc(darkmux_types::session_id::RunId::lab("r").unwrap(), "coder", "n");
    let mission = crate::mission_test_session("m-3574", "n");
    let (for_lab, for_mission) = (decide_own(&t, &lab), decide_own(&t, &mission));
    let tensorfold = decide_own(&target("TensorFold/m", free_port()), &mission);
    unsafe {
        for (k, v) in &saved {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }
    assert!(matches!(for_mission, OwnRoute::Reuse(_)), "{for_mission:?}");
    match for_lab {
        OwnRoute::Refused(err) => assert!(err.message.contains("a lab run never uses"), "{err}"),
        other => panic!("{other:?}"),
    }
    assert!(matches!(tensorfold, OwnRoute::Free), "{tensorfold:?}");
}

#[test]
#[serial_test::serial]
fn decide_own_refuses_when_recs_key_cannot_be_read() {
    use std::os::unix::fs::PermissionsExt;
    let r = rig();
    let _ = fake_rec(r.dir.path(), "0.1.0");
    recs_status(r.dir.path(), "flint-int4", 262_144);
    let bin = r.dir.path().join("rec-no-key");
    let here = r.dir.path().display();
    std::fs::write(
        &bin,
        format!("#!/bin/sh\ncase \"$1\" in\n  --version) echo 'rec 0.1.0' ;;\n  status) cat '{here}/status.json' ;;\n  auth) echo 'printed-on-failure'; exit 1 ;;\nesac\n"),
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let rec = darkmux_profiles::engine::flint::Rec::at(bin.to_string_lossy().into_owned(), Some(r.dir.path().join("share").join("rec")));
    match decide_own_with(&flint_target("flint-int4", free_port()), &r.dirs, &rec, false) {
        OwnRoute::Refused(err) => {
            assert_eq!(err.code, "engine_unavailable", "{err}");
            assert!(err.message.contains("auth token") && !err.message.contains("printed-on-failure"), "{err}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
#[serial_test::serial]
fn recs_own_server_coming_up_after_the_decision_is_refused_to_dispatch_again() {
    let r = rig();
    let rec = fake_rec(r.dir.path(), "0.1.0");
    let machine = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), ..Default::default() };
    let t = flint_target("flint-int4", free_port());
    assert!(matches!(decide_own_with(&t, &r.dirs, &rec, false), OwnRoute::Free));
    recs_status(r.dir.path(), "flint-int4", 262_144);
    let err = prepare_in(&t, &r.dirs, &rec, quick(), &machine, &mut |_, _| {}).err().expect("refused");
    assert_eq!(err.code, "engine_in_use", "{err}");
    assert!(err.message.contains("Dispatch again"), "{err}");
}

#[test]
fn a_reused_recs_server_is_where_the_request_and_its_label_go() {
    let own = OwnRoute::Reuse(RecsOwnServer::new("http://127.0.0.1:11500/v1/chat/completions".into(), "k".into()));
    let t = flint_target("flint-int4", 8092);
    let routed = own.routed(&t);
    assert_eq!(routed.chat_url, "http://127.0.0.1:11500/v1/chat/completions");
    assert!(routed.route_label().unwrap().contains("127.0.0.1:11500"), "{:?}", routed.route_label());
    assert_eq!(own.auth(vec![]), [("Authorization".to_string(), "Bearer k".to_string())]);
    let mine = OwnRoute::Free.routed(&t);
    assert_eq!(mine.chat_url, "http://127.0.0.1:8092/v1/chat/completions");
    assert!(mine.route_label().unwrap().contains("127.0.0.1:8092"), "{:?}", mine.route_label());
    let theirs = vec![("api-key".to_string(), "x".to_string())];
    assert_eq!(OwnRoute::Free.auth(theirs.clone()), theirs);
}

#[test]
#[serial_test::serial]
fn rec_status_naming_darkmuxs_own_server_is_not_a_refusal() {
    let r = rig();
    let rec = fake_rec(r.dir.path(), "0.1.0");
    let port = free_port();
    let roomy = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), ..Default::default() };
    drop(prepare_in(&flint_target("flint-int4", port), &r.dirs, &rec, quick(), &roomy, &mut |_, _| {}).unwrap());
    std::fs::write(r.dir.path().join("status.json"), format!(r#"{{"ready":true,"endpoint":"http://127.0.0.1:{port}/v1"}}"#)).unwrap();
    let again = prepare_in(&flint_target("flint-int4", port), &r.dirs, &rec, quick(), &roomy, &mut |_, _| {}).unwrap();
    assert!(!again.started);
}

#[test]
#[serial_test::serial]
fn an_unverified_rec_or_a_missing_revision_is_engine_unavailable() {
    let r = rig();
    let machine = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), ..Default::default() };
    let newer = fake_rec(r.dir.path(), "0.2.0");
    let err = prepare_in(&flint_target("flint-int4", free_port()), &r.dirs, &newer, quick(), &machine, &mut |_, _| {})
        .err()
        .expect("refused");
    assert_eq!(err.code, "engine_unavailable");
    assert!(err.message.contains("rec 0.2.0") && err.message.contains("0.1.0"), "{err}");
    let rec = fake_rec(r.dir.path(), "0.1.0");
    let err = prepare_in(&flint_target("flint-int8", free_port()), &r.dirs, &rec, quick(), &machine, &mut |_, _| {})
        .err()
        .expect("refused");
    assert_eq!(err.code, "engine_unavailable");
    assert!(err.message.contains("flint-int8.json") && err.message.contains("rec pull"), "{err}");
    assert!(engine_record::list_in(&r.dirs.records).0.is_empty(), "nothing started");
}

#[test]
#[serial_test::serial]
fn a_held_flint_server_is_busy_never_replaced() {
    let r = rig();
    let rec = fake_rec(r.dir.path(), "0.1.0");
    let model = r.dir.path().join("share/rec/models/aa11");
    std::fs::create_dir_all(&model).unwrap();
    std::fs::write(model.join("flint-int8.json"), "{}").unwrap();
    let port = free_port();
    let roomy = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), ..Default::default() };
    let a = prepare_in(&flint_target("flint-int4", port), &r.dirs, &rec, quick(), &roomy, &mut |_, _| {}).unwrap();
    let held = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), leased: vec!["flint".into()], ..Default::default() };
    let err = prepare_in(&flint_target("flint-int8", port), &r.dirs, &rec, quick(), &held, &mut |_, _| {})
        .err()
        .expect("refused");
    assert_eq!(err.code, "busy", "{err}");
    assert!(server::alive(&a.record), "the held server is untouched");
}

#[test]
#[serial_test::serial]
fn rec_status_naming_another_port_than_darkmuxs_server_is_refused() {
    let r = rig();
    let rec = fake_rec(r.dir.path(), "0.1.0");
    let port = free_port();
    let roomy = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), ..Default::default() };
    drop(prepare_in(&flint_target("flint-int4", port), &r.dirs, &rec, quick(), &roomy, &mut |_, _| {}).unwrap());
    std::fs::write(r.dir.path().join("status.json"), r#"{"ready":true,"endpoint":"http://127.0.0.1:11500/v1"}"#).unwrap();
    let err = prepare_in(&flint_target("flint-int4", port), &r.dirs, &rec, quick(), &roomy, &mut |_, _| {})
        .err()
        .expect("refused");
    assert_eq!(err.code, "engine_in_use", "{err}");
}

#[test]
#[serial_test::serial]
fn rec_status_naming_darkmuxs_port_held_by_a_foreign_listener_is_refused() {
    let r = rig();
    let rec = fake_rec(r.dir.path(), "0.1.0");
    // darkmux's "server": alive, leading its own group, never listening.
    let mut ours = std::process::Command::new("sleep");
    ours.arg("30");
    std::os::unix::process::CommandExt::process_group(&mut ours, 0);
    let mut ours = ours.spawn().unwrap();
    // The listener: something darkmux did not start.
    let foreign = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = foreign.local_addr().unwrap().port();
    let stamp = (0..50).find_map(|_| {
        std::thread::sleep(Duration::from_millis(10));
        darkmux_platform::current().process_start_stamp(ours.id())
    });
    let record = EngineRecord {
        schema: darkmux_types::engine_record::ENGINE_RECORD_SCHEMA,
        endpoint: "fl".into(),
        engine: "flint".into(),
        model: "flint-int4".into(),
        n_ctx: 8192,
        port,
        pid: ours.id(),
        start_stamp: stamp.expect("a start stamp"),
        owner_pid: std::process::id(),
        argv: vec!["rec-mlx".into()],
        log: r.dirs.log_for("fl"),
        started_at_ms: 0,
        engine_version: "rec 0.1.0".into(),
        model_dir: None,
        model_files: None,
    };
    engine_record::write_in(&r.dirs.records, &record).unwrap();
    assert!(server::running(&r.dirs, "fl").is_some(), "the fixture holds: darkmux's record is live");
    std::fs::write(r.dir.path().join("status.json"), format!(r#"{{"ready":true,"endpoint":"http://127.0.0.1:{port}/v1"}}"#)).unwrap();
    let machine = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), ..Default::default() };
    let result = prepare_in(&flint_target("flint-int4", port), &r.dirs, &rec, quick(), &machine, &mut |_, _| {});
    let _ = ours.kill();
    let _ = ours.wait();
    drop(foreign);
    assert_eq!(result.err().map(|e| e.code), Some("engine_in_use"));
}

#[test]
#[serial_test::serial]
fn rec_status_ready_false_is_recs_server_only_while_its_port_is_bound() {
    let r = rig();
    let rec = fake_rec(r.dir.path(), "0.1.0");
    let machine = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), ..Default::default() };
    let bound = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let rec_port = bound.local_addr().unwrap().port();
    let status = format!(r#"{{"ready":false,"endpoint":"http://127.0.0.1:{rec_port}/v1"}}"#);
    std::fs::write(r.dir.path().join("status.json"), &status).unwrap();
    let err = prepare_in(&flint_target("flint-int4", free_port()), &r.dirs, &rec, quick(), &machine, &mut |_, _| {})
        .err()
        .expect("refused");
    assert_eq!(err.code, "engine_in_use");
    assert!(engine_record::list_in(&r.dirs.records).0.is_empty(), "nothing started");
    drop(bound);
    let ready = prepare_in(&flint_target("flint-int4", free_port()), &r.dirs, &rec, quick(), &machine, &mut |_, _| {}).unwrap();
    assert!(ready.started, "a stopped rec (`ready: false`, nothing on its port) leaves the engine free");
}

#[test]
#[serial_test::serial]
fn a_tensorfold_serve_spec_failure_is_model_start_failed() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 2.0).to_string_lossy().into_owned());
    let mut t = target("TensorFold/m", free_port());
    t.model.n_ctx = None;
    let err = prepare_in(&t, &r.dirs, &tf, quick(), &FakeMachine::default(), &mut |_, _| {}).err().expect("refused");
    assert_eq!(err.code, "model_start_failed", "{err}");
}

#[test]
fn every_dispatch_refusal_code_is_a_client_code() {
    use darkmux_types::client_code::ClientCode;
    let src = |p: &str| std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(p)).unwrap();
    for file in ["src/engine_dispatch.rs", "src/lms_room.rs", "src/concurrent_dispatch.rs"] {
        let text = src(file);
        for (i, _) in text.match_indices("refuse(").chain(text.match_indices("wave_error(Some(")) {
            let rest = text[i..].split_once('(').unwrap().1.trim_start_matches("Some(").trim_start();
            assert!(!rest.starts_with('"'), "{file}: a code spelled by hand at byte {i}: {}", &text[i..i + 40]);
        }
    }
    assert!(!src("src/engine_dispatch.rs").contains("code: \""), "an EngineRefusal's code is spelled by ClientCode");
    let server = src("../darkmux-profiles/src/engine/server.rs");
    let code_fn = &server[server.find("pub fn client_code(&self)").expect("ServerError::client_code")..];
    let code_fn = &code_fn[..code_fn.find("\n    }\n").unwrap()];
    assert!(!code_fn.contains("=> \""), "ServerError's codes are ClientCode variants: {code_fn}");
    for code in [
        ClientCode::Busy,
        ClientCode::WontFit,
        ClientCode::MemoryInUse,
        ClientCode::ModelStartFailed,
        ClientCode::ModelStopFailed,
        ClientCode::PortInUse,
        ClientCode::EngineUnavailable,
        ClientCode::EngineInUse,
    ] {
        assert_eq!(refuse(code, "x").code, code.as_str());
        assert_eq!(ClientCode::of_dispatch(Some(code.as_str())), code, "{code:?} reads back as itself");
    }
}


/// Start `target`'s server on `engine` with no lease and no residency lock.
fn start_unlocked(engine: &dyn ServerEngine, target: &crate::target::Target, dirs: &Dirs) -> EngineRecord {
    let endpoint = target.endpoint.named_id().unwrap().to_string();
    let spec = engine.plan(&endpoint, target.endpoint.port.unwrap(), &target.model).unwrap();
    server::ensure(&spec, dirs, quick(), &|_| false, &mut |_| {}).unwrap().record().clone()
}

/// Run `b` once it has looked at the endpoint cold and waits for the residency lock, while `a` starts
/// another server there as a starter taking no residency lock would. Returns `a`'s record and `b`'s outcome.
fn interleave<T: Send + 'static>(a: impl FnOnce() -> EngineRecord, b: impl FnOnce() -> T + Send + 'static) -> (EngineRecord, T) {
    let lock = darkmux_types::residency_lock::acquire().unwrap();
    let b = std::thread::spawn(b);
    std::thread::sleep(Duration::from_millis(300));
    let started = a();
    drop(lock);
    (started, b.join().unwrap())
}

#[test]
#[serial_test::serial]
fn a_dispatch_racing_another_on_its_endpoint_never_replaces_the_server_the_other_holds() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 2.0).to_string_lossy().into_owned());
    let port = free_port();
    let (tf_b, dirs) = (tf.clone(), r.dirs.clone());
    let (a, b) = interleave(
        || start_unlocked(&tf, &target("TensorFold/a", port), &r.dirs),
        move || {
            let held = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), leased: vec!["darkmux:TensorFold/a".into()], ..Default::default() };
            prepare_in(&target("TensorFold/b", port), &dirs, &tf_b, quick(), &held, &mut |_, _| {}).map(|_| ()).map_err(|e| e.code)
        },
    );
    assert!(server::alive(&a), "A's server is untouched");
    assert_eq!(server::running(&r.dirs, "tf").map(|r| r.model), Some("TensorFold/a".to_string()), "A's model still serves");
    assert_eq!(b, Err("busy"));
}

#[test]
#[serial_test::serial]
fn a_flint_dispatch_racing_another_never_gets_the_other_answered_by_its_model() {
    let r = rig();
    let rec = fake_rec(r.dir.path(), "0.1.0");
    let int8 = r.dir.path().join("share/rec/models/aa11");
    std::fs::create_dir_all(&int8).unwrap();
    std::fs::write(int8.join("flint-int8.json"), "{}").unwrap();
    std::fs::write(int8.join("model-00000.safetensors"), vec![0u8; 1024]).unwrap();
    let port = free_port();
    let (rec_b, dirs) = (rec.clone(), r.dirs.clone());
    let (a, b) = interleave(
        || start_unlocked(&rec, &flint_target("flint-int4", port), &r.dirs),
        move || {
            let held = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), leased: vec!["flint".into()], ..Default::default() };
            prepare_in(&flint_target("flint-int8", port), &dirs, &rec_b, quick(), &held, &mut |_, _| {}).map(|_| ()).map_err(|e| e.code)
        },
    );
    assert!(server::alive(&a), "A's server is untouched");
    assert_eq!(server::running(&r.dirs, "fl").map(|r| r.model), Some("flint-int4".to_string()), "A's revision still serves");
    assert_eq!(b, Err("busy"));
}

/// Send `sig` (`STOP`, `CONT`) to `pid`.
fn signal(pid: u32, sig: &str) {
    let _ = std::process::Command::new("kill").args([&format!("-{sig}"), &pid.to_string()]).status();
}

#[test]
#[serial_test::serial]
fn a_held_server_that_answers_slowly_is_reused_never_killed() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 2.0).to_string_lossy().into_owned());
    let port = free_port();
    let roomy = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), ..Default::default() };
    let a = prepare_in(&target("TensorFold/a", port), &r.dirs, &tf, quick(), &roomy, &mut |_, _| {}).unwrap();
    signal(a.record.pid, "STOP");
    let held = FakeMachine {
        reclaimable: RefCell::new(Some(64 * GIB)),
        leased: vec!["darkmux:TensorFold/a".into()],
        ..Default::default()
    };
    let b = prepare_in(&target("TensorFold/a", port), &r.dirs, &tf, quick(), &held, &mut |_, _| {});
    signal(a.record.pid, "CONT");
    assert!(server::alive(&a.record), "the held server was not killed");
    let b = b.unwrap_or_else(|e| panic!("reused, not refused: {e}"));
    assert!(!b.started, "the held server is reused");
    assert_eq!(b.record.pid, a.record.pid);
}

/// Leases answer `first` on the first read, `then` after; memory and LM Studio are `inner`'s unless `reclaim` says otherwise.
struct LeasedLater<'a> {
    inner: FakeMachine,
    reclaim: Option<&'a dyn Fn() -> Option<u64>>,
    first: Vec<String>,
    then: Vec<String>,
    reads: RefCell<u32>,
}

impl Machine for LeasedLater<'_> {
    fn reclaimable(&self) -> Option<u64> {
        self.reclaim.map_or_else(|| self.inner.reclaimable(), |f| f())
    }
    fn footprint(&self, _pid: u32) -> Option<u64> {
        None
    }
    fn lmstudio_residents(&self) -> Vec<String> {
        self.inner.lmstudio_residents()
    }
    fn lmstudio_unload(&self, id: &str) -> anyhow::Result<()> {
        self.inner.lmstudio_unload(id)
    }
    fn leased(&self, _own: &LeaseGuard) -> Vec<String> {
        *self.reads.borrow_mut() += 1;
        if *self.reads.borrow() == 1 { self.first.clone() } else { self.then.clone() }
    }
    fn capacity(&self) -> Option<u64> {
        None
    }
}

#[test]
#[serial_test::serial]
fn a_load_that_becomes_held_mid_eviction_is_never_unloaded() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 20.0).to_string_lossy().into_owned());
    let machine = LeasedLater {
        inner: FakeMachine {
            reclaimable: RefCell::new(Some(8 * GIB)),
            frees_per_unload: 8 * GIB,
            lms: RefCell::new(vec!["darkmux:a".into(), "darkmux:b".into()]),
            ..Default::default()
        },
        reclaim: None,
        first: Vec::new(),
        then: vec!["darkmux:a".into()],
        reads: RefCell::new(0),
    };
    let result = prepare_in(&target("TensorFold/m", free_port()), &r.dirs, &tf, quick(), &machine, &mut |_, _| {});
    assert_eq!(*machine.inner.unloaded.borrow(), ["darkmux:b"], "only the load still idle was unloaded");
    let err = result.err().expect("refused");
    assert_eq!(err.code, "busy", "{err}");
    assert!(err.message.contains("darkmux:a"), "{err}");
}

#[test]
#[serial_test::serial]
fn an_idle_server_that_becomes_held_before_its_eviction_is_never_stopped() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 20.0).to_string_lossy().into_owned());
    let roomy = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), ..Default::default() };
    let mut other = target("TensorFold/o", free_port());
    other.endpoint.source = darkmux_types::endpoint::EndpointSource::Named("other".into());
    let o = prepare_in(&other, &r.dirs, &tf, quick(), &roomy, &mut |_, _| {}).unwrap();
    let o_rec = o.record.clone();
    drop(o);
    let frees = || Some(if server::alive(&o_rec) { GIB } else { 64 * GIB });
    let machine = LeasedLater {
        inner: FakeMachine::default(),
        reclaim: Some(&frees),
        first: Vec::new(),
        then: vec!["darkmux:TensorFold/o".into()],
        reads: RefCell::new(0),
    };
    let result = prepare_in(&target("TensorFold/m", free_port()), &r.dirs, &tf, quick(), &machine, &mut |_, _| {});
    assert!(server::alive(&o_rec), "the server held by then was not stopped");
    let err = result.err().expect("refused");
    assert_eq!(err.code, "busy", "{err}");
}

#[test]
#[serial_test::serial]
fn a_dispatch_refuses_engine_args_the_engine_does_not_take_before_starting() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 2.0).to_string_lossy().into_owned());
    let roomy = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), ..Default::default() };
    for (args, names) in [
        (&["--turbo"][..], "--turbo"),
        (&["--keep"][..], "--keep"),
        (&["--keep-warm"][..], "--keep-warm"),
        (&["--slide", "stray"][..], "--slide"),
    ] {
        let err = prepare_in(&target_with_args("TensorFold/m", free_port(), args), &r.dirs, &tf, quick(), &roomy, &mut |_, _| {})
            .err()
            .unwrap_or_else(|| panic!("{args:?}: refused"));
        assert_eq!(err.code, "model_start_failed", "{args:?}: {err}");
        assert!(err.message.contains(names) && err.message.contains("engine_args"), "{args:?}: {err}");
        assert!(engine_record::list_in(&r.dirs.records).0.is_empty(), "{args:?}: nothing started");
    }
    let ok = prepare_in(&target_with_args("TensorFold/m", free_port(), &["--keep-warm", "30"]), &r.dirs, &tf, quick(), &roomy, &mut |_, _| {});
    assert!(ok.is_ok_and(|ready| ready.started), "flags the engine takes start the server");
}

#[test]
#[serial_test::serial]
fn a_lease_that_cannot_be_written_refuses_the_dispatch() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 2.0).to_string_lossy().into_owned());
    // The lease directory's own name is a file, so the lease cannot be written.
    std::fs::create_dir_all(r.dir.path().join("home")).unwrap();
    std::fs::write(r.dir.path().join("home").join("residency"), "").unwrap();
    let roomy = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), ..Default::default() };
    let err = prepare_in(&target("TensorFold/m", free_port()), &r.dirs, &tf, quick(), &roomy, &mut |_, _| {})
        .err()
        .expect("refused");
    assert_eq!(err.code, "model_start_failed", "{err}");
    assert!(err.message.contains("lease"), "{err}");
    assert!(engine_record::list_in(&r.dirs.records).0.is_empty(), "nothing started");
}

#[test]
#[serial_test::serial]
fn a_reservation_that_cannot_be_written_refuses_the_dispatch() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 2.0).to_string_lossy().into_owned());
    // The reservations directory's own name is a file.
    std::fs::create_dir_all(r.dir.path().join("home").join("run")).unwrap();
    std::fs::write(r.dir.path().join("home").join("run").join("reservations"), "").unwrap();
    let roomy = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), ..Default::default() };
    let err = prepare_in(&target("TensorFold/m", free_port()), &r.dirs, &tf, quick(), &roomy, &mut |_, _| {})
        .err()
        .expect("refused");
    assert_eq!(err.code, "model_start_failed", "{err}");
    assert!(err.message.contains("could not record the memory `darkmux:TensorFold/m` is about to take"), "{err}");
    assert!(engine_record::list_in(&r.dirs.records).0.is_empty(), "nothing started");
    assert!(LeaseGuard::acquire().all_live_leased_models().is_empty(), "and its lease is withdrawn");
}



use crate::budget::tests::{solo_caller, FakeEnv};

fn wait_as(policy: BusyPolicy, bound_secs: Option<u64>) -> BusyWait<'static> {
    BusyWait { policy, bound: bound_secs.map(Duration::from_secs), caller: solo_caller() }
}

fn tf_base() -> DispatchModelPayload {
    DispatchModelPayload { engine: "tensorfold".into(), endpoint: "tf".into(), model: "TensorFold/b".into(), ..Default::default() }
}

/// An attempt that is `busy` for its first `n` tries, then succeeds; counts
/// every try.
fn busy_for(n: u32, tries: &std::cell::Cell<u32>) -> impl FnMut(&Patience<'_>, &mut dyn FnMut(Note, DispatchModelPayload)) -> Result<(), NotResident> + '_ {
    move |_, _| {
        tries.set(tries.get() + 1);
        if tries.get() <= n {
            Err(busy("endpoint `tf` is serving `TensorFold/a` for a running dispatch".into(), "retry when it finishes").into())
        } else {
            Ok(())
        }
    }
}

#[test]
fn under_refuse_a_busy_dispatch_is_answered_at_once() {
    let env = FakeEnv::new(Vec::new());
    let tries = std::cell::Cell::new(0);
    let mut notes = Vec::new();
    let err = wait_while_busy(&wait_as(BusyPolicy::Refuse, Some(600)), &env, &tf_base(), &mut busy_for(u32::MAX, &tries), &mut |n, _| notes.push(n))
        .unwrap_err();
    assert_eq!(err.code(), Some("busy"));
    assert!(err.message().contains("retry when it finishes"), "{}", err.message());
    assert_eq!(tries.get(), 1);
    assert!(notes.is_empty() && env.said().is_empty() && env.paused_total() == 0, "{notes:?} {:?}", env.said());
}

#[test]
fn under_queue_a_busy_dispatch_waits_then_goes_on() {
    let env = FakeEnv::new(Vec::new());
    let tries = std::cell::Cell::new(0);
    let mut notes = Vec::new();
    wait_while_busy(&wait_as(BusyPolicy::Queue, Some(600)), &env, &tf_base(), &mut busy_for(3, &tries), &mut |n, p| notes.push((n, p)))
        .unwrap();
    assert_eq!(tries.get(), 4, "tried again until it was free");
    let kinds: Vec<Note> = notes.iter().map(|(n, _)| *n).collect();
    assert_eq!(kinds, [Note::Queued, Note::Resumed]);
    assert_eq!(notes[0].1.elapsed_ms, Some(0), "the wait's start");
    assert_eq!(notes[0].1.wait_bound_ms, Some(600_000));
    assert!(notes[0].1.waiting_on.as_deref().is_some_and(|w| w.contains("TensorFold/a") && !w.contains("retry")), "{:?}", notes[0].1);
    assert_eq!(notes[1].1.elapsed_ms, Some(15_000), "three 5 s retries");
    assert_eq!(env.paused_total(), 15_000, "the wait is recorded as pause");
    let said = env.said();
    assert!(said[0].contains("queued: endpoint `tf` is serving `TensorFold/a`") && said[0].contains("Ctrl-C"), "{said:?}");
}

#[test]
fn a_queued_wait_ends_busy_at_the_dispatchs_timeout_saying_so_every_20s() {
    let env = FakeEnv::new(Vec::new());
    let tries = std::cell::Cell::new(0);
    let mut notes = Vec::new();
    let err = wait_while_busy(&wait_as(BusyPolicy::Queue, Some(60)), &env, &tf_base(), &mut busy_for(u32::MAX, &tries), &mut |n, p| notes.push((n, p)))
        .unwrap_err();
    assert_eq!(err.code(), Some("busy"));
    assert!(err.message().contains("1m 0s, this dispatch's timeout"), "{}", err.message());
    let at: Vec<Option<u64>> = notes.iter().map(|(_, p)| p.elapsed_ms).collect();
    assert_eq!(at, [Some(0), Some(20_000), Some(40_000)], "a record at the start and every 20 s");
    assert!(notes.iter().all(|(n, _)| *n == Note::Queued), "no resume for a wait that timed out");
    assert_eq!(env.said().len(), 3, "a line with each record");
    assert_eq!(env.paused_total(), 60_000, "waited exactly its bound");
    assert_eq!(tries.get(), 13, "a last try at the bound, then no more");
}

#[test]
fn a_stop_ends_the_wait_without_trying_again() {
    let env = FakeEnv::new(Vec::new()).stopped_after(7_000, "the run was interrupted");
    let tries = std::cell::Cell::new(0);
    let err = wait_while_busy(&wait_as(BusyPolicy::Queue, Some(600)), &env, &tf_base(), &mut busy_for(2, &tries), &mut |_, _| {})
        .unwrap_err();
    assert_eq!(err.code(), None, "a stop is not a refusal");
    assert!(err.message().contains("interrupted") && err.message().contains("nothing was started"), "{}", err.message());
    assert_eq!(tries.get(), 2, "the try that would have started (the third) never ran");
}

#[test]
fn only_busy_waits() {
    use darkmux_types::client_code::ClientCode;
    for code in [ClientCode::WontFit, ClientCode::MemoryInUse, ClientCode::ModelStartFailed, ClientCode::PortInUse] {
        let env = FakeEnv::new(Vec::new());
        let tries = std::cell::Cell::new(0);
        let err = wait_while_busy(
            &wait_as(BusyPolicy::Queue, Some(600)),
            &env,
            &tf_base(),
            &mut |_, _| -> Result<(), NotResident> {
                tries.set(tries.get() + 1);
                Err(refuse(code, "no").into())
            },
            &mut |_, _| {},
        )
        .unwrap_err();
        assert_eq!((err.code(), tries.get(), env.paused_total()), (Some(code.as_str()), 1, 0), "{code:?}");
    }
}

/// `held` is leased for the first `until` reads, then free; it records every lease counted while held
/// (a waiter's own must never be among them).
struct HeldUntil<'a> {
    held: String,
    until: u32,
    reads: RefCell<u32>,
    holder: &'a EngineRecord,
    holder_alive_while_held: RefCell<bool>,
    counted: RefCell<Vec<String>>,
}

impl Machine for HeldUntil<'_> {
    fn reclaimable(&self) -> Option<u64> {
        Some(64 * GIB)
    }
    fn footprint(&self, _pid: u32) -> Option<u64> {
        None
    }
    fn lmstudio_residents(&self) -> Vec<String> {
        Vec::new()
    }
    fn lmstudio_unload(&self, _id: &str) -> anyhow::Result<()> {
        Ok(())
    }
    fn leased(&self, _own: &LeaseGuard) -> Vec<String> {
        *self.reads.borrow_mut() += 1;
        if *self.reads.borrow() <= self.until {
            // A try that ends `busy` (and so waits): what is held now.
            self.counted.borrow_mut().extend(LeaseGuard::acquire().all_live_leased_models());
            let alive = server::alive(self.holder);
            *self.holder_alive_while_held.borrow_mut() &= alive;
            return vec![self.held.clone()];
        }
        Vec::new()
    }
    fn capacity(&self) -> Option<u64> {
        None
    }
}

#[test]
#[serial_test::serial]
fn a_queued_dispatch_starts_once_the_holders_lease_goes_never_evicting_it_while_held() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 2.0).to_string_lossy().into_owned());
    let port = free_port();
    let roomy = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), ..Default::default() };
    let a = prepare_in(&target("TensorFold/a", port), &r.dirs, &tf, quick(), &roomy, &mut |_, _| {}).unwrap();
    let a_rec = a.record.clone();
    drop(a);
    let machine = HeldUntil {
        held: "darkmux:TensorFold/a".into(),
        until: 3,
        reads: RefCell::new(0),
        holder: &a_rec,
        holder_alive_while_held: RefCell::new(true),
        counted: RefCell::new(Vec::new()),
    };
    let env = FakeEnv::new(Vec::new());
    let mut notes = Vec::new();
    let b = target("TensorFold/b", port);
    let ready = wait_while_busy(
        &wait_as(BusyPolicy::Queue, Some(600)),
        &env,
        &queue_payload(&b),
        &mut |patience, note| prepare_with(&b, &r.dirs, &tf, quick(), &machine, patience, note),
        &mut |n, _| notes.push(n),
    )
    .unwrap();
    assert!(*machine.holder_alive_while_held.borrow(), "the held server was never touched while held");
    assert!(ready.started && !server::alive(&a_rec), "B replaced A's server once A's lease went");
    let kinds: Vec<Note> = notes.iter().copied().filter(|n| matches!(n, Note::Queued | Note::Resumed | Note::Start)).collect();
    assert_eq!(kinds, [Note::Queued, Note::Resumed, Note::Start]);
    assert!(
        !machine.counted.borrow().iter().any(|m| m == "darkmux:TensorFold/b"),
        "the waiter's own lease was never counted as held: {:?}",
        machine.counted.borrow()
    );
}

/// This process's real leases, room to spare and no pressure, so an end-to-end test never depends on the runner's memory.
pub(crate) struct RealLeases;

impl Machine for RealLeases {
    fn reclaimable(&self) -> Option<u64> {
        Some(64 * GIB)
    }
    fn footprint(&self, _pid: u32) -> Option<u64> {
        None
    }
    fn lmstudio_residents(&self) -> Vec<String> {
        Vec::new()
    }
    fn lmstudio_unload(&self, _id: &str) -> anyhow::Result<()> {
        Ok(())
    }
    fn leased(&self, own: &LeaseGuard) -> Vec<String> {
        own.all_live_leased_models()
    }
    fn capacity(&self) -> Option<u64> {
        None
    }
}

#[test]
#[serial_test::serial]
fn four_queued_dispatches_behind_one_holder_start_one_at_a_time() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 2.0).to_string_lossy().into_owned());
    let port = free_port();
    let holder = prepare_in(&target("TensorFold/a", port), &r.dirs, &tf, quick(), &RealLeases, &mut |_, _| {}).unwrap();
    let spans = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let waiters: Vec<_> = ["b", "c", "d", "e"]
        .into_iter()
        .map(|m| {
            let (tf, dirs, spans) = (tf.clone(), r.dirs.clone(), spans.clone());
            std::thread::spawn(move || {
                let t = target(&format!("TensorFold/{m}"), port);
                let env = FakeEnv::new(Vec::new());
                let ready = wait_while_busy(
                    &wait_as(BusyPolicy::Queue, None),
                    &env,
                    &queue_payload(&t),
                    &mut |patience, note| prepare_with(&t, &dirs, &tf, quick(), &RealLeases, patience, note),
                    &mut |_, _| {},
                )
                .unwrap_or_else(|e| panic!("{m}: {}", e.message()));
                let began = std::time::Instant::now();
                assert!(ready.started, "{m} started its own server");
                std::thread::sleep(Duration::from_millis(150));
                spans.lock().unwrap().push((began, std::time::Instant::now(), m));
            })
        })
        .collect();
    std::thread::sleep(Duration::from_millis(300));
    drop(holder);
    for w in waiters {
        w.join().unwrap();
    }
    let mut spans = spans.lock().unwrap().clone();
    spans.sort();
    assert_eq!(spans.len(), 4, "every waiter ran");
    for pair in spans.windows(2) {
        assert!(pair[1].0 >= pair[0].1, "{} began before {} ended", pair[1].2, pair[0].2);
    }
}


#[test]
#[serial_test::serial]
fn a_start_in_flight_reservation_counts_against_free_memory() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 30.0).to_string_lossy().into_owned());
    let in_flight = Reserved::begin(30 * GIB).unwrap();
    let machine = FakeMachine { reclaimable: RefCell::new(Some(40 * GIB)), capacity: Some(128 * GIB), ..Default::default() };
    let err = prepare_in(&target("TensorFold/m", free_port()), &r.dirs, &tf, quick(), &machine, &mut |_, _| {})
        .err()
        .expect("refused");
    assert_eq!(err.code, "busy", "{err}");
    assert!(err.message.contains("starts in flight reserve 30.0 GiB"), "{err}");
    assert!(engine_record::list_in(&r.dirs.records).0.is_empty(), "nothing started");
    drop(in_flight);
    let ready = prepare_in(&target("TensorFold/m", free_port()), &r.dirs, &tf, quick(), &machine, &mut |_, _| {}).unwrap();
    assert!(ready.started, "with no start in flight it fits");
}

#[test]
#[serial_test::serial]
fn a_start_waits_for_the_residency_lock() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 2.0).to_string_lossy().into_owned());
    let lock = darkmux_types::residency_lock::acquire().unwrap();
    let (dirs, port) = (r.dirs.clone(), free_port());
    let start = std::thread::spawn(move || {
        let roomy = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), ..Default::default() };
        prepare_in(&target("TensorFold/m", port), &dirs, &tf, quick(), &roomy, &mut |_, _| {}).map(|r| r.started)
    });
    std::thread::sleep(Duration::from_millis(500));
    assert!(engine_record::list_in(&r.dirs.records).0.is_empty(), "nothing is spawned while another holds the lock");
    drop(lock);
    assert_eq!(start.join().unwrap(), Ok(true), "it starts once the lock is free");
}

#[test]
#[serial_test::serial]
fn the_utility_binding_is_never_evicted_to_make_room() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 20.0).to_string_lossy().into_owned());
    let machine = FakeMachine {
        reclaimable: RefCell::new(Some(16 * GIB)),
        frees_per_unload: 8 * GIB,
        lms: RefCell::new(vec!["darkmux:idle".into(), "darkmux:qwen/qwen3-4b-2507".into()]),
        utility: Some("darkmux:qwen/qwen3-4b-2507".into()),
        ..Default::default()
    };
    let ready = prepare_in(&target("TensorFold/m", free_port()), &r.dirs, &tf, quick(), &machine, &mut |_, _| {}).unwrap();
    assert!(ready.started);
    assert_eq!(*machine.unloaded.borrow(), ["darkmux:idle"], "only the idle load was evicted");
}

#[test]
#[serial_test::serial]
fn a_reusable_server_lost_before_its_reuse_is_restarted_only_through_the_memory_decision() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 20.0).to_string_lossy().into_owned());
    let t = target("TensorFold/m", free_port());
    let roomy = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), ..Default::default() };
    let first = prepare_in(&t, &r.dirs, &tf, quick(), &roomy, &mut |_, _| {}).unwrap();
    let first_rec = first.record.clone();
    drop(first);
    signal(first_rec.pid, "STOP");
    let short = FakeMachine { reclaimable: RefCell::new(Some(GIB)), capacity: Some(128 * GIB), ..Default::default() };
    let result = prepare_in(&t, &r.dirs, &tf, quick(), &short, &mut |_, _| {});
    signal(first_rec.pid, "CONT");
    let err = result.err().expect("refused: there is no room to start it again");
    assert_eq!(err.code, "memory_in_use", "{err}");
    assert!(server::running(&r.dirs, "tf").is_none(), "nothing was started blind");
}


/// A start that answers 1.5 s after its spawn (the stand-in's `--slide`).
fn slow(model: &str, port: u16) -> crate::target::Target {
    target_with_args(model, port, &["--slide"])
}

/// Hold the residency lock while `racers` all take their first look (each
/// reads the endpoint cold), then let them race.
fn race<T: Send + 'static>(racers: Vec<Box<dyn FnOnce() -> T + Send>>) -> Vec<T> {
    let lock = darkmux_types::residency_lock::acquire().unwrap();
    let handles: Vec<_> = racers.into_iter().map(std::thread::spawn).collect();
    std::thread::sleep(Duration::from_millis(300));
    drop(lock);
    handles.into_iter().map(|h| h.join().unwrap()).collect()
}

#[test]
#[serial_test::serial]
fn two_dispatches_for_one_cold_model_start_it_once_and_both_run() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 30.0).to_string_lossy().into_owned());
    let port = free_port();
    let racer = |tf: Tensorfold, dirs: Dirs| -> Box<dyn FnOnce() -> Result<bool, String> + Send> {
        Box::new(move || {
            let machine = FakeMachine { reclaimable: RefCell::new(Some(40 * GIB)), capacity: Some(128 * GIB), ..Default::default() };
            let ready = prepare_in(&slow("TensorFold/m", port), &dirs, &tf, quick(), &machine, &mut |_, _| {}).map_err(|e| e.to_string())?;
            std::thread::sleep(Duration::from_millis(200));
            Ok(ready.started)
        })
    };
    let mut outcomes = race(vec![racer(tf.clone(), r.dirs.clone()), racer(tf.clone(), r.dirs.clone())]);
    outcomes.sort();
    assert_eq!(outcomes, [Ok(false), Ok(true)], "one started it, the other reused it");
}

#[test]
#[serial_test::serial]
fn a_start_in_flight_never_keeps_the_machine_lock_from_a_third_party() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 2.0).to_string_lossy().into_owned());
    let port = free_port();
    let racer = |model: &'static str, tf: Tensorfold, dirs: Dirs| -> Box<dyn FnOnce() -> Result<bool, String> + Send> {
        Box::new(move || {
            let ready = prepare_in(&slow(model, port), &dirs, &tf, quick(), &RealLeases, &mut |_, _| {}).map_err(|e| e.code.to_string())?;
            // The winner's dispatch runs on a while, holding its server.
            std::thread::sleep(Duration::from_millis(1_000));
            Ok(ready.started)
        })
    };
    let records = r.dirs.records.clone();
    let third = std::thread::spawn(move || {
        while engine_record::list_in(&records).0.is_empty() {
            std::thread::sleep(Duration::from_millis(20));
        }
        // The start is spawned and has 1.5 s to go; the loser has looked.
        std::thread::sleep(Duration::from_millis(300));
        let asked = std::time::Instant::now();
        drop(darkmux_types::residency_lock::acquire().unwrap());
        asked.elapsed()
    });
    let mut outcomes = race(vec![racer("TensorFold/a", tf.clone(), r.dirs.clone()), racer("TensorFold/b", tf.clone(), r.dirs.clone())]);
    let waited = third.join().unwrap();
    outcomes.sort();
    assert_eq!(outcomes, [Ok(true), Err("busy".to_string())]);
    assert!(waited < Duration::from_millis(500), "the third party waited {waited:?} for the machine lock");
}

#[test]
#[serial_test::serial]
fn a_started_servers_reservation_outlives_its_answer_and_its_dispatch() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 30.0).to_string_lossy().into_owned());
    let machine = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), ..Default::default() };
    let ready = prepare_in(&target("TensorFold/m", free_port()), &r.dirs, &tf, quick(), &machine, &mut |_, _| {}).unwrap();
    assert!(ready.started);
    assert_eq!(reserved_now(), 30 * GIB, "its memory has not paged in");
    let rec = ready.record.clone();
    drop(ready);
    assert_eq!(reserved_now(), 30 * GIB, "the dispatch ended; the server's memory is still paging in");
    let held = LeaseGuard::acquire().all_live_leased_models();
    assert!(held.is_empty(), "reserved, never held: {held:?}");
    let paged = |pid: u32| (pid == rec.pid).then_some(25 * GIB);
    assert_eq!(reserved_with(&paged), 5 * GIB, "read against the server's footprint");
    server::stop(&r.dirs, &rec, quick()).unwrap();
    assert_eq!(reserved_now(), 0, "a stopped server reserves nothing");
}

#[test]
#[serial_test::serial]
fn a_reused_server_reserves_nothing_more() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 30.0).to_string_lossy().into_owned());
    let machine = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), ..Default::default() };
    let t = target("TensorFold/m", free_port());
    drop(prepare_in(&t, &r.dirs, &tf, quick(), &machine, &mut |_, _| {}).unwrap());
    let again = prepare_in(&t, &r.dirs, &tf, quick(), &machine, &mut |_, _| {}).unwrap();
    assert!(!again.started);
    assert_eq!(reserved_now(), 30 * GIB, "only its start's");
}

#[test]
#[serial_test::serial]
fn a_start_that_fails_reserves_nothing_after() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 30.0).to_string_lossy().into_owned());
    let machine = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), ..Default::default() };
    // Something else already answers on the port.
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let err = prepare_in(&target("TensorFold/m", taken.local_addr().unwrap().port()), &r.dirs, &tf, quick(), &machine, &mut |_, _| {})
        .err()
        .expect("refused");
    assert_eq!(err.code, "port_in_use", "{err}");
    assert_eq!(reserved_now(), 0);
}

#[test]
#[serial_test::serial]
fn replacing_a_server_still_paging_in_leaves_out_its_reservation() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 30.0).to_string_lossy().into_owned());
    let machine = FakeMachine { reclaimable: RefCell::new(Some(40 * GIB)), capacity: Some(128 * GIB), ..Default::default() };
    let port = free_port();
    drop(prepare_in(&target("TensorFold/a", port), &r.dirs, &tf, quick(), &machine, &mut |_, _| {}).unwrap());
    assert_eq!(reserved_now(), 30 * GIB, "a's start, still paging in");
    let b = prepare_in(&target("TensorFold/b", port), &r.dirs, &tf, quick(), &machine, &mut |_, _| {}).unwrap();
    assert!(b.started, "b's 30 GiB fits the 40 GiB free: a's reservation goes with a");
    assert_eq!(reserved_now(), 30 * GIB, "b's own start, and no more");
}

#[test]
#[serial_test::serial]
fn evicting_a_server_still_paging_in_ends_what_it_reserved() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 30.0).to_string_lossy().into_owned());
    let roomy = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), ..Default::default() };
    let mut other = target("TensorFold/o", free_port());
    other.endpoint.source = darkmux_types::endpoint::EndpointSource::Named("other".into());
    let o_rec = prepare_in(&other, &r.dirs, &tf, quick(), &roomy, &mut |_, _| {}).unwrap().record.clone();
    assert_eq!(reserved_now(), 30 * GIB, "the idle server's start, still paging in");
    let frees = || Some(if server::alive(&o_rec) { 10 * GIB } else { 50 * GIB });
    let machine = LeasedLater { inner: FakeMachine { capacity: Some(128 * GIB), ..Default::default() }, reclaim: Some(&frees), first: Vec::new(), then: Vec::new(), reads: RefCell::new(0) };
    let ready = prepare_in(&target("TensorFold/m", free_port()), &r.dirs, &tf, quick(), &machine, &mut |_, _| {}).unwrap();
    assert!(ready.started && !server::alive(&o_rec), "evicted, and its 30 GiB no longer reserved against the 50 GiB free");
}

/// Why: #3731. First with no server on the endpoint, then with one on the port it declared before.
#[test]
#[serial_test::serial]
fn a_start_whose_port_is_taken_evicts_nothing() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 30.0).to_string_lossy().into_owned());
    let roomy = FakeMachine { reclaimable: RefCell::new(Some(128 * GIB)), ..Default::default() };
    let mut other = target("TensorFold/o", free_port());
    other.endpoint.source = darkmux_types::endpoint::EndpointSource::Named("other".into());
    let o_rec = prepare_in(&other, &r.dirs, &tf, quick(), &roomy, &mut |_, _| {}).unwrap().record.clone();
    let frees = || Some(if server::alive(&o_rec) { 10 * GIB } else { 90 * GIB });
    let machine = || LeasedLater { inner: FakeMachine { capacity: Some(128 * GIB), ..Default::default() }, reclaim: Some(&frees), first: Vec::new(), then: Vec::new(), reads: RefCell::new(0) };
    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let taken = held.local_addr().unwrap().port();
    let start = |port: u16| prepare_in(&target("TensorFold/m", port), &r.dirs, &tf, quick(), &machine(), &mut |_, _| {});
    assert_eq!(start(taken).err().map(|e| e.code), Some("port_in_use"));
    assert!(server::alive(&o_rec), "an idle server was evicted for a start that cannot happen");
    let m_rec = prepare_in(&target("TensorFold/m", free_port()), &r.dirs, &tf, quick(), &roomy, &mut |_, _| {}).unwrap().record.clone();
    assert_eq!(start(taken).err().map(|e| e.code), Some("port_in_use"));
    assert!(server::alive(&o_rec) && server::alive(&m_rec), "neither the idle server nor the one it would replace is stopped");
    assert!(start(free_port()).unwrap().started && !server::alive(&o_rec), "a free port evicts as before");
}

#[test]
#[serial_test::serial]
fn a_start_interrupted_mid_start_still_reserves_while_its_server_loads() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 30.0).to_string_lossy().into_owned());
    let (dirs, port) = (r.dirs.clone(), free_port());
    let starting = std::thread::spawn(move || {
        let machine = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), ..Default::default() };
        prepare_in(&slow("TensorFold/m", port), &dirs, &tf, quick(), &machine, &mut |_, _| {}).map(|ready| ready.started)
    });
    while server::running_now(&r.dirs, "tf").is_none() {
        std::thread::sleep(Duration::from_millis(20));
    }
    // Spawned, and 1.5 s from answering; the residency lock goes right
    // after the reservation is bound to the server.
    drop(darkmux_types::residency_lock::acquire().unwrap());
    let me = std::process::id();
    let without_the_dispatch = |pid: u32| if pid == me { None } else { darkmux_types::residency_lease::process_start_stamp(pid) };
    let servers = residency_reservation::Servers { alive: &server::process_alive, footprint: &|_| None };
    let reserved = residency_reservation::reserved_at(residency_reservation::now_ms(), &without_the_dispatch, &servers);
    assert_eq!(starting.join().unwrap(), Ok(true));
    assert_eq!(reserved, 30 * GIB, "counted mid-start with its dispatch gone");
}

#[test]
#[serial_test::serial]
fn an_evictor_never_waits_on_a_taken_endpoint_under_the_machine_lock() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 20.0).to_string_lossy().into_owned());
    let roomy = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), ..Default::default() };
    let mut other = target("TensorFold/o", free_port());
    other.endpoint.source = darkmux_types::endpoint::EndpointSource::Named("other".into());
    let o_rec = prepare_in(&other, &r.dirs, &tf, quick(), &roomy, &mut |_, _| {}).unwrap().record.clone();
    let taken = server::endpoint_lock(&r.dirs, "other").unwrap();
    let (dirs, (tx, rx)) = (r.dirs.clone(), std::sync::mpsc::channel());
    let o_alive = o_rec.clone();
    std::thread::spawn(move || {
        let frees = || Some(if server::alive(&o_alive) { GIB } else { 64 * GIB });
        let machine = LeasedLater { inner: FakeMachine { capacity: Some(128 * GIB), ..Default::default() }, reclaim: Some(&frees), first: Vec::new(), then: Vec::new(), reads: RefCell::new(0) };
        let _ = tx.send(prepare_in(&target("TensorFold/m", free_port()), &dirs, &tf, quick(), &machine, &mut |_, _| {}).map(|_| ()).map_err(|e| e.code));
    });
    let answered = rx.recv_timeout(Duration::from_secs(5)).expect("answered without waiting on the taken endpoint");
    drop(taken);
    assert_eq!(answered, Err("busy"), "the taken server is counted as held");
    assert!(server::alive(&o_rec), "left running");
}

#[test]
fn a_server_failure_is_the_refusal_its_code_names() {
    let held = server_refusal(server::ServerError::Busy { endpoint: "tf".into(), model: "TensorFold/a".into() });
    assert_eq!(held.code, "busy");
    assert_eq!(held.waiting_on.as_deref(), Some("endpoint `tf` is serving `TensorFold/a` for a running dispatch"));
    assert!(held.message.ends_with("retry when it finishes"), "{held}");
    let taken = server_refusal(server::ServerError::PortInUse {
        endpoint: "tf".into(),
        port: 8091,
        holder: server::PortHolder::BeforeStart,
    });
    assert_eq!((taken.code, taken.waiting_on), ("port_in_use", None));
}



/// A slow start (1.5 s) of `model` in flight on `port`, begun on a thread:
/// returns once its server is spawned and recorded.
fn start_in_flight(r: &Rig, tf: &Tensorfold, model: &'static str, port: u16) -> InFlight {
    let (tf, dirs) = (tf.clone(), r.dirs.clone());
    let ready = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let marked = ready.clone();
    let handle = std::thread::spawn(move || {
        let done = prepare_in(&slow(model, port), &dirs, &tf, quick(), &RealLeases, &mut |_, _| {}).map_err(|e| e.code.to_string())?;
        marked.store(true, std::sync::atomic::Ordering::SeqCst);
        // Its dispatch runs on a while, holding its server.
        std::thread::sleep(Duration::from_millis(300));
        Ok(done.started)
    });
    while server::running_now(&r.dirs, "tf").is_none() {
        std::thread::sleep(Duration::from_millis(20));
    }
    InFlight { handle, ready }
}

/// Whether the start has answered yet, so a wait that should end early is checked whatever the runner's speed.
struct InFlight {
    handle: std::thread::JoinHandle<Result<bool, String>>,
    ready: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl InFlight {
    fn is_ready(&self) -> bool {
        self.ready.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn join(self) -> std::thread::Result<Result<bool, String>> {
        self.handle.join()
    }
}

#[test]
#[serial_test::serial]
fn busy_for_another_model_is_answered_at_once_while_a_start_is_in_flight() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 2.0).to_string_lossy().into_owned());
    let port = free_port();
    let a = start_in_flight(&r, &tf, "TensorFold/a", port);
    let asked = std::time::Instant::now();
    let err = prepare_in(&target("TensorFold/b", port), &r.dirs, &tf, quick(), &RealLeases, &mut |_, _| {}).err().expect("refused");
    let waited = asked.elapsed();
    let still_starting = !a.is_ready();
    assert_eq!(a.join().unwrap(), Ok(true));
    assert_eq!(err.code, "busy", "{err}");
    assert_eq!(err.waiting_on.as_deref(), Some("endpoint `tf` is serving `TensorFold/a` for a running dispatch"));
    assert!(still_starting, "busy was answered only after the other model's start ended ({waited:?})");
}

#[test]
#[serial_test::serial]
fn busy_for_another_model_never_waits_on_the_residency_lock() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 2.0).to_string_lossy().into_owned());
    let port = free_port();
    let _a = prepare_in(&target("TensorFold/a", port), &r.dirs, &tf, quick(), &RealLeases, &mut |_, _| {}).unwrap();
    let deciding = darkmux_types::residency_lock::acquire().unwrap();
    let (dirs, (tx, rx)) = (r.dirs.clone(), std::sync::mpsc::channel());
    std::thread::spawn(move || {
        let _ = tx.send(prepare_in(&target("TensorFold/b", port), &dirs, &tf, quick(), &RealLeases, &mut |_, _| {}).map(|_| ()).map_err(|e| e.code));
    });
    let answered = rx.recv_timeout(Duration::from_secs(2)).expect("answered while the residency lock is still taken");
    drop(deciding);
    assert_eq!(answered, Err("busy"));
}

#[test]
#[serial_test::serial]
fn a_waiter_is_busy_as_soon_as_the_endpoint_turns_out_to_serve_another_held_model() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 2.0).to_string_lossy().into_owned());
    let port = free_port();
    let taken = server::try_endpoint_lock(&r.dirs, "tf").unwrap().expect("free");
    let (tf_b, dirs, (tx, rx)) = (tf.clone(), r.dirs.clone(), std::sync::mpsc::channel());
    std::thread::spawn(move || {
        let _ = tx.send(prepare_in(&target("TensorFold/b", port), &dirs, &tf_b, quick(), &RealLeases, &mut |_, _| {}).map(|_| ()).map_err(|e| e.code));
    });
    assert!(rx.recv_timeout(Duration::from_millis(300)).is_err(), "nothing is known of the endpoint yet: it waits");
    // The dispatch holding the lock starts another model there, leased.
    let spec = tf.plan("tf", port, &target("TensorFold/a", port).model).unwrap();
    let holder = LeaseGuard::acquire();
    holder.write(std::slice::from_ref(&spec.served_name)).unwrap();
    server::ensure_locked(&spec, &r.dirs, quick(), &|_| true, &mut |_| {}, &taken).unwrap();
    let answered = rx.recv_timeout(Duration::from_secs(2)).expect("answered while the endpoint's lock is still taken");
    drop(taken);
    assert_eq!(answered, Err("busy"));
}

#[test]
#[serial_test::serial]
fn a_dispatch_for_the_model_being_started_waits_saying_loading_and_reuses_it() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 2.0).to_string_lossy().into_owned());
    let port = free_port();
    let a = start_in_flight(&r, &tf, "TensorFold/m", port);
    let mut notes = Vec::new();
    let b = prepare_in(&slow("TensorFold/m", port), &r.dirs, &tf, quick(), &RealLeases, &mut |n, p| notes.push((n, p))).unwrap();
    assert!(!b.started, "reused");
    assert_eq!(a.join().unwrap(), Ok(true));
    let kinds: Vec<Note> = notes.iter().map(|(n, _)| *n).collect();
    assert_eq!(kinds, [Note::Loading], "one loading record for a wait shorter than its cadence: {notes:?}");
    let p = &notes[0].1;
    assert_eq!((p.engine.as_str(), p.endpoint.as_str(), p.model.as_str()), ("tensorfold", "tf", "TensorFold/m"));
    assert!(p.elapsed_ms.is_some_and(|ms| ms > 0), "{p:?}");
}

#[test]
#[serial_test::serial]
fn a_stop_ends_the_wait_for_a_start_in_flight() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 2.0).to_string_lossy().into_owned());
    let port = free_port();
    let a = start_in_flight(&r, &tf, "TensorFold/m", port);
    let asked = std::time::Instant::now();
    let stop = || (asked.elapsed() >= Duration::from_millis(200)).then(|| "interrupted".to_string());
    let patience = Patience::new(&real_sleep, &stop, None);
    let err = prepare_with(&slow("TensorFold/m", port), &r.dirs, &tf, quick(), &RealLeases, &patience, &mut |_, _| {}).err().expect("stopped");
    let waited = asked.elapsed();
    let still_starting = !a.is_ready();
    assert_eq!(err.code(), None, "a stop is not a refusal: {err:?}");
    assert_eq!(err.message(), "darkmux dispatch: stopped waiting for `TensorFold/m` (interrupted); nothing was started or evicted");
    assert!(still_starting, "the stop was seen only after the start in flight ended ({waited:?})");
    assert_eq!(a.join().unwrap(), Ok(true), "the start in flight went on");
}

#[test]
#[serial_test::serial]
fn the_wait_for_a_start_in_flight_ends_busy_at_the_dispatchs_timeout() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 2.0).to_string_lossy().into_owned());
    let port = free_port();
    let a = start_in_flight(&r, &tf, "TensorFold/m", port);
    let asked = std::time::Instant::now();
    let patience = Patience::new(&real_sleep, &never_stopped, Some(Duration::from_millis(200)));
    let err = prepare_with(&slow("TensorFold/m", port), &r.dirs, &tf, quick(), &RealLeases, &patience, &mut |_, _| {}).err().expect("refused");
    let waited = asked.elapsed();
    let still_starting = !a.is_ready();
    let NotResident::Refused(refusal) = err else { panic!("{err:?}") };
    assert_eq!(refusal.code, "busy", "{refusal}");
    assert_eq!(refusal.waiting_on.as_deref(), Some("endpoint `tf` is starting `TensorFold/m` for another dispatch"));
    assert!(refusal.message.contains("still busy after waiting"), "{refusal}");
    assert!(still_starting, "the timeout was seen only after the start in flight ended ({waited:?})");
    assert_eq!(a.join().unwrap(), Ok(true), "the start in flight went on");
}

#[test]
fn a_dispatchs_waits_share_its_one_timeout() {
    let env = FakeEnv::new(Vec::new());
    let tries = std::cell::Cell::new(0);
    let err = wait_while_busy(
        &wait_as(BusyPolicy::Queue, Some(60)),
        &env,
        &tf_base(),
        &mut |patience, _| -> Result<(), NotResident> {
            tries.set(tries.get() + 1);
            // Each try waits 25 s of its own before it is busy.
            patience.sleep(Duration::from_secs(25));
            Err(busy("endpoint `tf` is serving `TensorFold/a` for a running dispatch".into(), "retry when it finishes").into())
        },
        &mut |_, _| {},
    )
    .unwrap_err();
    assert_eq!(err.code(), Some("busy"));
    assert!(err.message().contains("still busy after waiting 1m"), "{}", err.message());
    assert_eq!(tries.get(), 3, "25 s + 5 s queued + 25 s + the 5 s left, then the one try at the bound");
    assert_eq!(env.paused_total(), 10_000, "the queue slept the 10 s the tries left of the 60 s");
}

#[test]
fn the_machine_measures_a_server_as_its_whole_group() {
    let mut cmd = std::process::Command::new("sh");
    cmd.args(["-c", "sleep 30 & sleep 30"]);
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd.spawn().unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let pid = child.id();
    let leader = darkmux_platform::current().process_footprint(pid);
    let machine = ThisMachine { profiles_file: None };
    let measured = machine.footprint(pid);
    let _ = darkmux_types::child_registry::kill_group(pid, darkmux_types::child_registry::SIGKILL);
    let _ = child.wait();
    if let Some(leader) = leader {
        assert!(measured.is_some_and(|m| m > leader), "the group, not the leader alone: {measured:?} vs {leader}");
    }
}

// (#3538) A start is priced at what it commits, refused under pressure, stopped if pressure turns critical.

/// The measured model's `info`: 16.08 GB of weights, a 16.98 GiB floor.
const MEASURED_WEIGHTS: u64 = 16_081_519_429;

/// (#3538) The start that panicked a 128 GB machine: 262,144 context with a drafter, priced at its 18.2 GB
/// floor, committed 67 GB beside an idle 30 GiB resident.
#[test]
#[serial_test::serial]
fn a_long_context_start_is_priced_near_what_it_commits_and_evicts_for_it() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold_of(r.dir.path(), "1.2.4", MEASURED_WEIGHTS, 16.98).to_string_lossy().into_owned());
    let machine = FakeMachine {
        reclaimable: RefCell::new(Some(40 * GIB)),
        frees_per_unload: 30 * GIB,
        lms: RefCell::new(vec!["darkmux:idle".into()]),
        ..Default::default()
    };
    let t = target_at("TensorFold/m", free_port(), 262_144, &["--drafter", "z-lab/d"]);
    let mut notes = Vec::new();
    let ready = prepare_in(&t, &r.dirs, &tf, quick(), &machine, &mut |n, p| notes.push((n, p))).unwrap();
    assert!(ready.started);
    assert_eq!(*machine.unloaded.borrow(), vec!["darkmux:idle".to_string()], "40 GiB free does not hold a 67 GB start");
    assert_eq!(notes[0].1.evicted, vec!["darkmux:idle".to_string()]);
    let reserved = reserved_now() as f64 / 1e9;
    assert!((67.3..72.0).contains(&reserved), "the start reserves about 67 GB, not its 18.2 GB floor: {reserved:.1} GB");
}

#[test]
#[serial_test::serial]
fn a_long_context_start_that_does_not_fit_is_refused_not_started_on_its_floor() {
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold_of(r.dir.path(), "1.2.4", MEASURED_WEIGHTS, 16.98).to_string_lossy().into_owned());
    let machine = FakeMachine { reclaimable: RefCell::new(Some(40 * GIB)), capacity: Some(128 * GIB), ..Default::default() };
    let t = target_at("TensorFold/m", free_port(), 262_144, &["--drafter", "z-lab/d"]);
    let err = prepare_in(&t, &r.dirs, &tf, quick(), &machine, &mut |_, _| {}).err().expect("refused");
    assert_eq!(err.code, "memory_in_use", "{err}");
    assert!(err.message.contains("66.4 GiB"), "the price is named: {err}");
    assert!(err.message.contains("estimate"), "and that it is an estimate: {err}");
    assert_eq!(engine_record::list_in(&r.dirs.records).0.len(), 0, "nothing was started");
}

#[test]
#[serial_test::serial]
fn high_memory_pressure_refuses_a_start_that_fits() {
    use darkmux_platform::PressureLevel;
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 2.0).to_string_lossy().into_owned());
    let machine = FakeMachine {
        reclaimable: RefCell::new(Some(64 * GIB)),
        pressure: RefCell::new(vec![pressure_at(PressureLevel::Warning)]),
        ..Default::default()
    };
    let t = target("TensorFold/m", free_port());
    let mut notes = Vec::new();
    let err = prepare_in(&t, &r.dirs, &tf, quick(), &machine, &mut |n, p| notes.push((n, p))).err().expect("refused");
    assert_eq!(err.code, "memory_in_use", "{err}");
    for part in ["`warning` memory pressure", "24.0 GiB of swap", "40% of its limit", "runtime.memory.pressure_gate"] {
        assert!(err.message.contains(part), "{part}: {err}");
    }
    assert!(notes.is_empty(), "no start was reported: {notes:?}");
    assert_eq!(engine_record::list_in(&r.dirs.records).0.len(), 0, "nothing was started");
    assert_eq!(reserved_now(), 0, "nothing stays reserved");
}

#[test]
#[serial_test::serial]
fn a_start_refused_under_pressure_evicts_nothing() {
    use darkmux_platform::PressureLevel;
    let segments = darkmux_platform::MemoryPressure { compressor_segments_pct: Some(75), compressor_pct: Some(75), ..pressure_at(PressureLevel::Normal) };
    for reading in [pressure_at(PressureLevel::Warning), segments] {
        let r = rig();
        let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 2.0).to_string_lossy().into_owned());
        // 1 GiB free does not hold the start; evicting the idle load would.
        let machine = FakeMachine {
            reclaimable: RefCell::new(Some(GIB)),
            frees_per_unload: 30 * GIB,
            lms: RefCell::new(vec!["darkmux:idle".into()]),
            pressure: RefCell::new(vec![reading]),
            ..Default::default()
        };
        let err = prepare_in(&target("TensorFold/m", free_port()), &r.dirs, &tf, quick(), &machine, &mut |_, _| {}).err().expect("refused");
        assert_eq!(err.code, "memory_in_use", "{err}");
        assert!(err.message.contains("already under pressure"), "refused for the pressure, not the arithmetic: {err}");
        assert!(machine.unloaded.borrow().is_empty(), "nothing was evicted: {:?}", machine.unloaded.borrow());
        assert_eq!(engine_record::list_in(&r.dirs.records).0.len(), 0, "nothing was started");
    }
}

#[test]
#[serial_test::serial]
fn the_pressure_gate_setting_decides_what_refuses() {
    use darkmux_platform::PressureLevel;
    use darkmux_types::config::PressureGate;
    for (gate, level) in [(PressureGate::Critical, PressureLevel::Warning), (PressureGate::Off, PressureLevel::Critical)] {
        let r = rig();
        let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 2.0).to_string_lossy().into_owned());
        let machine = FakeMachine {
            reclaimable: RefCell::new(Some(64 * GIB)),
            pressure: RefCell::new(vec![pressure_at(level)]),
            gate: Some(gate),
            ..Default::default()
        };
        let ready = prepare_in(&target("TensorFold/m", free_port()), &r.dirs, &tf, quick(), &machine, &mut |_, _| {});
        assert!(ready.is_ok_and(|ready| ready.started), "{gate:?} at {level:?} starts");
    }
}

#[test]
#[serial_test::serial]
fn pressure_turning_critical_mid_start_stops_the_server_and_refuses() {
    use darkmux_platform::PressureLevel;
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 2.0).to_string_lossy().into_owned());
    // Normal when the start is decided; critical from the first poll after
    // the spawn. `--slide` keeps the server from answering for 1.5 s.
    let machine = FakeMachine {
        reclaimable: RefCell::new(Some(64 * GIB)),
        pressure: RefCell::new(vec![pressure_at(PressureLevel::Normal), pressure_at(PressureLevel::Critical)]),
        ..Default::default()
    };
    let t = target_with_args("TensorFold/m", free_port(), &["--slide"]);
    let spawned: RefCell<Option<EngineRecord>> = RefCell::new(None);
    let mut note = |n: Note, _: DispatchModelPayload| {
        if n == Note::Start {
            assert!(spawned.borrow().is_none());
        }
    };
    let began = std::time::Instant::now();
    let watched = prepare_with(&t, &r.dirs, &tf, quick(), &WatchingMachine { inner: &machine, dirs: &r.dirs, seen: &spawned }, &unhurried(), &mut note);
    let err = match watched {
        Err(NotResident::Refused(refusal)) => refusal,
        Err(NotResident::Stopped(why)) => panic!("no stop was given: {why}"),
        Ok(_) => panic!("the start went ahead under critical pressure"),
    };
    assert_eq!(err.code, "memory_in_use", "{err}");
    assert!(err.message.contains("`critical` memory pressure") && err.message.contains("stopped the server"), "{err}");
    assert!(began.elapsed() < Duration::from_millis(1400), "stopped before the server would have answered: {:?}", began.elapsed());
    let rec = spawned.borrow().clone().expect("the server was spawned before it was stopped");
    assert!(!server::alive(&rec), "the server darkmux was starting is gone");
    assert_eq!(engine_record::list_in(&r.dirs.records).0.len(), 0, "its record with it");
    assert_eq!(reserved_now(), 0, "and its reservation");
    assert!(LeaseGuard::acquire().all_live_leased_models().is_empty(), "and the dispatch's lease");
}

/// A [`FakeMachine`] that notes the server on the rig's endpoint each time
/// the pressure is read, so a test can tell the process that was spawned.
struct WatchingMachine<'a> {
    inner: &'a FakeMachine,
    dirs: &'a Dirs,
    seen: &'a RefCell<Option<EngineRecord>>,
}

impl Machine for WatchingMachine<'_> {
    fn reclaimable(&self) -> Option<u64> {
        self.inner.reclaimable()
    }
    fn footprint(&self, pid: u32) -> Option<u64> {
        self.inner.footprint(pid)
    }
    fn lmstudio_residents(&self) -> Vec<String> {
        self.inner.lmstudio_residents()
    }
    fn lmstudio_unload(&self, identifier: &str) -> anyhow::Result<()> {
        self.inner.lmstudio_unload(identifier)
    }
    fn leased(&self, own: &LeaseGuard) -> Vec<String> {
        self.inner.leased(own)
    }
    fn capacity(&self) -> Option<u64> {
        self.inner.capacity()
    }
    fn pressure(&self) -> Option<darkmux_platform::MemoryPressure> {
        if let Ok(Some(rec)) = engine_record::read_in(&self.dirs.records, "tf") {
            *self.seen.borrow_mut() = Some(rec);
        }
        self.inner.pressure()
    }
}

#[test]
#[serial_test::serial]
fn a_start_under_no_critical_pressure_is_watched_and_goes_ahead() {
    use darkmux_platform::PressureLevel;
    let r = rig();
    let tf = Tensorfold::at(fake_tensorfold(r.dir.path(), "1.2.4", 2.0).to_string_lossy().into_owned());
    let machine = FakeMachine {
        reclaimable: RefCell::new(Some(64 * GIB)),
        pressure: RefCell::new(vec![pressure_at(PressureLevel::Normal), pressure_at(PressureLevel::Warning)]),
        ..Default::default()
    };
    let t = target_with_args("TensorFold/m", free_port(), &["--slide"]);
    let ready = prepare_in(&t, &r.dirs, &tf, quick(), &machine, &mut |_, _| {}).unwrap();
    assert!(ready.started);
    assert!(*machine.pressure_reads.borrow() > 5, "read at every poll of a 1.5 s start: {}", machine.pressure_reads.borrow());
}

#[test]
#[serial_test::serial]
fn a_flint_start_reserves_its_weights_a_margin_and_its_contexts_cache() {
    let r = rig();
    let rec = fake_rec(r.dir.path(), "0.1.0");
    let machine = FakeMachine { reclaimable: RefCell::new(Some(64 * GIB)), ..Default::default() };
    let ready = prepare_in(&flint_target("flint-int4", free_port()), &r.dirs, &rec, quick(), &machine, &mut |_, _| {}).unwrap();
    assert!(ready.started);
    // The stand-in's 1024 bytes of weights, 2 GB, and 42 KB for each of its 8192 tokens.
    assert_eq!(reserved_now(), 1024 + 2_000_000_000 + 42_000 * 8192);
}

#[test]
fn a_start_stopped_for_pressure_says_what_became_of_its_server() {
    let stopped = server::ServerError::MemoryPressure {
        endpoint: "tf".into(),
        model: "TensorFold/m".into(),
        reading: "the kernel reports `critical` memory pressure".into(),
        left_running: None,
    };
    let refusal = server_refusal(stopped);
    assert_eq!(refusal.code, "memory_in_use");
    assert!(refusal.message.contains("`critical` memory pressure") && refusal.message.contains("darkmux stopped the server"), "{refusal}");
    let left = server::ServerError::MemoryPressure {
        endpoint: "tf".into(),
        model: "TensorFold/m".into(),
        reading: "r".into(),
        left_running: Some("it is still running after SIGKILL".into()),
    };
    let said = left.to_string();
    assert!(said.contains("could not stop the server") && said.contains("still running after SIGKILL") && said.contains("darkmux machine eject"), "{said}");
}

/// Why: #3395. A reader must tell two engines' runs of one model apart.
#[test]
fn a_dispatch_records_the_engine_that_served_it_and_its_flags() {
    use crate::dispatch_internal::{single_call_record, started_record};
    use darkmux_types::{EndpointKind, ManagedBackend};
    let started = target_with_args("m", 9001, &["--flash-attn"]);
    let mut called = started.clone();
    called.kind = EndpointKind::Unmanaged;
    let flags = Some(vec!["--flash-attn".to_string()]);
    for (target, engine, args) in [(&started, Some(ManagedBackend::Tensorfold), flags), (&called, None, None)] {
        for record in [single_call_record(&Default::default(), target), started_record(&darkmux_flow::Payload::DispatchStart(Default::default()), Some(target))] {
            assert_eq!((record.engine, &record.engine_args), (engine, &args));
        }
    }
}
