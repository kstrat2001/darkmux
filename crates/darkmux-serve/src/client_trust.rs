//! A verified-team Mux Bot or a remembered app pairs at once; anyone else gets a native Allow dialog. A shared connection is never trusted.
//! Not a boundary against this user's code: it guards container traffic and unseen processes. Residual pid window: #3547. Why: #3544.

use crate::client_pairing::{
    approve_as, deny, peer_holders_of, Approval, ClientServerState, ClientStore, RememberedApp, Requester, SigningIdentity,
    PAIR_REQUESTS_PER_PROCESS,
};
use darkmux_platform::{AllowAnswer, SignedApp};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

/// A Mux Bot signed by a verified team is one of these.
pub const MUX_BOT_BUNDLES: &[&str] = &["com.darklyenergized.darkmuxapp", "com.darklyenergized.darkmuxapp.check"];

/// The request stays pending, and `client approve` can still approve it.
pub const DIALOG_TIMEOUT_SECS: u64 = 120;

pub const MAX_OPEN_DIALOGS: usize = 4;

/// So the apps on this Mac always keep the rest. Why: #3560.
pub const MAX_REMOTE_DIALOGS: usize = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingPolicy {
    pub verified_teams: Vec<String>,
    pub dialog: bool,
}

impl PairingPolicy {
    /// Nothing approved on its own, and the dialog, which only asks the operator.
    pub fn fail_closed() -> Self {
        Self { verified_teams: Vec::new(), dialog: true }
    }
}

