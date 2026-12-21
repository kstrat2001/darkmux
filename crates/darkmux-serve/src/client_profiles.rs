//! What a paired app may run on, from the resolved dispatch target and dispatch's own data-boundary predicate, never the profile's fields.
//! Anything that cannot be read fails closed, so `https://localhost:x@api.example.com/v1` is hosted. Why: #3447.

use darkmux_profiles::engine::availability::{self, Availability, AvailabilityState};
use darkmux_types::config_enum::ConfigEnum;
use darkmux_types::endpoint::{EndpointKind, ManagedBackend};
use serde::Serialize;
use std::collections::HashMap;

/// One profile an app may run on this machine, as `GET /client/profiles`
/// reports it. Read-only: what the registry declares and whether its server
/// answers right now.
#[derive(Debug, Clone, Serialize, PartialEq, schemars::JsonSchema)]
pub struct ClientProfileInfo {
    pub name: String,
    pub description: Option<String>,
    /// The model the role's work would run on (the resolved selection).
    pub model: Option<String>,
    /// `url` (an unmanaged server darkmux only sends to) or the managed
    /// backend's name (`lmstudio`, `tensorfold`, `flint`).
    pub endpoint: String,
    /// For a managed model (LM Studio, a server darkmux starts), a dispatch
    /// can run on it now: its `availability` is `resident` or `startable`,
    /// or `external` for a Flint model rec's own server already serves
    /// (#3574). For a URL server, it answered just now.
    pub reachable: bool,
    /// The model is loaded and serving (`None`: couldn't tell).
    pub loaded: Option<bool>,
    /// Why it couldn't be described (e.g. not in the registry).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// (#3466) Whether darkmux can make the model resident: `resident`,
    /// `startable` (a stopped engine server darkmux would start),
    /// `unavailable`, `external` (a server darkmux only sends to) or
    /// `unknown` (a probe failed or ran out of time), with a reason for the
    /// last two. `reachable` and `loaded` stay for older apps.
    pub availability: Availability,
}

impl ClientProfileInfo {
    pub fn unknown(name: &str, error: String) -> Self {
        ClientProfileInfo {
            name: name.to_string(),
            description: None,
            model: None,
            endpoint: "unknown".into(),
            reachable: false,
            loaded: None,
            availability: Availability::unknown(error.clone()),
            error: Some(error),
        }
    }
}

fn role_named(role_id: &str) -> Result<darkmux_crew::types::Role, String> {
    darkmux_crew::loader::load_roles()
        .map_err(|e| format!("{e:#}"))?
        .into_iter()
        .find(|r| r.id == role_id)
        .ok_or_else(|| format!("no role {role_id} on this machine"))
}

/// A name the registry does not define is refused here: the resolver would fall to `default_profile` (#1054).
fn target_of(
    loaded: &darkmux_profiles::profiles::LoadedRegistry,
    role: &darkmux_crew::types::Role,
    name: &str,
) -> Result<darkmux_crew::target::Target, String> {
    if !loaded.registry.profiles.contains_key(name) {
        return Err(loaded
            .registry
            .quarantine_error_for(name)
            .unwrap_or_else(|| format!("profile {name} is not in this machine's profiles.json")));
    }
    darkmux_crew::target::resolve_in(&loaded.registry, role, Some(name), None, false)
        .and_then(|r| r.require(&role.id, Some(name), &loaded.path))
        .map_err(|e| format!("{e:#}"))
}

/// The data-boundary predicate dispatch itself uses, against the live `default_engine`.
fn target_stays_here(target: &darkmux_crew::target::Target) -> bool {
    !darkmux_types::endpoint::brain_leaves_this_machine(
        target.kind,
        Some(&target.endpoint),
        &darkmux_types::config_access::default_engine(),
    )
}

/// `Err` (so the work is refused) when the role, registry, profile or endpoint cannot be resolved.
pub fn work_stays_here(role_id: &str, name: &str) -> Result<bool, String> {
    let role = role_named(role_id)?;
    let loaded =
        darkmux_profiles::profiles::load_registry_quiet(None).map_err(|e| format!("{e:#}"))?;
    target_of(&loaded, &role, name).map(|t| target_stays_here(&t))
}

struct Selected {
    name: String,
    description: Option<String>,
    model: String,
    declared: darkmux_types::ProfileModel,
    managed: Option<ManagedBackend>,
    url: Option<String>,
}

fn selected(target: darkmux_crew::target::Target) -> Selected {
    let managed = match target.kind {
        EndpointKind::Managed(backend) => Some(backend),
        EndpointKind::Unmanaged => None,
    };
    Selected {
        name: target.profile_name,
        description: target.profile.description,
        model: target.model.id.clone(),
        declared: target.model,
        url: managed.map_or(target.endpoint.url, |_| None),
        managed,
    }
}

