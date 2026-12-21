//! Is the instance radio would send to busy? Answered before the send, from facts only (LM Studio's listing and
//! verified darkmux leases), so radio answers at once instead of queueing to the 300s ceiling. Why: #2917.

use crate::radio_answer::AnswererOverrides;
use darkmux_profiles::engine;
use darkmux_types::LoadedModel;
use std::time::Duration;

pub use crate::crew::dispatch::LocalTarget;

/// Verbatim from LM Studio's CLI schema, minus `idle`; matched case-insensitively. Anything else is not a claim.
pub const LM_STUDIO_BUSY_STATUSES: [&str; 3] = ["processingPrompt", "generating", "computingEmbedding"];

/// Today and yesterday (UTC), so a run that crossed midnight is seen; a wider window only costs time. Why: #2917.
pub const LIVE_RUN_WINDOW_DAYS: i64 = 1;

pub fn plain_status(status: &str) -> Option<&'static str> {
    const WORDS: [(&str, &str); 4] = [
        ("idle", "idle"),
        ("processingPrompt", "reading a prompt"),
        ("generating", "generating a reply"),
        ("computingEmbedding", "computing embeddings"),
    ];
    WORDS.iter().find(|(raw, _)| raw.eq_ignore_ascii_case(status)).map(|(_, plain)| *plain)
}

