//! The Rust twin of the fleet card's status words (`ui/src/lenses/fleet/cardStatus.ts`), pinned by
//! `tests/fixtures/card-status-rows.json`, which both suites read. Why: #3053.

use darkmux_serve::fleet_view::{CardOutcome, FleetMachine, Liveness, UnavailableWhy, UnreachableReason};
use darkmux_serve::source_state::SourceState;
use darkmux_serve::wire::UtilityModel;

/// No page-only states: one gather has always answered. Why: #3053.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CardStatus {
    Idle,
    Running,
    OnlineNotStreaming,
    NotStreaming,
    Offline,
}

impl CardStatus {
    pub(crate) fn word(self) -> &'static str {
        match self {
            CardStatus::Idle => "idle",
            CardStatus::Running => "dispatch in flight",
            CardStatus::OnlineNotStreaming => "online",
            CardStatus::NotStreaming => "not streaming",
            CardStatus::Offline => "offline",
        }
    }

    pub(crate) fn second_line(self) -> Option<&'static str> {
        (self == CardStatus::OnlineNotStreaming).then_some("not streaming")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StatusReading {
    pub status: CardStatus,
    pub reason: Option<String>,
}

/// The twin of `outcomeLine` in `viewRows.ts`. Why: #3053.
fn outcome_line(outcome: &CardOutcome) -> Option<&'static str> {
    Some(match outcome {
        CardOutcome::Available { .. } => return None,
        CardOutcome::Unavailable { why, .. } => unavailable_line(*why),
        CardOutcome::Mismatch { .. } => "another machine answered",
        CardOutcome::Unreachable { reason, .. } => unreachable_line(*reason),
        CardOutcome::Unknown => "card state unknown",
    })
}

fn unavailable_line(why: UnavailableWhy) -> &'static str {
    match why {
        UnavailableWhy::NoCardRoute => "no card (older peer)",
        UnavailableWhy::OtherSchemaMajor => "card schema differs",
        UnavailableWhy::Unparseable => "card unreadable",
        UnavailableWhy::Unknown => "card unavailable",
    }
}

fn unreachable_line(reason: UnreachableReason) -> &'static str {
    match reason {
        UnreachableReason::BadAddress => "bad address",
        UnreachableReason::DnsFailed => "address not found",
        UnreachableReason::IdentityUnavailable => "identity unavailable",
        UnreachableReason::NotOnOverlay => "not on the overlay network",
        UnreachableReason::PinNotSaved => "pin not saved",
        UnreachableReason::PinMismatch => "identity mismatch",
        UnreachableReason::ListenerOff => "not listening",
        UnreachableReason::AuthRequired => "auth required",
        UnreachableReason::RefusedByPeer => "refused by peer",
        UnreachableReason::ListenerUnavailable => "listener unavailable",
        UnreachableReason::BadAnswer => "bad answer",
        UnreachableReason::Unknown => "unreachable",
    }
}

fn a_model_is_working(m: &FleetMachine) -> bool {
    let CardOutcome::Available { card, .. } = &m.card else { return false };
    card.specs.loaded_models.iter().any(|x| crate::radio_busy::is_busy_status(&x.status))
}

const NOT_STREAMING_READ: &str = "online · not streaming: its flow stream doesn't reach this hub, so its activity can't be shown here.";

/// The same words as `onlineNotStreamingReason` in `cardStatus.ts`. Why: #3662.
const NOT_STREAMING_HUB_UNREAD: &str =
    "online · not streaming: this viewer can't read the fleet hub right now, so its live state is unknown; its recorded activity still shows.";

fn not_streaming_read_reason(presence_unread: bool) -> &'static str {
    if presence_unread { NOT_STREAMING_HUB_UNREAD } else { NOT_STREAMING_READ }
}

/// Same precedence as `statusOf` in `cards.ts`. Why: #3053.
pub(crate) fn card_status(m: &FleetMachine, presence_unread: bool) -> StatusReading {
    let card_read = matches!(m.card, CardOutcome::Available { .. });
    let online = m.is_this_machine || card_read || m.liveness == Liveness::Live;
    let offline = !online && m.liveness == Liveness::NoBeat;
    let seen = m.is_this_machine || m.liveness == Liveness::Live;
    let streams_here = m.is_this_machine || (!offline && seen);
    let note = outcome_line(&m.card);
    if offline {
        let why = note.unwrap_or("its presence beat stopped");
        return StatusReading { status: CardStatus::Offline, reason: Some(format!("offline: {why}")) };
    }
    if a_model_is_working(m) {
        return StatusReading { status: CardStatus::Running, reason: None };
    }
    if !streams_here {
        return if card_read {
            StatusReading { status: CardStatus::OnlineNotStreaming, reason: Some(not_streaming_read_reason(presence_unread).to_string()) }
        } else {
            StatusReading { status: CardStatus::NotStreaming, reason: Some(format!("not streaming: {}", note.unwrap_or("its card couldn't be read"))) }
        };
    }
    StatusReading { status: CardStatus::Idle, reason: None }
}

/// The job is a flow record no card carries, so it is said unshown, never guessed. Why: #3053, #316.
pub(crate) fn utility_line(utility: Option<&UtilityModel>, residents_known: bool) -> String {
    match utility {
        Some(u) => format!(
            "utility model: {}, {}; job: not shown here",
            u.id,
            match (u.loaded, residents_known) {
                (true, _) => "resident",
                (false, true) => "not resident",
                (false, false) => "residency not reported",
            }
        ),
        None => "utility model: none bound; job: not shown here".to_string(),
    }
}

