//! Whether each unmanaged endpoint's credential is there. A Keychain item is asked about, never read: #1182.

use crate::{Check, Status};
use darkmux_crew::bounded_command::{run_bounded, Bounded};
use darkmux_types::{CredentialSource, ProfileRegistry};
use std::collections::{BTreeMap, BTreeSet};
use std::process::Command;
use std::time::{Duration, Instant};

const NAME: &str = "unmanaged endpoint credentials";

/// For every item together: the console stops a whole `doctor` at 25 s, and the rest takes 5 to 7. Why: #3781.
const KEYCHAIN_BUDGET: Duration = Duration::from_secs(8);

/// `errSecItemNotFound` (-25300, `security error -25300`) as an exit status, which keeps the low byte.
const ITEM_NOT_FOUND_EXIT: i32 = 44;

pub(crate) fn check_unmanaged_endpoint_credentials() -> Check {
    match darkmux_profiles::profiles::load_registry(None) {
        Ok(r) => credentials_check(&r.registry, KEYCHAIN_BUDGET),
        Err(e) => Check {
            name: NAME.into(),
            status: Status::Warn,
            message: format!("can't check unmanaged endpoint credentials (profile registry load failed: {e:#})"),
            hint: None,
        },
    }
}

fn credentials_check(registry: &ProfileRegistry, budget: Duration) -> Check {
    let mut keychain = KeychainAsker::new(budget);
    let mut seen = BTreeSet::new();
    let found: Vec<Option<Problem>> = registry
        .profiles
        .values()
        .flat_map(|p| &p.models)
        .filter_map(|m| m.endpoint.as_ref())
        .filter_map(|ep| Some((ep.named_id()?, ep.auth.as_ref())))
        .filter(|(id, _)| seen.insert(id.to_string()))
        // The same order the dispatch reads the secret in. Why: #2902.
        .filter_map(|(id, auth)| credential_problem(id, auth?.credential_source(), &mut keychain))
        .collect();
    let checked = found.len();
    render(checked, found.into_iter().flatten().collect())
}