/// Read per pairing request.
pub type PairingPolicySource = Arc<dyn Fn() -> Result<PairingPolicy, String> + Send + Sync>;
pub type SignedAppCheck = Arc<dyn Fn(u32) -> Result<SignedApp, String> + Send + Sync>;
pub type AskAllow = Arc<dyn Fn(&str, Option<&std::path::Path>, u64) -> AllowAnswer + Send + Sync>;
pub type Notify = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustedBy {
    VerifiedTeam,
    Remembered,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sender {
    /// Approved with no operator step, once it checks out again.
    Trusted(SignedApp, TrustedBy),
    /// The dialog asks, and Allow remembers it.
    Signed(SignedApp),
    /// Nothing darkmux can name: the dialog asks, and Allow remembers nothing.
    Unverified(String),
    /// Never judged by a signature: the process holding its connection is Tailscale's. Why: #3560.
    Tailnet(crate::client_tailnet::TailnetIdentity),
}

pub fn judge(signed: Result<SignedApp, String>, policy: &PairingPolicy, remembered: &[RememberedApp]) -> Sender {
    let app = match signed {
        Ok(app) => app,
        Err(why) => return Sender::Unverified(why),
    };
    if policy.verified_teams.contains(&app.team) && MUX_BOT_BUNDLES.contains(&app.bundle.as_str()) {
        return Sender::Trusted(app, TrustedBy::VerifiedTeam);
    }
    if remembered.iter().any(|r| r.team == app.team && r.bundle == app.bundle) {
        return Sender::Trusted(app, TrustedBy::Remembered);
    }
    Sender::Signed(app)
}

/// The signer as the OS verified it, never the app's own name; every part display-safe for the person deciding.
pub fn dialog_message(code: &str, signed: Option<&SignedApp>) -> String {
    let safe = darkmux_platform::display_safe;
    let who = match signed {
        Some(app) => format!(
            "Signed by {}, team {}, {}.\nAllow pairs it now and next time.",
            safe(&app.signer),
            safe(&app.team),
            safe(&app.bundle)
        ),
        None => "Not signed by a known developer.".to_string(),
    };
    format!("An app wants to use darkmux on this computer. Code {}.\n\n{who}", safe(code))
}

/// Tailscale confirmed the device is that user's, but a program on this computer can name any device. Why: #3560.
pub fn tailnet_dialog_message(code: &str, identity: &crate::client_tailnet::TailnetIdentity) -> String {
    let safe = darkmux_platform::display_safe;
    format!(
        "A device on your tailnet wants to use darkmux on this computer.\n\nThe request names {}. A program on this \
         computer can send a request naming any device, so Allow only if {} shows code {}. If you are not pairing a \
         device now, Deny.\nAllow pairs it now; the next device asks again.",
        crate::client_tailnet::described(identity),
        crate::client_tailnet::shown_name(&identity.device.name),
        safe(code)
    )
}

pub fn paired_notice(app: &SignedApp, by: TrustedBy) -> String {
    match by {
        TrustedBy::VerifiedTeam => "Mux Bot is now paired with darkmux on this Mac.".to_string(),
        TrustedBy::Remembered => format!("{} is now paired with darkmux on this Mac.", app.bundle),
    }
}

/// `None`: a process darkmux could not tell, all counted together.
#[derive(Default)]
pub struct DialogSlots(Mutex<HashMap<Option<Requester>, usize>>);

pub struct DialogSlot(Arc<DialogSlots>, Option<Requester>);

impl DialogSlots {
    pub fn take(self: &Arc<Self>, from: Option<Requester>) -> Option<DialogSlot> {
        let mut open = self.0.lock().unwrap();
        let total: usize = open.values().sum();
        let remote: usize = open.iter().filter(|(k, _)| matches!(k, Some(Requester::Device(_)))).map(|(_, n)| n).sum();
        let full_remote = matches!(from, Some(Requester::Device(_))) && remote >= MAX_REMOTE_DIALOGS;
        let mine = open.entry(from.clone()).or_default();
        if *mine >= PAIR_REQUESTS_PER_PROCESS || total >= MAX_OPEN_DIALOGS || full_remote {
            return None;
        }
        *mine += 1;
        Some(DialogSlot(self.clone(), from))
    }
}

impl Drop for DialogSlot {
    fn drop(&mut self) {
        let mut open = self.0 .0.lock().unwrap();
        if let Some(n) = open.get_mut(&self.1) {
            *n -= 1;
            if *n == 0 {
                open.remove(&self.1);
            }
        }
    }
}

/// Only a connection exactly one process holds is named by a signature: with two, the verifier need not be the writer.
/// Off the async workers: it runs `codesign`.
pub async fn sender_of(state: &ClientServerState, holders: &[u32]) -> (Sender, PairingPolicy) {
    let policy = (state.pairing_policy)().unwrap_or_else(|_| PairingPolicy::fail_closed());
    let pid = match holders {
        [pid] => *pid,
        [] => return (Sender::Unverified("darkmux could not tell which process sent it".to_string()), policy),
        many => return (Sender::Unverified(format!("its connection is held by {} processes ({many:?})", many.len())), policy),
    };
    let remembered = state.store.read().map(|f| f.remembered_apps).unwrap_or_default();
    let check = state.signed_app.clone();
    let signed = tokio::task::spawn_blocking(move || check(pid)).await.unwrap_or_else(|e| Err(e.to_string()));
    (judge(signed, &policy, &remembered), policy)
}

/// Never waits on the operator.
pub async fn decide(
    state: &ClientServerState,
    request: (&str, &str),
    peer: Option<SocketAddr>,
    from: Option<u32>,
    (sender, policy): (Sender, PairingPolicy),
) -> Vec<String> {
    let (request_id, code) = request;
    let sender = match sender {
        Sender::Trusted(app, by) => match still_the_same_app(state, peer, from, &app).await {
            Ok(()) => return vec![approve_trusted(state, request_id, &app, by)],
            Err(why) => Sender::Unverified(format!("{app} did not check out again before approval: {why}")),
        },
        other => other,
    };
    match policy.dialog {
        true => offer_dialog(state, request_id, code, from.map(Requester::Process), sender).into_iter().collect(),
        false => Vec::new(),
    }
}

/// Still held by `from` alone, and still verifying as `app`.
async fn still_the_same_app(state: &ClientServerState, peer: Option<SocketAddr>, from: Option<u32>, app: &SignedApp) -> Result<(), String> {
    let pid = from.ok_or("no process")?;
    let now_held = peer_holders_of(state, peer.map(axum::extract::ConnectInfo)).await;
    if now_held != [pid] {
        return Err(format!("its connection is now held by {now_held:?}, not pid {pid} alone"));
    }
    let check = state.signed_app.clone();
    let again = tokio::task::spawn_blocking(move || check(pid)).await.map_err(|e| e.to_string())??;
    match &again == app {
        true => Ok(()),
        false => Err(format!("pid {pid} is now {again}")),
    }
}

pub fn remote_pairing_line(request_id: &str, code: &str, identity: &crate::client_tailnet::TailnetIdentity) -> String {
    format!(
        "darkmux client serve: pairing request {request_id} through the tailnet entry naming {}; it waits for the \
         operator, who approves it only if that device shows code {}: `darkmux client approve --code {}`",
        crate::client_tailnet::described(identity),
        darkmux_platform::display_safe(code),
        darkmux_platform::display_safe(code)
    )
}

/// Never an approval of its own: the dialog and the serve-log line only. Why: #3560.
pub fn decide_remote(
    state: &ClientServerState,
    (request_id, code): (&str, &str),
    from: Requester,
    identity: &crate::client_tailnet::TailnetIdentity,
) -> Vec<String> {
    let policy = (state.pairing_policy)().unwrap_or_else(|_| PairingPolicy::fail_closed());
    let mut lines = vec![remote_pairing_line(request_id, code, identity)];
    if policy.dialog {
        lines.extend(offer_dialog(state, request_id, code, Some(from), Sender::Tailnet(identity.clone())));
    }
    lines
}

fn approve_trusted(state: &ClientServerState, request_id: &str, app: &SignedApp, by: TrustedBy) -> String {
    let how = Approval::Verified(SigningIdentity::from(app));
    match approve_as(&state.store, request_id, (state.now)(), &how) {
        Ok(name) => {
            (state.notify)(&paired_notice(app, by));
            format!("darkmux client serve: paired {name} with no dialog: signed by {app} ({})", app.signer)
        }
        Err(e) => format!("darkmux client serve: could not approve {request_id} for {app}: {e:#}"),
    }
}

fn offer_dialog(state: &ClientServerState, request_id: &str, code: &str, from: Option<Requester>, sender: Sender) -> Option<String> {
    let Some(slot) = state.dialogs.take(from) else {
        return Some(format!(
            "darkmux client serve: no dialog for pairing request {request_id}: its sender (a process here, or a \
             tailnet device) has dialogs open already; `darkmux client approve --code {code}` approves it"
        ));
    };
    let (message, remember) = dialog_for(code, sender);
    // Icon only for a verified signature: an unverified app's icon is its own choice, and could be Mux Bot's.
    let icon = remember.as_ref().and_then(|app| app.icon.clone());
    let (st, id) = (state.clone(), request_id.to_string());
    std::thread::spawn(move || {
        let _slot = slot;
        let answer = (st.ask_allow)(&message, icon.as_deref(), DIALOG_TIMEOUT_SECS);
        let remember = remember.as_ref().map(SigningIdentity::from);
        eprintln!("{}", act_on_answer(&st.store, &id, (st.now)(), answer, remember));
    });
    None
}

/// Allow remembers only an app whose signature verified.
fn dialog_for(code: &str, sender: Sender) -> (String, Option<SignedApp>) {
    match sender {
        Sender::Signed(app) | Sender::Trusted(app, _) => (dialog_message(code, Some(&app)), Some(app)),
        Sender::Unverified(_) => (dialog_message(code, None), None),
        Sender::Tailnet(identity) => (tailnet_dialog_message(code, &identity), None),
    }
}

/// A container engine is never remembered.
fn remembered_said(app: Option<&SigningIdentity>) -> String {
    match app {
        Some(app) if darkmux_platform::container_engine_of_team(&app.team).is_some() => {
            format!("; {app} is a container engine, so it is not remembered")
        }
        Some(app) => format!("; {app} is remembered"),
        None => String::new(),
    }
}

pub fn act_on_answer(store: &ClientStore, request_id: &str, now: u64, answer: AllowAnswer, remember: Option<SigningIdentity>) -> String {
    let said = match answer {
        AllowAnswer::Allow => approve_as(store, request_id, now, &Approval::Dialog { remember: remember.clone() })
            .map(|name| format!("approved as {name} in the dialog{}", remembered_said(remember.as_ref()))),
        AllowAnswer::DontAllow => deny(store, request_id, now).map(|()| "denied in the dialog".to_string()),
        AllowAnswer::NoAnswer => Ok("no answer in the dialog; left pending".to_string()),
        AllowAnswer::NoDialog(why) => Ok(format!("no dialog ({why}); left pending for `darkmux client approve`")),
    };
    match said {
        Ok(s) => format!("darkmux client serve: pairing request {request_id}: {s}"),
        Err(e) => format!("darkmux client serve: pairing request {request_id}: {e:#}"),
    }
}
