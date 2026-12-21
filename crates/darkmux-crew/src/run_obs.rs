//! The sink-agnostic run-observability emitter seam. Why: #2413.

/// Not `Send`: the scheduler drains each wave's worker results before `emit`, so it runs single-threaded;
/// dispatch liveness bookends go straight to `darkmux_flow::record` (contract 2). Why: #3914.
pub trait RunEmitter {
    fn emit(&mut self, record: darkmux_flow::FlowRecord);
}

pub struct NullEmitter;

impl RunEmitter for NullEmitter {
    fn emit(&mut self, _record: darkmux_flow::FlowRecord) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_emitter_drops_every_record_without_panicking() {
        let mut emitter = NullEmitter;
        emitter.emit(darkmux_flow::FlowRecord {
            ts: darkmux_flow::ts_utc_now(),
            level: darkmux_flow::Level::Info,
            category: darkmux_flow::Category::Work,
            tier: darkmux_flow::Tier::Darkmux,
            stage: darkmux_flow::Stage::Dispatch,
            action: darkmux_flow::FlowAction::StepResult,
            handle: "s1".to_string(),
            phase_id: None,
            session_id: None,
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
        });
    }
}