fn probe_servers(entries: &[Result<Selected, String>]) -> HashMap<String, bool> {
    let mut urls: Vec<&String> = entries
        .iter()
        .filter_map(|e| e.as_ref().ok().and_then(|s| s.url.as_ref()))
        .collect();
    urls.sort();
    urls.dedup();
    std::thread::scope(|s| {
        let probes: Vec<_> = urls
            .into_iter()
            .map(|url| (url.clone(), s.spawn(move || server_answers(url))))
            .collect();
        probes
            .into_iter()
            .map(|(url, h)| (url, h.join().unwrap_or(false)))
            .collect()
    })
}

fn describe(
    s: Selected,
    up: &HashMap<String, bool>,
    lmstudio_loaded: Option<&Vec<darkmux_types::LoadedModel>>,
    availability: Availability,
) -> ClientProfileInfo {
    // Reachable only when a dispatch can run on it now: an app picking the first that answers must not pick a refused one.
    // A managed model reads `external` only when rec's own server serves it. Why: #3574.
    let can_run = matches!(
        availability.state,
        AvailabilityState::Resident | AvailabilityState::Startable | AvailabilityState::External
    );
    let (endpoint, reachable, loaded) = match (s.managed, &s.url) {
        // An engine server darkmux starts: `loaded` is its availability, from darkmux's server or rec's own (#3574).
        (Some(backend), _) if EndpointKind::Managed(backend).starts_servers() => {
            let state = availability.state;
            let here = (state != AvailabilityState::Unknown).then_some(matches!(
                state,
                AvailabilityState::Resident | AvailabilityState::External
            ));
            (backend.token(), can_run, here)
        }
        // LM Studio reports its residents: its `loaded` keeps its older reading of them.
        (Some(backend), _) => {
            let here = lmstudio_loaded.map(|models| {
                models
                    .iter()
                    .any(|m| m.model == s.model || m.identifier.ends_with(&s.model))
            });
            (backend.token(), can_run, here)
        }
        (None, url) => {
            let answered = url
                .as_ref()
                .and_then(|u| up.get(u))
                .copied()
                .unwrap_or(false);
            ("url", answered, Some(answered))
        }
    };
    ClientProfileInfo {
        name: s.name,
        description: s.description,
        model: Some(s.model),
        endpoint: endpoint.to_string(),
        reachable,
        loaded,
        error: None,
        availability,
    }
}

/// Each distinct server probed once, all at the same time: per profile, 30-odd local profiles took longer than an app waits. Why: #3447.
pub fn describe_profiles(
    role_id: &str,
    names: &[String],
) -> Vec<Result<ClientProfileInfo, String>> {
    let loaded = role_named(role_id).and_then(|role| {
        darkmux_profiles::profiles::load_registry_quiet(None)
            .map(|l| (role, l))
            .map_err(|e| format!("{e:#}"))
    });
    let (role, loaded) = match loaded {
        Ok(rl) => rl,
        Err(e) => return names.iter().map(|_| Err(e.clone())).collect(),
    };
    let entries: Vec<Result<Selected, String>> = names
        .iter()
        .map(|name| target_of(&loaded, &role, name).map(selected))
        .collect();
    let declared: Vec<darkmux_types::ProfileModel> = entries
        .iter()
        .filter_map(|e| e.as_ref().ok().map(|s| s.declared.clone()))
        .collect();
    let (up, listing) = std::thread::scope(|s| {
        let listing = s.spawn(|| {
            availability::list(&declared, darkmux_crew::user_files::dispatch_refusal(None))
        });
        let up = probe_servers(&entries);
        let listing = listing.join().unwrap_or_else(|_| availability::Listing {
            each: declared
                .iter()
                .map(|_| Availability::unknown("the availability probe panicked"))
                .collect(),
            lmstudio_residents: None,
        });
        (up, listing)
    });
    let lmstudio_loaded = listing.lmstudio_residents;
    let mut each = listing.each.into_iter();
    entries
        .into_iter()
        .map(|e| {
            e.map(|s| {
                let a = each.next().expect("one availability per described profile");
                describe(s, &up, lmstudio_loaded.as_ref(), a)
            })
        })
        .collect()
}

#[cfg(test)]
pub(crate) fn describe_profile(role_id: &str, name: &str) -> Result<ClientProfileInfo, String> {
    describe_profiles(role_id, &[name.to_string()]).remove(0)
}

/// Any HTTP answer (401 included: it wants its key) means it is up.
fn server_answers(url: &str) -> bool {
    let probe = format!("{}/models", url.trim_end_matches('/'));
    matches!(
        ureq::get(&probe)
            .timeout(std::time::Duration::from_secs(1))
            .call(),
        Ok(_) | Err(ureq::Error::Status(..))
    )
}