pub(crate) fn is_busy_status(status: &str) -> bool {
    LM_STUDIO_BUSY_STATUSES.iter().any(|busy| busy.eq_ignore_ascii_case(status))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BusySource {
    LmStudioStatus(String),
    /// LM Studio reports the instance idle between turns; the lease catches the gap.
    DarkmuxLease { pid: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Occupant {
    Run { kind: &'static str, id: String, role: Option<String> },
    /// No live run names it yet: its records may not have reached the flow file.
    DarkmuxProcess { pid: u32 },
    /// A fact about what was read only: not that the work is not darkmux's (a compaction is in no ledger), nor
    /// that no darkmux run uses it. Why: #2917.
    NoneOnRecord,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BusyReport {
    pub identifier: String,
    pub source: BusySource,
    pub occupant: Occupant,
}

/// The fields of `darkmux_serve::Run` the check needs, so the pure core builds in a test without a flow file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveRun {
    pub kind: &'static str,
    pub id: String,
    pub role: Option<String>,
    pub model: Option<String>,
}

/// Listed, not listed (unloaded or still loading), and listing unavailable: three states, never one "idle". Why: #2917.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstanceReading {
    Listed { status: String, queued: Option<u64> },
    NotListed,
    ReadFailed,
}

/// `loaded` is `None` when the listing could not be read.
pub fn read_instance(target: &LocalTarget, loaded: Option<&[LoadedModel]>) -> InstanceReading {
    let Some(loaded) = loaded else {
        return InstanceReading::ReadFailed;
    };
    match loaded.iter().find(|m| m.identifier == target.identifier) {
        Some(m) => InstanceReading::Listed { status: m.status.clone(), queued: m.queued },
        None => InstanceReading::NotListed,
    }
}

/// `live_runs` is called only once busy is established: it is the expensive read.
pub fn busy_report(
    target: &LocalTarget,
    loaded: &[LoadedModel],
    leases: &[(u32, Vec<String>)],
    live_runs: &dyn Fn() -> Vec<LiveRun>,
) -> Option<BusyReport> {
    let lms_status = loaded
        .iter()
        .find(|m| m.identifier == target.identifier)
        .map(|m| m.status.as_str())
        .filter(|s| is_busy_status(s));
    let lease_pid = lease_holder(target, leases);
    let source = match (lms_status, lease_pid) {
        (Some(status), _) => BusySource::LmStudioStatus(status.to_string()),
        (None, Some(pid)) => BusySource::DarkmuxLease { pid },
        (None, None) => return None,
    };
    let occupant = live_runs()
        .into_iter()
        .find(|r| r.model.as_deref().is_some_and(|m| target.matches_recorded_model(m)))
        .map(|r| Occupant::Run { kind: r.kind, id: r.id, role: r.role })
        .or(lease_pid.map(|pid| Occupant::DarkmuxProcess { pid }))
        .unwrap_or(Occupant::NoneOnRecord);
    Some(BusyReport { identifier: target.identifier.clone(), source, occupant })
}

fn lease_holder(target: &LocalTarget, leases: &[(u32, Vec<String>)]) -> Option<u32> {
    leases.iter().find(|(_, models)| models.iter().any(|m| m == &target.identifier)).map(|(pid, _)| *pid)
}

impl BusyReport {
    fn fact_clause(&self) -> String {
        match &self.source {
            BusySource::LmStudioStatus(status) => match plain_status(status) {
                Some(plain) => format!("LM Studio reports it {plain}"),
                None => format!("LM Studio reports it `{status}`"),
            },
            BusySource::DarkmuxLease { pid } => format!("darkmux process {pid} is dispatching to it"),
        }
    }

    fn occupant_clause(&self) -> String {
        match &self.occupant {
            Occupant::Run { kind, id, role } => match role {
                Some(role) => format!(" for {kind} `{id}` ({role})"),
                None => format!(" for {kind} `{id}`"),
            },
            Occupant::DarkmuxProcess { pid } => match &self.source {
                // The pid is already in the fact clause; do not say it twice.
                BusySource::DarkmuxLease { .. } => String::new(),
                BusySource::LmStudioStatus(_) => format!(" for darkmux process {pid}"),
            },
            // Say what was checked: one day of the runs board, and only verified leases. Why: #2917.
            Occupant::NoneOnRecord => "; darkmux found no live run on it in the last day of its records, and no \
                                       darkmux process it can verify holds it"
                .to_string(),
        }
    }

    /// The same copy on the CLI and in the editor panel.
    pub fn answering_seat_message(&self) -> String {
        format!(
            "the model radio would answer with, `{}`, is busy: {}{}. Radio did not queue behind it. \
             Ask again when that finishes, or point `radio.answerer_profile` at a profile whose model is free.",
            self.identifier,
            self.fact_clause(),
            self.occupant_clause()
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UtilityFacts {
    pub target: LocalTarget,
    pub reading: InstanceReading,
    pub foreign_holder: Option<u32>,
}

/// Read while radio's own routing call is in flight, so a busy status includes that call: "sharing" only from
/// `queued > 0`, "may be sharing" from a foreign lease when the queue is unknown. Why: #2917.
pub fn router_wait_notice(facts: Option<&UtilityFacts>, waited: Duration, ceiling: Duration) -> String {
    let waited = waited.as_secs();
    let ceiling = ceiling.as_secs();
    let tail = format!("Routing keeps waiting, up to {ceiling}s.");
    let Some(facts) = facts else {
        return format!("still routing after {waited}s (no utility model resolved to check). {tail}");
    };
    let id = &facts.target.identifier;
    // `Some(true)` requests waiting, `Some(false)` none, `None` unknown.
    let (body, others_waiting): (String, Option<bool>) = match &facts.reading {
        InstanceReading::ReadFailed => (
            "darkmux could not read LM Studio's model list (`lms ps`), so it cannot say what is ahead of this call"
                .to_string(),
            None,
        ),
        InstanceReading::NotListed => (
            format!("LM Studio does not list the utility model `{id}` as loaded, so darkmux cannot read what it is doing"),
            None,
        ),
        // `queued` excludes the request being served (measured against a real LM Studio), so radio's own call never
        // counts itself. Why: #2917.
        InstanceReading::Listed { status, queued } => match (plain_status(status), queued) {
            (Some(plain), Some(n)) if *n > 0 => (
                format!(
                    "LM Studio reports the utility model `{id}` {plain} with {n} {} waiting, so this call is sharing \
                     it with other work (for example a compaction)",
                    if *n == 1 { "request" } else { "requests" }
                ),
                Some(true),
            ),
            (Some(plain), queued) if is_busy_status(status) => match queued {
                Some(_) => (
                    format!(
                        "LM Studio reports the utility model `{id}` {plain} with nothing waiting, so no other request \
                         is ahead of this call"
                    ),
                    Some(false),
                ),
                None => (
                    format!(
                        "LM Studio reports the utility model `{id}` {plain}, but not how many requests are waiting, \
                         so darkmux cannot tell whether that is this call or other work (for example a compaction)"
                    ),
                    None,
                ),
            },
            (Some(plain), _) => (
                format!(
                    "LM Studio reports the utility model `{id}` {plain}, so no other request is being served ahead \
                     of this call"
                ),
                Some(false),
            ),
            (None, _) if status.is_empty() => (
                format!(
                    "LM Studio lists the utility model `{id}` without a status, so darkmux cannot say what is ahead \
                     of this call"
                ),
                None,
            ),
            (None, _) => (
                format!(
                    "LM Studio reports the utility model `{id}` as `{status}`, which darkmux does not recognize, so it \
                     cannot say what is ahead of this call"
                ),
                None,
            ),
        },
    };
    // A foreign lease means the model is loaded, not that a request is in flight: context when the queue is known. Why: #2917.
    let body = match (facts.foreign_holder, others_waiting) {
        (None, _) => body,
        (Some(pid), Some(true)) => format!("{body}; darkmux process {pid} also has it in use"),
        (Some(pid), Some(false)) => {
            format!("{body}; darkmux process {pid} also has it loaded, which by itself puts no request ahead of this call")
        }
        (Some(pid), None) => {
            format!("{body}; darkmux process {pid} also has it in use, so this call may be sharing it with that process's work")
        }
    };
    format!("still routing after {waited}s: {body}. {tail}")
}


/// A failed listing is not a busy claim (the dispatch that follows surfaces it); only verified leases count.
pub fn busy_report_live(target: &LocalTarget) -> Option<BusyReport> {
    let loaded = engine::lmstudio().loaded().unwrap_or_default();
    let leases = darkmux_types::residency_lease::live_loaded_models_by_process(std::process::id());
    busy_report(target, &loaded, &leases, &live_runs_from_local_records)
}

/// `None` for a hosted seat (it queues on the provider's side) or a free one.
pub fn answering_seat_busy(overrides: &AnswererOverrides) -> Option<BusyReport> {
    crate::radio_answer::answering_seat_target(overrides).and_then(|target| busy_report_live(&target))
}

/// A failed listing is carried as `ReadFailed`, never idle; this process's own lease is excluded.
pub fn utility_facts_live() -> Option<UtilityFacts> {
    let target = crate::crew::dispatch::utility_local_target(None)?;
    let loaded = engine::lmstudio().loaded().ok();
    let reading = read_instance(&target, loaded.as_deref());
    let leases = darkmux_types::residency_lease::live_loaded_models_by_process(std::process::id());
    let foreign_holder = lease_holder(&target, &leases);
    Some(UtilityFacts { target, reading, foreign_holder })
}

/// No local instance to read, so it says where the call went. Why: #3207.
pub fn router_wait_notice_unmanaged(id: &str, label: &str, waited: Duration, ceiling: Duration) -> String {
    format!(
        "still routing after {}s: the utility model `{id}` runs on {label}, an endpoint darkmux does not manage, \
         so darkmux cannot see what is ahead of this call there. Routing keeps waiting, up to {}s.",
        waited.as_secs(),
        ceiling.as_secs()
    )
}

/// Why: #3207.
pub fn router_wait_notice_live(waited: Duration) -> String {
    let ceiling = Duration::from_secs(u64::from(crate::radio::ROUTER_CALL_CEILING_SECONDS));
    if let Ok(Some(target)) = crate::crew::dispatch::utility_target(None) {
        if let Some(label) = target.route_label() {
            return router_wait_notice_unmanaged(&target.id, &label, waited, ceiling);
        }
    }
    router_wait_notice(utility_facts_live().as_ref(), waited, ceiling)
}

/// The same local records `darkmux run list` reads, narrowed to the window; no fleet read, the instance is local.
fn live_runs_from_local_records() -> Vec<LiveRun> {
    let flows_dir = darkmux_types::config_access::flows_dir();
    let lab_dir = darkmux_types::config_access::lab_dir();
    darkmux_serve::build_runs_within(&flows_dir, Some(&lab_dir), &[], LIVE_RUN_WINDOW_DAYS)
        .into_iter()
        .filter(|r| r.status == darkmux_serve::RunStatus::Running)
        .map(|r| LiveRun {
            kind: match r.kind {
                darkmux_serve::RunKind::Mission => "mission",
                darkmux_serve::RunKind::Dispatch => "dispatch",
                darkmux_serve::RunKind::Lab => "lab run",
            },
            id: r.id,
            role: r.role,
            model: r.model,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> LocalTarget {
        LocalTarget { identifier: "darkmux:qwen3.6-35b-a3b".to_string(), model_key: "qwen3.6-35b-a3b".to_string() }
    }

    fn util() -> LocalTarget {
        LocalTarget { identifier: "darkmux:qwen3-4b".to_string(), model_key: "qwen3-4b".to_string() }
    }

    fn resident(identifier: &str, status: &str) -> LoadedModel {
        resident_q(identifier, status, None)
    }

    fn resident_q(identifier: &str, status: &str, queued: Option<u64>) -> LoadedModel {
        LoadedModel {
            identifier: identifier.to_string(),
            model: darkmux_gestalt::bare_model_key(identifier).to_string(),
            status: status.to_string(),
            size: "20.00 GB".to_string(),
            context: 100_000,
            queued,
        }
    }

    fn no_runs() -> Vec<LiveRun> {
        Vec::new()
    }

    fn runs_must_not_be_read() -> Vec<LiveRun> {
        panic!("the runs board is the expensive read: it must not be touched on the idle path (#2917)")
    }

    const W: Duration = Duration::from_secs(10);
    const C: Duration = Duration::from_secs(300);

    fn notice(reading: InstanceReading, foreign_holder: Option<u32>) -> String {
        router_wait_notice(Some(&UtilityFacts { target: util(), reading, foreign_holder }), W, C)
    }

    fn listed(status: &str, queued: Option<u64>) -> InstanceReading {
        InstanceReading::Listed { status: status.to_string(), queued }
    }

    #[test]
    fn an_idle_instance_is_not_busy_and_the_runs_board_is_never_read() {
        let loaded = [resident("darkmux:qwen3.6-35b-a3b", "idle")];
        assert_eq!(busy_report(&target(), &loaded, &[], &runs_must_not_be_read), None);
    }

    #[test]
    fn an_absent_or_unknown_status_is_not_a_busy_claim() {
        // An older CLI with no field, and words this reader does not know, say nothing.
        for status in ["", "loaded", "ready"] {
            let loaded = [resident("darkmux:qwen3.6-35b-a3b", status)];
            assert_eq!(busy_report(&target(), &loaded, &[], &no_runs), None, "status {status:?}");
        }
    }

    #[test]
    fn a_status_on_some_other_instance_says_nothing_about_this_one() {
        let loaded = [resident("darkmux:qwen3-4b", "generating"), resident("qwen3.6-35b-a3b", "generating")];
        // The user-loaded copy of the same key is a different instance. Why: #2240.
        assert_eq!(busy_report(&target(), &loaded, &[], &no_runs), None);
    }

    #[test]
    fn every_non_idle_lm_studio_status_is_busy_case_insensitively() {
        for status in ["generating", "processingPrompt", "computingEmbedding", "GENERATING"] {
            let loaded = [resident("darkmux:qwen3.6-35b-a3b", status)];
            let report = busy_report(&target(), &loaded, &[], &no_runs).unwrap_or_else(|| panic!("{status}"));
            assert_eq!(report.source, BusySource::LmStudioStatus(status.to_string()));
            assert_eq!(report.occupant, Occupant::NoneOnRecord);
        }
    }

    /// Why: #2917.
    #[test]
    fn lm_studio_status_words_render_as_plain_english() {
        for (raw, plain) in [
            ("processingPrompt", "LM Studio reports it reading a prompt"),
            ("generating", "LM Studio reports it generating a reply"),
            ("computingEmbedding", "LM Studio reports it computing embeddings"),
        ] {
            let loaded = [resident("darkmux:qwen3.6-35b-a3b", raw)];
            let msg = busy_report(&target(), &loaded, &[], &no_runs).expect("busy").answering_seat_message();
            assert!(msg.contains(plain), "{msg}");
            if raw != "generating" {
                assert!(!msg.contains(raw), "the raw schema word must not reach the user: {msg}");
            }
        }
    }

    #[test]
    fn lm_studio_busy_with_a_live_run_on_the_instance_names_the_run() {
        let loaded = [resident("darkmux:qwen3.6-35b-a3b", "generating")];
        let runs = || {
            vec![
                LiveRun {
                    kind: "mission",
                    id: "other-mission".to_string(),
                    role: Some("reviewer".to_string()),
                    model: Some("darkmux:qwen3-4b".to_string()),
                },
                LiveRun {
                    kind: "mission",
                    id: "pepper-refresh-rotation".to_string(),
                    role: Some("coder".to_string()),
                    model: Some("darkmux:qwen3.6-35b-a3b".to_string()),
                },
            ]
        };
        let report = busy_report(&target(), &loaded, &[], &runs).expect("busy");
        assert_eq!(
            report.occupant,
            Occupant::Run { kind: "mission", id: "pepper-refresh-rotation".to_string(), role: Some("coder".to_string()) }
        );
        let msg = report.answering_seat_message();
        assert!(msg.contains("`darkmux:qwen3.6-35b-a3b`, is busy: LM Studio reports it generating a reply for mission `pepper-refresh-rotation` (coder)."), "{msg}");
        assert!(msg.contains("Radio did not queue behind it."), "{msg}");
    }

    #[test]
    fn a_run_recorded_under_the_bare_model_key_still_matches_the_instance() {
        // Older archives record the bare key; it names the namespaced instance. Why: #2240.
        let loaded = [resident("darkmux:qwen3.6-35b-a3b", "generating")];
        let runs = || vec![LiveRun { kind: "dispatch", id: "d-1".to_string(), role: None, model: Some("qwen3.6-35b-a3b".to_string()) }];
        let report = busy_report(&target(), &loaded, &[], &runs).expect("busy");
        assert_eq!(report.occupant, Occupant::Run { kind: "dispatch", id: "d-1".to_string(), role: None });
        assert!(report.answering_seat_message().contains("for dispatch `d-1`."), "{}", report.answering_seat_message());
    }

    /// Why: #2917.
    #[test]
    fn a_run_on_the_namespaced_copy_is_not_named_for_a_custom_identifier_seat() {
        let aliased = LocalTarget { identifier: "my-alias".to_string(), model_key: "qwen3.6-35b-a3b".to_string() };
        let loaded = [resident("my-alias", "generating")];
        let runs = || {
            vec![LiveRun {
                kind: "mission",
                id: "on-the-other-copy".to_string(),
                role: None,
                model: Some("darkmux:qwen3.6-35b-a3b".to_string()),
            }]
        };
        let report = busy_report(&aliased, &loaded, &[], &runs).expect("busy");
        assert_eq!(report.occupant, Occupant::NoneOnRecord);
    }

    #[test]
    fn lm_studio_idle_but_a_live_darkmux_lease_holds_the_instance_is_busy_by_lease() {
        // Between turns LM Studio reports idle; the lease says a darkmux
        // process is mid role-execution on it.
        let loaded = [resident("darkmux:qwen3.6-35b-a3b", "idle")];
        let leases = [(4242u32, vec!["darkmux:qwen3.6-35b-a3b".to_string()])];
        let report = busy_report(&target(), &loaded, &leases, &no_runs).expect("busy by lease");
        assert_eq!(report.source, BusySource::DarkmuxLease { pid: 4242 });
        assert_eq!(report.occupant, Occupant::DarkmuxProcess { pid: 4242 });
        let msg = report.answering_seat_message();
        assert!(msg.contains("is busy: darkmux process 4242 is dispatching to it."), "the pid is said once: {msg}");
    }

    #[test]
    fn a_lease_on_a_different_identifier_does_not_make_this_instance_busy() {
        let loaded = [resident("darkmux:qwen3.6-35b-a3b", "idle")];
        let leases = [(4242u32, vec!["darkmux:qwen3-4b".to_string()])];
        assert_eq!(busy_report(&target(), &loaded, &leases, &runs_must_not_be_read), None);
    }

    #[test]
    fn lm_studio_busy_and_a_lease_with_no_run_names_the_leasing_process() {
        let loaded = [resident("darkmux:qwen3.6-35b-a3b", "processingPrompt")];
        let leases = [(77u32, vec!["darkmux:qwen3.6-35b-a3b".to_string()])];
        let report = busy_report(&target(), &loaded, &leases, &no_runs).expect("busy");
        assert_eq!(report.source, BusySource::LmStudioStatus("processingPrompt".to_string()));
        assert_eq!(report.occupant, Occupant::DarkmuxProcess { pid: 77 });
        assert!(
            report.answering_seat_message().contains("LM Studio reports it reading a prompt for darkmux process 77."),
            "{}",
            report.answering_seat_message()
        );
    }

    /// Why: #2917.
    #[test]
    fn with_nothing_on_record_the_busy_message_says_so_without_claiming_whose_work_it_is() {
        let loaded = [resident("darkmux:qwen3.6-35b-a3b", "generating")];
        let msg = busy_report(&target(), &loaded, &[], &no_runs).expect("busy").answering_seat_message();
        assert!(
            msg.contains(
                "LM Studio reports it generating a reply; darkmux found no live run on it in the last day of its \
                 records, and no darkmux process it can verify holds it."
            ),
            "{msg}"
        );
        assert!(!msg.contains("did not start"), "{msg}");
        assert!(msg.contains("point `radio.answerer_profile` at a profile"), "names a way out, at a PROFILE: {msg}");
    }


    #[test]
    fn read_instance_keeps_listed_not_listed_and_read_failed_apart() {
        let loaded = [resident_q("darkmux:qwen3-4b", "generating", Some(1))];
        assert_eq!(read_instance(&util(), Some(&loaded)), listed("generating", Some(1)));
        assert_eq!(read_instance(&util(), Some(&[])), InstanceReading::NotListed);
        assert_eq!(
            read_instance(&util(), Some(&[resident("qwen3-4b", "idle")])),
            InstanceReading::NotListed,
            "a user-loaded copy of the same key is not the instance"
        );
        assert_eq!(read_instance(&util(), None), InstanceReading::ReadFailed);
    }


    /// Why: #2917.
    #[test]
    fn the_router_notice_does_not_call_its_own_routing_call_other_work() {
        let n = notice(listed("generating", Some(0)), None);
        assert_eq!(
            n,
            "still routing after 10s: LM Studio reports the utility model `darkmux:qwen3-4b` generating a reply with \
             nothing waiting, so no other request is ahead of this call. Routing keeps waiting, up to 300s."
        );
        assert!(!n.contains("did not start") && !n.contains("sharing"), "{n}");
    }

    /// Why: #2917.
    #[test]
    fn a_queue_on_the_utility_instance_says_the_call_is_sharing_it() {
        let n = notice(listed("generating", Some(1)), None);
        assert_eq!(
            n,
            "still routing after 10s: LM Studio reports the utility model `darkmux:qwen3-4b` generating a reply with \
             1 request waiting, so this call is sharing it with other work (for example a compaction). Routing keeps \
             waiting, up to 300s."
        );
        assert!(notice(listed("processingPrompt", Some(3)), None).contains("with 3 requests waiting"));
        assert!(!n.contains("did not start"), "{n}");
    }

    #[test]
    fn an_older_lms_with_no_queue_field_says_it_cannot_tell() {
        let n = notice(listed("generating", None), None);
        assert!(n.contains("but not how many requests are waiting, so darkmux cannot tell"), "{n}");
        assert!(!n.contains("sharing") && !n.contains("no other request is ahead"), "{n}");
    }

    /// Why: #2917.
    #[test]
    fn a_foreign_holder_with_nothing_waiting_keeps_lm_studios_reading() {
        let n = notice(listed("generating", Some(0)), Some(4242));
        assert_eq!(
            n,
            "still routing after 10s: LM Studio reports the utility model `darkmux:qwen3-4b` generating a reply with \
             nothing waiting, so no other request is ahead of this call; darkmux process 4242 also has it loaded, \
             which by itself puts no request ahead of this call. Routing keeps waiting, up to 300s."
        );
        let idle = notice(listed("idle", Some(0)), Some(4242));
        assert!(idle.contains("idle, so no other request is being served ahead of this call; darkmux process 4242 also has it loaded"), "{idle}");
        for n in [n, idle] {
            assert!(!n.contains("sharing"), "{n}");
        }
    }

    /// Why: #2917.
    #[test]
    fn a_foreign_holder_with_requests_waiting_says_sharing_and_names_the_holder() {
        let n = notice(listed("generating", Some(2)), Some(4242));
        assert!(n.contains("with 2 requests waiting, so this call is sharing it with other work"), "{n}");
        assert!(n.contains("darkmux process 4242 also has it in use"), "{n}");
    }

    /// Why: #2917.
    #[test]
    fn a_foreign_holder_with_the_queue_unknown_says_the_call_may_be_sharing_it() {
        for reading in [
            listed("generating", None),
            InstanceReading::NotListed,
            InstanceReading::ReadFailed,
            listed("warming", Some(0)),
            listed("", None),
        ] {
            let n = notice(reading.clone(), Some(4242));
            assert!(
                n.contains("; darkmux process 4242 also has it in use, so this call may be sharing it with that process's work."),
                "{reading:?}: {n}"
            );
        }
    }

    #[test]
    fn an_idle_utility_instance_says_nothing_is_being_served_ahead() {
        for q in [Some(0), None] {
            let n = notice(listed("idle", q), None);
            assert!(n.contains("reports the utility model `darkmux:qwen3-4b` idle, so no other request"), "{n}");
        }
    }

    /// Why: #2917.
    #[test]
    fn not_listed_read_failed_and_unknown_status_never_read_as_idle() {
        let cases = [
            (InstanceReading::NotListed, "does not list the utility model `darkmux:qwen3-4b` as loaded"),
            (InstanceReading::ReadFailed, "could not read LM Studio's model list"),
            (listed("warming", Some(0)), "as `warming`, which darkmux does not recognize"),
            (listed("", None), "without a status"),
        ];
        for (reading, expect) in cases {
            let n = notice(reading.clone(), None);
            assert!(n.contains(expect), "{reading:?}: {n}");
            assert!(!n.contains("idle") && !n.contains("nothing is queued") && !n.contains("no other request"), "{reading:?}: {n}");
        }
        let none = router_wait_notice(None, W, C);
        assert!(none.contains("no utility model resolved to check"), "{none}");
    }


    struct EnvGuard {
        key: &'static str,
        prev: Option<String>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let prev = std::env::var(key).ok();
            // SAFETY: caller's test is #[serial_test::serial].
            unsafe { std::env::set_var(key, value) };
            Self { key, prev }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: caller's test is #[serial_test::serial].
            unsafe {
                match &self.prev {
                    Some(v) => std::env::set_var(self.key, v),
                    None => std::env::remove_var(self.key),
                }
            }
        }
    }

    /// Why: #3207.
    #[test]
    #[serial_test::serial]
    fn an_unmanaged_utility_binding_reads_no_lms_and_says_where_the_call_went() {
        let home = tempfile::TempDir::new().unwrap();
        let profiles = home.path().join("profiles.json");
        std::fs::write(
            &profiles,
            r#"{"profiles":{"work":{"models":[{"id":"stub-worker","n_ctx":8000}]}},"default_profile":"work",
                "endpoints":{"mlx-local":{"url":"http://127.0.0.1:8080/v1","dialect":"chat-completions-max-tokens"}},
                "internal":{"utility":{"id":"mlx-util","n_ctx":8000,"endpoint":"mlx-local"}}}"#,
        )
        .unwrap();
        let lms_log = home.path().join("lms.log");
        let fake_lms = home.path().join("lms");
        std::fs::write(&fake_lms, format!("#!/bin/sh\necho \"$*\" >> '{}'\necho '[]'\n", lms_log.display())).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_lms, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let _home = EnvGuard::set("DARKMUX_HOME", home.path().to_str().unwrap());
        let _profiles = EnvGuard::set("DARKMUX_PROFILES", profiles.to_str().unwrap());
        let _lms = EnvGuard::set("DARKMUX_LMS_BIN", fake_lms.to_str().unwrap());

        assert_eq!(utility_facts_live(), None, "no local instance to read");
        let n = router_wait_notice_live(Duration::from_secs(10));
        assert!(n.contains("`mlx-util`") && n.contains("127.0.0.1:8080") && n.contains("does not manage"), "{n}");
        assert!(!n.contains("LM Studio"), "{n}");
        assert!(!lms_log.exists(), "`lms` ran: {:?}", std::fs::read_to_string(&lms_log));
    }

    /// Why: #2917. The listing points at a path that does not exist, so the lease is the only fact in play.
    #[test]
    #[serial_test::serial]
    fn this_processs_own_lease_never_reads_as_a_foreign_holder() {
        let home = tempfile::TempDir::new().unwrap();
        let profiles = home.path().join("profiles.json");
        std::fs::write(
            &profiles,
            r#"{"profiles":{"work":{"models":[{"id":"stub-worker","n_ctx":8000}]}},
                "default_profile":"work","internal":{"utility":{"id":"stub-util","n_ctx":8000}}}"#,
        )
        .unwrap();
        let _home = EnvGuard::set("DARKMUX_HOME", home.path().to_str().unwrap());
        let _profiles = EnvGuard::set("DARKMUX_PROFILES", profiles.to_str().unwrap());
        let _lms = EnvGuard::set("DARKMUX_LMS_BIN", home.path().join("no-such-lms").to_str().unwrap());

        let guard = darkmux_types::residency_lease::LeaseGuard::acquire();
        let held = vec!["darkmux:stub-util".to_string(), "darkmux:stub-worker".to_string()];
        guard.write(&held).unwrap();
        guard.mark_loaded(&held).unwrap();

        let facts = utility_facts_live().expect("the utility binding resolves");
        assert_eq!(facts.target.identifier, "darkmux:stub-util");
        assert_eq!(facts.reading, InstanceReading::ReadFailed, "an unreadable listing is carried as such");
        assert_eq!(facts.foreign_holder, None, "radio's own process is not a foreign holder");

        let worker = LocalTarget { identifier: "darkmux:stub-worker".to_string(), model_key: "stub-worker".to_string() };
        assert_eq!(busy_report_live(&worker), None, "radio's own lease does not make its answering seat busy");
    }

    /// Why: #316.
    #[test]
    #[serial_test::serial]
    fn the_live_gatherers_read_what_lms_ps_reports() {
        let home = tempfile::TempDir::new().unwrap();
        let profiles = home.path().join("profiles.json");
        std::fs::write(
            &profiles,
            r#"{"profiles":{"work":{"models":[{"id":"stub-worker","n_ctx":8000}]}},
                "default_profile":"work","internal":{"utility":{"id":"stub-util","n_ctx":8000}}}"#,
        )
        .unwrap();
        let fake_lms = home.path().join("lms");
        std::fs::write(
            &fake_lms,
            r#"#!/bin/sh
echo '[{"identifier":"darkmux:stub-util","modelKey":"stub-util","status":"generating","queued":2,"contextLength":8000},{"identifier":"darkmux:stub-worker","modelKey":"stub-worker","status":"processingPrompt","contextLength":8000}]'
"#,
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_lms, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let _home = EnvGuard::set("DARKMUX_HOME", home.path().to_str().unwrap());
        let _flows = EnvGuard::set("DARKMUX_FLOWS_DIR", home.path().join("flows").to_str().unwrap());
        let _lab = EnvGuard::set("DARKMUX_LAB_DIR", home.path().join("lab").to_str().unwrap());
        let _profiles = EnvGuard::set("DARKMUX_PROFILES", profiles.to_str().unwrap());
        let _lms = EnvGuard::set("DARKMUX_LMS_BIN", fake_lms.to_str().unwrap());

        let facts = utility_facts_live().expect("the utility binding resolves");
        assert_eq!(facts.reading, InstanceReading::Listed { status: "generating".to_string(), queued: Some(2) });

        let worker = LocalTarget { identifier: "darkmux:stub-worker".to_string(), model_key: "stub-worker".to_string() };
        assert_eq!(
            busy_report_live(&worker),
            Some(BusyReport {
                identifier: "darkmux:stub-worker".to_string(),
                source: BusySource::LmStudioStatus("processingPrompt".to_string()),
                occupant: Occupant::NoneOnRecord,
            })
        );
    }
}