/// `None` when the list is its engine's answer. Why: #316.
pub(crate) fn residents_unknown(specs: &darkmux_serve::wire::MachineSpecsResponse) -> Option<String> {
    if !specs.lms_unreachable {
        return None;
    }
    Some(match &specs.engine {
        Some(e) if !e.usable => format!("its default engine `{}` cannot be used", e.name),
        Some(e) if !e.reports_residency => format!("`{}` does not report which models it has loaded", e.name),
        Some(e) if e.name != darkmux_types::default_engine::LMSTUDIO => format!("`{}` could not be asked", e.name),
        _ => "LM Studio could not be asked".to_string(),
    })
}

/// The view's own report, never inferred from a row's liveness. Why: #3662.
pub(crate) fn presence_unread(presence: &SourceState) -> bool {
    matches!(presence, SourceState::Stale { .. } | SourceState::Unavailable { .. })
}

pub(crate) fn status_lines(m: &FleetMachine, presence_unread: bool) -> Vec<String> {
    let reading = card_status(m, presence_unread);
    let mut lines = vec![format!("  status: {}", reading.status.word())];
    lines.extend(reading.status.second_line().map(|line| format!("  {line}")));
    lines.extend(reading.reason.map(|why| format!("  why: {why}")));
    if let CardOutcome::Available { card, .. } = &m.card {
        lines.push(format!("  {}", utility_line(card.specs.utility_model.as_ref(), !card.specs.lms_unreachable)));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(serde::Deserialize)]
    struct Expect {
        status: CardStatus,
        word: String,
        second_line: Option<String>,
        reason: Option<String>,
    }
    #[derive(serde::Deserialize)]
    struct Case {
        name: String,
        row: FleetMachine,
        #[serde(default)]
        presence_unread: bool,
        expect: Expect,
    }

    /// `cards.test.ts` reads the same rows.
    #[test]
    fn the_rust_status_gives_the_words_the_fleet_card_gives_for_the_shared_rows() {
        let raw = include_str!("../tests/fixtures/card-status-rows.json");
        let cases: Vec<Case> = serde_json::from_str(raw).expect("the shared rows parse as fleet rows");
        assert!(cases.len() >= 10, "the fixture must keep covering every status");
        for c in cases {
            let got = card_status(&c.row, c.presence_unread);
            assert_eq!(got.status, c.expect.status, "{}", c.name);
            assert_eq!(got.status.word(), c.expect.word, "{}", c.name);
            assert_eq!(got.status.second_line().map(str::to_string), c.expect.second_line, "{}", c.name);
            assert_eq!(got.reason, c.expect.reason, "{}", c.name);
        }
    }

    #[test]
    fn the_utility_line_says_resident_or_not_and_never_guesses_the_job() {
        let u = |loaded| UtilityModel { id: "qwen3-4b".into(), loaded, n_ctx: None };
        assert_eq!(utility_line(Some(&u(true)), true), "utility model: qwen3-4b, resident; job: not shown here");
        assert_eq!(utility_line(Some(&u(false)), true), "utility model: qwen3-4b, not resident; job: not shown here");
        assert_eq!(utility_line(None, true), "utility model: none bound; job: not shown here");
        assert_eq!(utility_line(Some(&u(false)), false), "utility model: qwen3-4b, residency not reported; job: not shown here");
    }

    #[test]
    fn status_lines_carry_the_reason_and_the_cards_utility_model() {
        let raw = include_str!("../tests/fixtures/card-status-rows.json");
        let cases: Vec<Case> = serde_json::from_str(raw).unwrap();
        let by = |name: &str| cases.iter().find(|c| c.name == name).unwrap_or_else(|| panic!("{name}"));
        let off = status_lines(&by("peer, no beat, listener off").row, false);
        assert_eq!(off, vec!["  status: offline".to_string(), "  why: offline: not listening".to_string()]);
        let online = status_lines(&by("peer, card read, no beat").row, false);
        assert_eq!(&online[..2], ["  status: online", "  not streaming"]);
        let idle = status_lines(&by("peer, beating, idle").row, false);
        assert_eq!(idle[0], "  status: idle");
        assert_eq!(idle[1], "  utility model: qwen3-4b, resident; job: not shown here");
    }

    /// Why: #316.
    #[test]
    fn a_card_whose_residents_are_not_known_says_so_and_why() {
        use darkmux_serve::wire::MachineEngine;
        let raw = include_str!("../tests/fixtures/card-status-rows.json");
        let cases: Vec<Case> = serde_json::from_str(raw).unwrap();
        let mut row = cases.into_iter().find(|c| c.name == "peer, beating, idle").unwrap().row;
        let CardOutcome::Available { card, .. } = &mut row.card else { panic!("the fixture row has a card") };
        card.specs.lms_unreachable = true;
        if let Some(u) = card.specs.utility_model.as_mut() {
            u.loaded = false;
        }
        let engine = |name: &str, reports_residency, usable| Some(MachineEngine { name: name.into(), reports_residency, usable });
        card.specs.engine = engine("local-8080", false, true);
        assert_eq!(residents_unknown(&card.specs).as_deref(), Some("`local-8080` does not report which models it has loaded"));
        card.specs.engine = engine("nope", false, false);
        assert_eq!(residents_unknown(&card.specs).as_deref(), Some("its default engine `nope` cannot be used"));
        card.specs.engine = engine("lmstudio", true, true);
        assert_eq!(residents_unknown(&card.specs).as_deref(), Some("LM Studio could not be asked"));
        card.specs.engine = engine("local-8080", true, true);
        assert_eq!(residents_unknown(&card.specs).as_deref(), Some("`local-8080` could not be asked"));
        let lines = status_lines(&row, false);
        assert_eq!(lines[1], "  utility model: qwen3-4b, residency not reported; job: not shown here");
    }
}
