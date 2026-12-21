//! Generic RAII liveness bookends: every started record gets a terminal on every exit path (#1230).
//! Callers build every record; this crate is a leaf below crew and lab.

use crate::FlowRecord;

pub trait BookendSink {
    fn emit(&mut self, record: FlowRecord);
}

impl<F: FnMut(FlowRecord)> BookendSink for F {
    fn emit(&mut self, record: FlowRecord) {
        (self)(record)
    }
}

struct OpenUnit {
    id: String,
    kind: String,
}

type OnAbort<'a> = Box<dyn Fn(&str, &str) -> FlowRecord + 'a>;

/// Why a stack that closes innermost-first on Drop: #1230.
pub struct BookendGuard<'a, S: BookendSink + ?Sized> {
    armed: bool,
    open: Vec<OpenUnit>,
    sink: &'a mut S,
    on_abort: OnAbort<'a>,
}

impl<'a, S: BookendSink + ?Sized> BookendGuard<'a, S> {
    pub fn new(sink: &'a mut S, on_abort: impl Fn(&str, &str) -> FlowRecord + 'a) -> Self {
        Self { armed: false, open: Vec::new(), sink, on_abort: Box::new(on_abort) }
    }

    pub fn open(&mut self, id: &str, kind: &str, started: FlowRecord) {
        self.armed = true;
        self.open.push(OpenUnit { id: id.to_string(), kind: kind.to_string() });
        self.sink.emit(started);
    }

    /// A close with no open leaves the stack alone (the one-shot procedural step): #1230.
    pub fn close(&mut self, id: &str, finished: FlowRecord) {
        self.open.retain(|u| u.id != id);
        self.sink.emit(finished);
        if self.open.is_empty() {
            self.armed = false;
        }
    }

    pub fn disarm(&mut self) {
        self.armed = false;
    }

    pub fn emit_now(&mut self, record: FlowRecord) {
        self.sink.emit(record);
    }

    /// Lends the same sink to code the guard does not own, through another trait: #1230.
    pub fn sink_mut(&mut self) -> &mut S {
        self.sink
    }
}

impl<S: BookendSink + ?Sized> Drop for BookendGuard<'_, S> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        while let Some(unit) = self.open.pop() {
            let record = (self.on_abort)(&unit.id, &unit.kind);
            self.sink.emit(record);
        }
    }
}

pub type DynBookendGuard<'a> = BookendGuard<'a, dyn BookendSink + 'a>;

