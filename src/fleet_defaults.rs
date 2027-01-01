//! Fleet defaults travel only in the hub's machine card, never in Redis: anything that reaches Redis
//! can write it, and a default like radio's answering seat decides where grounding goes. Why: #3022.

use darkmux_doctor::{Check, Status};
use darkmux_serve::fleet_view::{CardOutcome, DeclaredHubs, FleetMachine, FleetView};
use darkmux_serve::machine_card::CardFleetDefaults;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const LAST_KNOWN_FILE: &str = "fleet-defaults.json";

/// One radio answer resolves its seat three times (grounding scope, busy check, dispatch). Why: #3022.
const MEMO_TTL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct LastKnown {
    hub: String,
    seen_at_ms: u64,
    defaults: CardFleetDefaults,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HubDefaultOrigin {
    Live,
    LastKnown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HubDefaultSeen {
    pub hub: String,
    pub seen_at_ms: u64,
    pub origin: HubDefaultOrigin,
    pub defaults: CardFleetDefaults,
}

impl HubDefaultSeen {
    pub(crate) fn answerer_profile(&self) -> Option<&str> {
        self.defaults.radio.answerer_profile.as_deref().map(str::trim).filter(|s| !s.is_empty())
    }

    pub(crate) fn age_words(&self, now_ms: u64) -> String {
        crate::mission_status::format_age_span(now_ms.saturating_sub(self.seen_at_ms) / 1000)
    }
}

enum HubRead {
    Stated(LastKnown),
    /// A hub may be among the machines that did not answer: the saved copy is the best evidence.
    Silent,
    /// Every card was read and there is no single hub with readable defaults: nothing to fall back to.
    Absent,
}

fn read_hub(view: &FleetView, now_ms: u64) -> HubRead {
    match view.declared_hubs() {
        DeclaredHubs::One(m) => match &m.card {
            CardOutcome::Available { card, .. } => card.hub_defaults().map_or(HubRead::Absent, |d| {
                HubRead::Stated(LastKnown {
                    hub: view.row_name(m),
                    seen_at_ms: m.received_at_ms.unwrap_or(now_ms),
                    defaults: d.clone(),
                })
            }),
            _ => HubRead::Silent,
        },
        DeclaredHubs::Several(_) => HubRead::Absent,
        DeclaredHubs::None => {
            if view.machines.iter().all(|m| m.declared_mode().is_some()) {
                HubRead::Absent
            } else {
                HubRead::Silent
            }
        }
    }
}

fn read_last_known(path: &Path) -> Option<LastKnown> {
    let known: LastKnown = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    (known.defaults.version == darkmux_serve::machine_card::FLEET_DEFAULTS_VERSION).then_some(known)
}

/// Best effort: an unwritable home leaves the next read with the live hub or nothing.
fn write_last_known(path: &Path, known: &LastKnown) {
    let Ok(bytes) = serde_json::to_vec_pretty(known) else { return };
    let tmp = path.with_extension("json.tmp");
    let written = path.parent().map(std::fs::create_dir_all).transpose().is_ok()
        && std::fs::write(&tmp, bytes).and_then(|()| std::fs::rename(&tmp, path)).is_ok();
    if !written {
        eprintln!("darkmux: could not save the fleet defaults to {}; they are read from the hub each time", path.display());
    }
}

/// Never from a card that does not declare `hub`. Why: #3022.
pub(crate) fn resolve_hub_default(view: &FleetView, cache: &Path, now_ms: u64) -> Option<HubDefaultSeen> {
    match read_hub(view, now_ms) {
        HubRead::Stated(known) => {
            write_last_known(cache, &known);
            Some(seen(known, HubDefaultOrigin::Live))
        }
        HubRead::Silent => read_last_known(cache).map(|known| seen(known, HubDefaultOrigin::LastKnown)),
        HubRead::Absent => None,
    }
}

fn seen(known: LastKnown, origin: HubDefaultOrigin) -> HubDefaultSeen {
    HubDefaultSeen { hub: known.hub, seen_at_ms: known.seen_at_ms, origin, defaults: known.defaults }
}

fn last_known_path() -> PathBuf {
    darkmux_types::paths::user_root_guarded().join(LAST_KNOWN_FILE)
}

fn now_ms() -> u64 {
    darkmux_flow::presence::now_ms()
}

type Memo = Mutex<Option<(Instant, Option<HubDefaultSeen>)>>;
static MEMO: Memo = Mutex::new(None);

pub(crate) fn hub_default() -> Option<HubDefaultSeen> {
    let mut memo = MEMO.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((at, value)) = memo.as_ref() {
        if at.elapsed() < MEMO_TTL {
            return value.clone();
        }
    }
    let value = resolve_hub_default(&crate::machine_list::local_fleet_view(), &last_known_path(), now_ms());
    *memo = Some((Instant::now(), value.clone()));
    value
}


fn check(name: &str, status: Status, message: String, hint: Option<&str>) -> Check {
    Check { name: name.into(), status, message, hint: hint.map(str::to_string) }
}

fn names(view: &FleetView, machines: &[&FleetMachine]) -> String {
    machines.iter().map(|m| view.row_name(m)).collect::<Vec<_>>().join(", ")
}

/// Where this machine's records go, and the setting that says so. Why: #3782.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RedisTarget {
    host: String,
    setting: &'static str,
}

const REDIS_ENV: &str = "DARKMUX_REDIS_URL";
const REDIS_HOST: &str = "redis.host";

/// The environment decides over the config, as in [`darkmux_flow::redis_url`]; read without the Keychain password.
fn this_machines_redis() -> Option<RedisTarget> {
    let url = std::env::var(REDIS_ENV).ok().filter(|u| !u.trim().is_empty());
    if let Some(url) = url {
        let hostport = darkmux_types::url_authority::UrlAuthority::parse(&url).map(|a| a.hostport().to_string());
        let host = hostport.map_or_else(|| "no host in it".into(), |h| darkmux_fleet::address_host(&h).unwrap_or(h));
        return Some(RedisTarget { host, setting: REDIS_ENV });
    }
    darkmux_types::config_access::redis_enabled()
        .then(darkmux_types::config_access::redis_host)
        .flatten()
        .map(|host| RedisTarget { host, setting: REDIS_HOST })
}

fn redis_points_at(redis_host: &str, hub_address: &str, resolve: impl Fn(&str) -> Vec<std::net::IpAddr>) -> bool {
    if darkmux_fleet::address_host(hub_address).is_some_and(|h| darkmux_fleet::same_machine(&h, redis_host)) {
        return true;
    }
    let hub_ips = resolve(hub_address);
    resolve(redis_host).iter().any(|ip| hub_ips.contains(ip))
}

pub(crate) fn fleet_hub_check(
    view: &FleetView,
    redis: Option<&RedisTarget>,
    resolve: impl Fn(&str) -> Vec<std::net::IpAddr>,
) -> Check {
    const NAME: &str = "fleet hub";
    match view.declared_hubs() {
        DeclaredHubs::Several(hubs) => check(
            NAME,
            Status::Fail,
            format!("{} machines declare `fleet.mode hub` ({}); exactly one may", hubs.len(), names(view, &hubs)),
            Some("On every machine but the one that runs the fleet's Redis: `darkmux config set fleet.mode peer`."),
        ),
        DeclaredHubs::None => {
            let unread = view.machines.iter().filter(|m| m.declared_mode().is_none()).count();
            if view.machines.len() <= 1 {
                return check(NAME, Status::Pass, "no fleet: this is the only machine in the view".into(), None);
            }
            check(
                NAME,
                Status::Warn,
                format!(
                    "no machine declares `fleet.mode hub` ({unread} of {} cards could not be read)",
                    view.machines.len()
                ),
                Some("On the machine that runs the fleet's Redis: `darkmux config set fleet.mode hub`."),
            )
        }
        DeclaredHubs::One(hub) => hub_row(view, hub, redis, resolve),
    }
}

fn hub_row(
    view: &FleetView,
    hub: &FleetMachine,
    redis: Option<&RedisTarget>,
    resolve: impl Fn(&str) -> Vec<std::net::IpAddr>,
) -> Check {
    const NAME: &str = "fleet hub";
    let hub_name = view.row_name(hub);
    let hosts = match &hub.card {
        CardOutcome::Available { card, .. } => card.hosts_fleet_redis == Some(true),
        _ => false,
    };
    if !hosts {
        return check(
            NAME,
            Status::Fail,
            format!("{hub_name} declares `hub` but its own `redis.host` is not itself, or Redis is off there"),
            Some("On the hub: `darkmux config set redis.enabled true` and `redis.host` to 127.0.0.1 or its own address."),
        );
    }
    if hub.is_this_machine {
        return check(NAME, Status::Pass, format!("{hub_name} (this machine) is the hub and hosts the fleet's Redis"), None);
    }
    let Some(RedisTarget { host, setting }) = redis else {
        return check(NAME, Status::Pass, format!("{hub_name} is the hub; Redis is off on this machine"), None);
    };
    let points_at_hub = hub.entry.as_ref().is_some_and(|e| redis_points_at(host, &e.address, &resolve));
    if points_at_hub {
        return check(NAME, Status::Pass, format!("{hub_name} is the hub and this machine's `{setting}` is it"), None);
    }
    let fix = match *setting {
        REDIS_ENV => "Set the hub's address in `DARKMUX_REDIS_URL` where it is exported, or unset it and use `darkmux config set redis.host <the hub's address>` and `redis.enabled true`; then restart `darkmux serve`.",
        _ => "Point this machine at the hub's Redis: `darkmux config set redis.host <the hub's address>`.",
    };
    check(
        NAME,
        Status::Fail,
        format!("{hub_name} is the hub, but this machine's `{setting}` (`{host}`) is not that machine"),
        Some(fix),
    )
}

pub(crate) fn fleet_defaults_check(seat: Result<crate::radio_answer::SeatProvenance, String>, now_ms: u64) -> Check {
    match seat {
        Ok(p) => check("fleet defaults", Status::Pass, format!("radio answering seat: {}", p.describe(now_ms)), None),
        Err(e) => check(
            "fleet defaults",
            Status::Warn,
            format!("radio answering seat does not resolve: {e}"),
            Some("Fix the seat named above (`darkmux config set radio.answerer_profile <profile>@<machine>`)."),
        ),
    }
}

/// The doctor crate does not depend on the fleet view: it evaluates, this layer gathers.
pub(crate) fn doctor_checks() -> Vec<Check> {
    let view = crate::machine_list::local_fleet_view();
    vec![
        fleet_hub_check(&view, this_machines_redis().as_ref(), darkmux_fleet::resolve_host_addrs),
        fleet_defaults_check(
            crate::radio_answer::answering_seat_provenance(&crate::radio_answer::AnswererOverrides::default()),
            now_ms(),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use darkmux_serve::fleet_view::{AcceptsState, CardSource, Liveness, UidSource};
    use darkmux_serve::machine_card::{CardRadioDefaults, MachineCard, FLEET_DEFAULTS_VERSION};
    use darkmux_serve::wire::RosterMachineEntry;
    use darkmux_types::config::DeclaredFleetMode;

    fn defaults(profile: Option<&str>) -> CardFleetDefaults {
        CardFleetDefaults {
            version: FLEET_DEFAULTS_VERSION,
            radio: CardRadioDefaults { answerer_profile: profile.map(str::to_string) },
        }
    }

    fn card(mode: DeclaredFleetMode, hosts_redis: bool, profile: Option<&str>) -> MachineCard {
        let mut card: MachineCard =
            serde_json::from_str(include_str!("../crates/darkmux-serve/tests/fixtures/machine-card-1.2.json")).unwrap();
        card.fleet_mode = Some(mode);
        card.hosts_fleet_redis = Some(hosts_redis);
        card.fleet_defaults = Some(defaults(profile));
        card
    }

    fn row(id: &str, this: bool, outcome: CardOutcome) -> FleetMachine {
        FleetMachine {
            entry: Some(RosterMachineEntry {
                id: id.into(),
                address: format!("{id}.example.invalid:8765"),
                description: None,
                added_unix_ms: 1,
                machine_uid: None,
                loopback_intended: None,
            }),
            is_this_machine: this,
            machine_uid: None,
            uid_source: None::<UidSource>,
            liveness: Liveness::Unknown,
            last_beat_ms: None,
            clock_skew_ms: None,
            received_at_ms: Some(1_000),
            fetch_ms: None,
            card: outcome,
            accepts: AcceptsState::Unknown,
        }
    }

    fn available(mode: DeclaredFleetMode, hosts_redis: bool, profile: Option<&str>) -> CardOutcome {
        CardOutcome::Available { card: Box::new(card(mode, hosts_redis, profile)), source: CardSource::Listener }
    }

    fn unreachable() -> CardOutcome {
        CardOutcome::Unreachable { reason: darkmux_serve::fleet_view::UnreachableReason::ListenerOff, detail: None }
    }

    fn view_of(machines: Vec<FleetMachine>) -> FleetView {
        FleetView {
            gathered_by: darkmux_serve::fleet_view::GatheredBy::Daemon,
            local_machine_id: Some("laptop".into()),
            presence: darkmux_serve::source_state::SourceState::Ok,
            roster_error: None,
            fetched_at_ms: 5_000,
            cache_ttl_ms: 0,
            gather_ms: 1,
            machines,
        }
    }

    fn fleet(hub: CardOutcome) -> FleetView {
        view_of(vec![
            row("laptop", true, available(DeclaredFleetMode::Peer, false, None)),
            row("studio", false, hub),
        ])
    }

    fn cache() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LAST_KNOWN_FILE);
        (dir, path)
    }


    #[test]
    fn a_hub_that_answers_sets_the_default_and_is_saved() {
        let (_d, path) = cache();
        let view = fleet(available(DeclaredFleetMode::Hub, true, Some("deep@studio")));
        let seen = resolve_hub_default(&view, &path, 9_000).expect("the hub's default");
        assert_eq!((seen.answerer_profile(), seen.origin, seen.hub.as_str()), (Some("deep@studio"), HubDefaultOrigin::Live, "studio"));
        assert_eq!(seen.seen_at_ms, 1_000, "the time this machine READ it, not now");
        assert_eq!(read_last_known(&path).unwrap().defaults, defaults(Some("deep@studio")));
    }

    #[test]
    fn an_unreachable_hub_falls_back_to_the_saved_copy_with_its_age() {
        let (_d, path) = cache();
        let live = fleet(available(DeclaredFleetMode::Hub, true, Some("deep@studio")));
        resolve_hub_default(&live, &path, 9_000).unwrap();
        let down = fleet(unreachable());
        let seen = resolve_hub_default(&down, &path, 9_000).expect("the saved copy");
        assert_eq!((seen.answerer_profile(), seen.origin), (Some("deep@studio"), HubDefaultOrigin::LastKnown));
        assert_eq!(seen.age_words(65_000), "1m", "read at 1s, now 65s");
        let back = fleet(available(DeclaredFleetMode::Hub, true, Some("fast@studio")));
        assert_eq!(resolve_hub_default(&back, &path, 70_000).unwrap().answerer_profile(), Some("fast@studio"));
        assert_eq!(read_last_known(&path).unwrap().defaults, defaults(Some("fast@studio")));
    }

    #[test]
    fn no_saved_copy_and_no_hub_answer_is_no_default() {
        let (_d, path) = cache();
        assert_eq!(resolve_hub_default(&fleet(unreachable()), &path, 9_000), None);
    }

    #[test]
    fn a_hub_that_states_no_default_is_not_overridden_by_the_saved_copy() {
        let (_d, path) = cache();
        resolve_hub_default(&fleet(available(DeclaredFleetMode::Hub, true, Some("deep@studio"))), &path, 9_000).unwrap();
        let cleared = fleet(available(DeclaredFleetMode::Hub, true, None));
        let seen = resolve_hub_default(&cleared, &path, 9_500).expect("the hub answered");
        assert_eq!((seen.answerer_profile(), seen.origin), (None, HubDefaultOrigin::Live));
        let down = fleet(unreachable());
        assert_eq!(resolve_hub_default(&down, &path, 9_900).unwrap().answerer_profile(), None);
    }

    #[test]
    fn defaults_on_a_non_hub_card_are_refused() {
        let (_d, path) = cache();
        for mode in [DeclaredFleetMode::Peer, DeclaredFleetMode::Standalone, DeclaredFleetMode::Unknown] {
            let view = fleet(available(mode, true, Some("evil@studio")));
            assert_eq!(resolve_hub_default(&view, &path, 9_000), None, "{mode:?}");
        }
        assert!(read_last_known(&path).is_none(), "nothing was saved from a non-hub card");
    }

    #[test]
    fn a_hub_whose_defaults_are_in_an_unknown_shape_sets_nothing() {
        let (_d, path) = cache();
        resolve_hub_default(&fleet(available(DeclaredFleetMode::Hub, true, Some("deep@studio"))), &path, 9_000).unwrap();
        let mut newer = card(DeclaredFleetMode::Hub, true, Some("x@y"));
        newer.fleet_defaults.as_mut().unwrap().version = FLEET_DEFAULTS_VERSION + 1;
        let view = fleet(CardOutcome::Available { card: Box::new(newer), source: CardSource::Listener });
        assert_eq!(resolve_hub_default(&view, &path, 9_500), None);
        assert_eq!(read_last_known(&path).unwrap().defaults, defaults(Some("deep@studio")), "the saved copy is untouched");
    }

    #[test]
    fn a_fleet_with_no_hub_among_cards_all_read_ignores_the_saved_copy() {
        let (_d, path) = cache();
        resolve_hub_default(&fleet(available(DeclaredFleetMode::Hub, true, Some("deep@studio"))), &path, 9_000).unwrap();
        let headless = fleet(available(DeclaredFleetMode::Peer, false, None));
        assert_eq!(resolve_hub_default(&headless, &path, 9_500), None);
        let maybe = view_of(vec![
            row("laptop", true, available(DeclaredFleetMode::Peer, false, None)),
            row("studio", false, unreachable()),
        ]);
        assert!(resolve_hub_default(&maybe, &path, 9_500).is_some());
    }

    #[test]
    fn two_hubs_set_no_default() {
        let (_d, path) = cache();
        let view = view_of(vec![
            row("laptop", true, available(DeclaredFleetMode::Hub, true, Some("a@laptop"))),
            row("studio", false, available(DeclaredFleetMode::Hub, true, Some("b@studio"))),
        ]);
        assert_eq!(resolve_hub_default(&view, &path, 9_000), None);
    }


    fn doctor(view: &FleetView, redis_host: Option<&str>) -> Check {
        let resolve = |s: &str| -> Vec<std::net::IpAddr> {
            match darkmux_fleet::address_host(s).as_deref() {
                Some("studio.example.invalid") => vec!["100.64.0.2".parse().unwrap()],
                Some("100.64.0.2") => vec!["100.64.0.2".parse().unwrap()],
                _ => Vec::new(),
            }
        };
        let redis = redis_host.map(|host| RedisTarget { host: host.into(), setting: REDIS_HOST });
        fleet_hub_check(view, redis.as_ref(), resolve)
    }

    /// The variable decides over the config, in both directions. Why: #3782.
    #[test]
    #[serial_test::serial]
    fn the_hub_row_reads_the_redis_the_environment_names() {
        use darkmux_types::config::{DarkmuxConfig, RedisConfig};
        let view = fleet(available(DeclaredFleetMode::Hub, true, None));
        let prev = std::env::var(REDIS_ENV).ok();
        let row = |env: Option<&str>, config_host: Option<&str>| {
            unsafe {
                match env {
                    Some(v) => std::env::set_var(REDIS_ENV, v),
                    None => std::env::remove_var(REDIS_ENV),
                }
            }
            let redis = config_host.map(|h| RedisConfig { enabled: Some(true), host: Some(h.into()), ..Default::default() });
            let _guard = darkmux_types::config_access::set_config_for_test(DarkmuxConfig { redis, ..Default::default() });
            fleet_hub_check(&view, this_machines_redis().as_ref(), |_| Vec::new())
        };
        let hub = "redis://:p%40ss@studio.example.invalid:6379/0";
        let on_the_hub = row(Some(hub), Some("old.example.invalid"));
        let elsewhere = row(Some("redis://:s3cret@other.example.invalid:6379"), Some("studio.example.invalid"));
        let env_only = row(Some("redis://other.example.invalid"), None);
        let config = row(Some(" "), Some("studio.example.invalid"));
        let off = row(None, None);
        unsafe {
            match prev {
                Some(v) => std::env::set_var(REDIS_ENV, v),
                None => std::env::remove_var(REDIS_ENV),
            }
        }
        assert_eq!(on_the_hub.status, Status::Pass, "{}", on_the_hub.message);
        assert!(on_the_hub.message.contains(REDIS_ENV), "{}", on_the_hub.message);
        for c in [&elsewhere, &env_only] {
            assert_eq!(c.status, Status::Fail, "{}", c.message);
            assert!(c.message.contains("`DARKMUX_REDIS_URL` (`other.example.invalid`)") && !c.message.contains("s3cret"), "{}", c.message);
            assert!(c.hint.as_deref().unwrap().contains(REDIS_ENV), "{:?}", c.hint);
        }
        assert_eq!(config.status, Status::Pass, "{}", config.message);
        assert!(config.message.contains("`redis.host`"), "{}", config.message);
        assert!(off.status == Status::Pass && off.message.contains("Redis is off"), "{}", off.message);
    }

    #[test]
    fn doctor_passes_one_hub_that_hosts_the_redis_this_machine_points_at() {
        let view = fleet(available(DeclaredFleetMode::Hub, true, None));
        for host in ["studio.example.invalid", "100.64.0.2"] {
            let c = doctor(&view, Some(host));
            assert_eq!(c.status, Status::Pass, "{host}: {}", c.message);
        }
    }

    #[test]
    fn doctor_fails_two_hubs_and_names_them() {
        let view = view_of(vec![
            row("laptop", true, available(DeclaredFleetMode::Hub, true, None)),
            row("studio", false, available(DeclaredFleetMode::Hub, true, None)),
        ]);
        let c = doctor(&view, None);
        assert_eq!(c.status, Status::Fail);
        assert!(c.message.contains("laptop") && c.message.contains("studio") && c.message.contains("exactly one"), "{}", c.message);
    }

    #[test]
    fn doctor_fails_a_hub_that_is_not_the_redis_host() {
        let c = doctor(&fleet(available(DeclaredFleetMode::Hub, false, None)), Some("studio.example.invalid"));
        assert_eq!(c.status, Status::Fail);
        assert!(c.message.contains("studio") && c.message.contains("redis.host"), "{}", c.message);
    }

    #[test]
    fn doctor_fails_a_machine_whose_redis_points_at_another_machine_than_the_hub() {
        let c = doctor(&fleet(available(DeclaredFleetMode::Hub, true, None)), Some("100.64.0.9"));
        assert_eq!(c.status, Status::Fail);
        assert!(c.message.contains("100.64.0.9") && c.message.contains("studio"), "{}", c.message);
        let loopback = doctor(&fleet(available(DeclaredFleetMode::Hub, true, None)), Some("127.0.0.1"));
        assert_eq!(loopback.status, Status::Fail, "this machine's own Redis is not the hub's");
    }

    #[test]
    fn doctor_warns_when_no_machine_declares_the_hub_and_passes_a_lone_machine() {
        let c = doctor(&fleet(available(DeclaredFleetMode::Peer, true, None)), None);
        assert_eq!(c.status, Status::Warn);
        let lone = view_of(vec![row("laptop", true, available(DeclaredFleetMode::Standalone, false, None))]);
        assert_eq!(doctor(&lone, None).status, Status::Pass);
    }

    #[test]
    fn the_hub_itself_passes_when_it_hosts_the_redis() {
        let view = view_of(vec![row("laptop", true, available(DeclaredFleetMode::Hub, true, None))]);
        assert_eq!(doctor(&view, Some("127.0.0.1")).status, Status::Pass);
    }
}