struct Problem {
    text: String,
    remedy: Remedy,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Remedy {
    AddCredential,
    UnlockKeychain,
    NameAVariable,
    RunAgain,
}

impl Remedy {
    fn hint(self) -> String {
        let fixed = match self {
            Self::AddCredential => {
                return format!(
                    "Add the missing credential: copy the API key/secret, then run `{}`, with the item name in \
                     endpoint.auth.keychain (the prompt of `security add-generic-password -w` keeps only 128 characters). \
                     Without it, the FIRST dispatch using that profile model bails loud rather than \
                     failing silently: this check just surfaces it sooner.",
                    darkmux_types::endpoint::store_key_command("<keychain-item-name>")
                )
            }
            Self::UnlockKeychain => {
                "The Keychain did not answer, so nothing is known to be missing. Unlock it (`security unlock-keychain`), \
                 then run `darkmux doctor` again; a dispatch that needs the item fails until it can be read, unless \
                 the endpoint's auth.key_env variable is set."
            }
            Self::NameAVariable => {
                "This machine has no Keychain: name an environment variable that holds the key in endpoint.auth.key_env, \
                 and set it where darkmux runs."
            }
            Self::RunAgain => "The check was interrupted: run `darkmux doctor` again.",
        };
        fixed.to_string()
    }
}

/// `None` for an endpoint that sends no credential; `Some(None)` for one whose credential is there.
fn credential_problem(id: &str, source: CredentialSource, keychain: &mut KeychainAsker) -> Option<Option<Problem>> {
    match source {
        CredentialSource::NoHeader => None,
        CredentialSource::Env(_) => Some(None),
        CredentialSource::Missing { key_env } => {
            let via =
                key_env.map(|v| format!(" (declared env var `{v}` is not set in this environment)")).unwrap_or_default();
            Some(Some(Problem {
                text: format!(
                    "endpoint `{id}`: endpoint.auth.type is set but no credential source resolved: set \
                     endpoint.auth.keychain or export endpoint.auth.key_env{via}"
                ),
                remedy: Remedy::AddCredential,
            }))
        }
        CredentialSource::Keychain(item) => {
            let problem = presence_problem(item, keychain.presence(item));
            Some(problem.map(|(text, remedy)| Problem { text: format!("endpoint `{id}`: {text}"), remedy }))
        }
    }
}

fn presence_problem(item: &str, presence: KeychainPresence) -> Option<(String, Remedy)> {
    Some(match presence {
        KeychainPresence::Present => return None,
        KeychainPresence::Missing => {
            (format!("Keychain item `{item}` not found on this machine"), Remedy::AddCredential)
        }
        KeychainPresence::TimedOut => (
            format!("looking for Keychain item `{item}` timed out (the Keychain may be locked)"),
            Remedy::UnlockKeychain,
        ),
        KeychainPresence::NotAsked => (
            format!("Keychain item `{item}` was not looked for, since the Keychain had stopped answering"),
            Remedy::UnlockKeychain,
        ),
        KeychainPresence::Unreadable(why) => {
            (format!("Keychain item `{item}` could not be read ({why})"), Remedy::UnlockKeychain)
        }
        KeychainPresence::NoKeychain => {
            (format!("Keychain item `{item}` cannot be on this machine, which has no Keychain"), Remedy::NameAVariable)
        }
        KeychainPresence::Interrupted => {
            (format!("looking for Keychain item `{item}` was interrupted"), Remedy::RunAgain)
        }
    })
}

fn render(checked: usize, problems: Vec<Problem>) -> Check {
    let (status, message) = match (checked, problems.is_empty()) {
        (0, _) => (Status::Pass, "no profile models declare a remote endpoint with auth".to_string()),
        (_, true) => (
            Status::Pass,
            format!(
                "{checked} remote-endpoint model(s) checked: all credentials resolved \
                 (Keychain item present, or a declared key_env var set)"
            ),
        ),
        (_, false) => (Status::Warn, problems.iter().map(|p| p.text.as_str()).collect::<Vec<_>>().join("; ")),
    };
    let remedies: BTreeSet<Remedy> = problems.iter().map(|p| p.remedy).collect();
    let hint = remedies.into_iter().map(Remedy::hint).collect::<Vec<_>>().join("\n");
    Check { name: NAME.into(), status, message, hint: Some(hint).filter(|h| !h.is_empty()) }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum KeychainPresence {
    Present,
    Missing,
    TimedOut,
    Interrupted,
    Unreadable(String),
    NoKeychain,
    NotAsked,
}

/// Asks about each item once, under one deadline, and stops asking once the Keychain fails to answer. Why: #3781.
struct KeychainAsker {
    deadline: Instant,
    answered: BTreeMap<String, KeychainPresence>,
    silent: bool,
}

impl KeychainAsker {
    fn new(budget: Duration) -> Self {
        Self { deadline: Instant::now() + budget, answered: BTreeMap::new(), silent: false }
    }

    fn presence(&mut self, item: &str) -> KeychainPresence {
        if let Some(known) = self.answered.get(item) {
            return known.clone();
        }
        let left = self.deadline.saturating_duration_since(Instant::now());
        if self.silent || left.is_zero() {
            return KeychainPresence::NotAsked;
        }
        let presence = keychain_item_presence(item, left);
        self.silent = matches!(presence, KeychainPresence::TimedOut | KeychainPresence::Interrupted);
        self.answered.insert(item.to_string(), presence.clone());
        presence
    }
}

/// Never reads the value. Matches `remote_auth_headers`'s lookup, which names no account. Why: #1182.
fn keychain_item_presence(item: &str, timeout: Duration) -> KeychainPresence {
    let mut cmd = Command::new("security");
    cmd.args(["find-generic-password", "-s", item]);
    match run_bounded(cmd, timeout) {
        Bounded::Finished { success: true, .. } => KeychainPresence::Present,
        Bounded::Finished { code: Some(ITEM_NOT_FOUND_EXIT), .. } => KeychainPresence::Missing,
        Bounded::Finished { code: Some(code), .. } => {
            KeychainPresence::Unreadable(format!("`security` exited with status {code}"))
        }
        Bounded::Finished { code: None, .. } => KeychainPresence::Unreadable("`security` was stopped by a signal".into()),
        Bounded::SpawnFailed(e) => did_not_start(&e),
        Bounded::TimedOut { .. } => KeychainPresence::TimedOut,
        Bounded::Interrupted => KeychainPresence::Interrupted,
    }
}

fn did_not_start(e: &std::io::Error) -> KeychainPresence {
    match e.kind() {
        std::io::ErrorKind::NotFound => KeychainPresence::NoKeychain,
        _ => KeychainPresence::Unreadable(format!("`security` could not run: {e}")),
    }
}

#[cfg(all(test, unix))]
#[path = "checks_credentials_tests.rs"]
mod tests;