/// The exact shape the viewer splits on its first `:`; why: #1230.
pub fn unmanaged_route_label(host: &str, model_id: &str) -> String {
    // Why strip userinfo here, at the one chokepoint: #1660.
    let host = host.rsplit('@').next().unwrap_or(host);
    let kind = if host.contains("azure") { "azure" } else { "openai" };
    format!("{kind}:{host}/{model_id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(marker: &str, level: crate::Level) -> FlowRecord {
        FlowRecord {
            ts: crate::ts_utc_now(),
            level,
            category: crate::Category::Work,
            tier: crate::Tier::Darkmux,
            stage: crate::Stage::Dispatch,
            action: crate::FlowAction::DispatchStart,
            handle: marker.to_string(),
            phase_id: None,
            session_id: Some("sess".to_string()),
            execution_id: None,
            source: None,
            model: None,
            reasoning: None,
            mission_id: None,
            machine_id: None,
            machine_uid: None,
            prev_hash: None,
            hash: None,
            payload: None,
        }
    }

    #[derive(Default)]
    struct Recorder {
        actions: Vec<String>,
    }
    impl BookendSink for Recorder {
        fn emit(&mut self, record: FlowRecord) {
            self.actions.push(record.handle);
        }
    }

    fn on_abort_for_test(id: &str, kind: &str) -> FlowRecord {
        rec(&format!("abort:{kind}:{id}"), crate::Level::Error)
    }

    #[test]
    fn open_then_close_disarms_and_drop_emits_nothing() {
        let mut sink = Recorder::default();
        {
            let mut guard = BookendGuard::new(&mut sink, on_abort_for_test);
            guard.open("dispatch", "dispatch", rec("start", crate::Level::Info));
            guard.close("dispatch", rec("complete", crate::Level::Info));
        }
        assert_eq!(sink.actions, vec!["start", "complete"]);
    }

    #[test]
    fn armed_guard_dropped_without_close_emits_abort_for_the_open_unit() {
        let mut sink = Recorder::default();
        {
            let mut guard = BookendGuard::new(&mut sink, on_abort_for_test);
            guard.open("dispatch", "dispatch", rec("start", crate::Level::Info));
            // dropped here without close()
        }
        assert_eq!(sink.actions, vec!["start", "abort:dispatch:dispatch"]);
    }

    #[test]
    fn nested_open_units_abort_innermost_first() {
        let mut sink = Recorder::default();
        {
            let mut guard = BookendGuard::new(&mut sink, on_abort_for_test);
            guard.open("task", "task", rec("task-start", crate::Level::Info));
            guard.open("probe", "dispatch", rec("probe-start", crate::Level::Info));
            guard.open("probe:fast", "dispatch", rec("probe:fast-start", crate::Level::Info));
            // dropped still armed — pops probe:fast, then probe, then task
        }
        assert_eq!(
            sink.actions,
            vec![
                "task-start",
                "probe-start",
                "probe:fast-start",
                "abort:dispatch:probe:fast",
                "abort:dispatch:probe",
                "abort:task:task",
            ]
        );
    }

    #[test]
    fn closing_all_units_leaves_the_guard_disarmed_even_with_extra_open_calls_interleaved() {
        let mut sink = Recorder::default();
        {
            let mut guard = BookendGuard::new(&mut sink, on_abort_for_test);
            guard.open("task", "task", rec("task-start", crate::Level::Info));
            guard.open("step", "dispatch", rec("step-start", crate::Level::Info));
            guard.close("step", rec("step-finish", crate::Level::Info));
            guard.close("task", rec("task-finish", crate::Level::Info));
        }
        assert_eq!(sink.actions, vec!["task-start", "step-start", "step-finish", "task-finish"]);
    }

    #[test]
    fn disarm_silences_drop_without_emitting_a_close_record() {
        let mut sink = Recorder::default();
        {
            let mut guard = BookendGuard::new(&mut sink, on_abort_for_test);
            guard.open("dispatch", "dispatch", rec("start", crate::Level::Info));
            guard.disarm();
        }
        assert_eq!(sink.actions, vec!["start"]);
    }

    #[test]
    fn panic_while_armed_still_fires_the_abort_record() {
        let mut sink = Recorder::default();
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut guard = BookendGuard::new(&mut sink, on_abort_for_test);
            guard.open("dispatch", "dispatch", rec("start", crate::Level::Info));
            panic!("simulated mid-dispatch panic");
        }));
        std::panic::set_hook(prev_hook);
        assert!(result.is_err());
        assert_eq!(sink.actions, vec!["start", "abort:dispatch:dispatch"]);
    }

    #[test]
    fn sink_mut_allows_a_reborrow_that_survives_into_the_next_guard_call() {
        let mut sink = Recorder::default();
        let mut guard = BookendGuard::new(&mut sink, on_abort_for_test);
        guard.open("dispatch", "dispatch", rec("start", crate::Level::Info));
        {
            let reborrowed: &mut Recorder = guard.sink_mut();
            reborrowed.emit(rec("lent-out", crate::Level::Info));
        }
        guard.close("dispatch", rec("complete", crate::Level::Info));
        drop(guard);
        assert_eq!(sink.actions, vec!["start", "lent-out", "complete"]);
    }

    #[test]
    fn unmanaged_route_label_matches_expected_shape() {
        assert_eq!(
            unmanaged_route_label("myorg.cognitiveservices.azure.com", "gpt-4o"),
            "azure:myorg.cognitiveservices.azure.com/gpt-4o"
        );
        assert_eq!(unmanaged_route_label("api.openai.com", "gpt-4o"), "openai:api.openai.com/gpt-4o");
    }
}
