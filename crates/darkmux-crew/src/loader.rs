//! Loads roles, crews, missions and phases by id: the user dir first, then the built-ins.

use crate::state_file::{parse_state, StateKind};
use crate::types::*;
use darkmux_types::paths::{resolve, ResolveScope};
use anyhow::{Context, Result};
use std::collections::BTreeMap;
#[cfg(test)]
use std::env;
use std::fs;
use std::path::PathBuf;

/// The radio interpreter's routing role id, one constant so the role table, the radio dispatch and the
/// utility-job definition name the same role (#1698, #2914).
pub const RADIO_ROUTER_ROLE_ID: &str = "radio-router";

/// The radio answering seat's role id: the one role whose persona a fleet job may ask a peer to build.
pub const RADIO_HOST_ROLE_ID: &str = "radio-host";

pub(crate) const BUILTIN_ROLES: &[(&str, &str)] = &[
    ("coder", include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/roles/coder.json"))),
    ("code-reviewer", include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/roles/code-reviewer.json"))),
    ("crawler", include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/roles/crawler.json"))),
    ("reviewer", include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/roles/reviewer.json"))),
    // Tool-less PR reviewer for CI; an empty tool palette by design.
    ("pr-reviewer", include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/roles/pr-reviewer.json"))),
    // (#1196) An explicit allow-list, since an empty palette means the whole catalog (#1197), and no output_schema:
    // schema plus tools makes the model fabricate.
    ("tool-bench", include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/roles/tool-bench.json"))),
    ("analyst", include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/roles/analyst.json"))),
    // (#3682) Read-only: with no write or edit, it runs with its workspace mounted read-only.
    ("researcher", include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/roles/researcher.json"))),
    ("advisor", include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/roles/advisor.json"))),
    ("design-reviewer", include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/roles/design-reviewer.json"))),
    ("test-designer", include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/roles/test-designer.json"))),
    (RADIO_ROUTER_ROLE_ID, include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/roles/radio-router.json"))),
    ("radio-host", include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/roles/radio-host.json"))),
];

pub(crate) const BUILTIN_SKILLS: &[(&str, &str)] = &[
    ("coding", include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/skills/coding.json"))),
    ("test-designing", include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/skills/test-designing.json"))),
    ("code-reviewing", include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/skills/code-reviewing.json"))),
    ("analyzing", include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/skills/analyzing.json"))),
    ("lab-running", include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/skills/lab-running.json"))),
    ("design-reviewing", include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/skills/design-reviewing.json"))),
];

/// Role system prompts, the fallback when no `<root>/roles/<id>.md` exists: one per `BUILTIN_ROLES` entry,
/// which doctor's `crew_role_prompt_coverage` checks.
pub(crate) const BUILTIN_ROLE_PROMPTS: &[(&str, &str)] = &[
    ("coder", include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/roles/coder.md"))),
    ("code-reviewer", include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/roles/code-reviewer.md"))),
    ("crawler", include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/roles/crawler.md"))),
    ("reviewer", include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/roles/reviewer.md"))),
    ("pr-reviewer", include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/roles/pr-reviewer.md"))),
    ("tool-bench", include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/roles/tool-bench.md"))),
    // (#1698) Frozen model-facing text (contract 6), byte-locked by
    // `radio::tests::radio_router_role_prompt_matches_frozen_golden`.
    (RADIO_ROUTER_ROLE_ID, include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/roles/radio-router.md"))),
    // (#1698) Frozen persona template (contract 6); its `{{humor}}` is filled at assembly, never by the loader.
    // Byte-locked by `radio_answer::tests::radio_host_role_prompt_matches_frozen_golden`.
    ("radio-host", include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/roles/radio-host.md"))),
    ("analyst", include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/roles/analyst.md"))),
    ("researcher", include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/roles/researcher.md"))),
    ("advisor", include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/roles/advisor.md"))),
    ("design-reviewer", include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/roles/design-reviewer.md"))),
    ("test-designer", include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/roles/test-designer.md"))),
];

/// (#425) Prepended to specialist role prompts at dispatch; utility roles run no agent loop and skip it.
pub(crate) const AUTONOMOUS_DISPATCH_PREAMBLE: &str =
    include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/AUTONOMOUS_DISPATCH_PREAMBLE.md"));

/// The operator's override of the autonomous-dispatch preamble, a file directly
/// under the darkmux root.
pub const PREAMBLE_OVERRIDE_FILE: &str = "AUTONOMOUS_DISPATCH_PREAMBLE.md";

/// (#425) The operator's `<root>/AUTONOMOUS_DISPATCH_PREAMBLE.md` wins over the embedded default.
pub(crate) fn load_autonomous_dispatch_preamble() -> String {
    resolve_autonomous_dispatch_preamble().0
}

/// (#3363) [`load_autonomous_dispatch_preamble`], and whether the operator's
/// override supplied it, which a dispatch records.
pub(crate) fn resolve_autonomous_dispatch_preamble() -> (String, bool) {
    let user_path = user_state_root().join(PREAMBLE_OVERRIDE_FILE);
    if user_path.is_file() {
        if let Ok(content) = fs::read_to_string(&user_path) {
            return (content, true);
        }
    }
    (AUTONOMOUS_DISPATCH_PREAMBLE.to_string(), false)
}

pub fn builtin_roles_ids() -> Vec<&'static str> {
    BUILTIN_ROLES.iter().map(|(id, _)| *id).collect()
}

pub fn builtin_role_prompt_ids() -> Vec<&'static str> {
    BUILTIN_ROLE_PROMPTS.iter().map(|(id, _)| *id).collect()
}

const BUILTIN_MISSIONS: &[(&str, &str)] = &[];

const BUILTIN_PHASES: &[(&str, &str)] = &[];

/// The darkmux root itself (`DARKMUX_HOME` when set, else `~/.darkmux`); every user-state dir lives under it.
pub fn user_state_root() -> PathBuf {
    resolve(ResolveScope::ForceUser).root
}

/// A user-state subdirectory; the old `<root>/crew/<subdir>/` layout is not read.
fn user_subdir(subdir: &str) -> PathBuf {
    user_state_root().join(subdir)
}

pub(crate) fn roles_dir() -> PathBuf {
    user_subdir("roles")
}

/// For doctor's leftover-role checks (#2912, #2913).
pub fn user_roles_dir() -> PathBuf {
    roles_dir()
}

/// (#2912) The user-tier manifest declaring `role_id`, or `None` for a builtin-only role. The body `id` is
/// authoritative (#892), so a misnamed file is still found.
pub fn user_role_manifest_path(role_id: &str) -> Option<PathBuf> {
    user_manifest_path(&roles_dir(), role_id)
}

pub(crate) fn user_skill_manifest_path(skill_id: &str) -> Option<PathBuf> {
    user_manifest_path(&skills_dir(), skill_id)
}

/// The file named after the id wins, then the first by name.
fn user_manifest_path(dir: &std::path::Path, id: &str) -> Option<PathBuf> {
    #[derive(serde::Deserialize)]
    struct IdOnly {
        id: String,
    }
    let id_of = |p: &std::path::Path| read_json::<IdOnly>(p).ok().map(|r| r.id);
    let direct = dir.join(format!("{id}.json"));
    if direct.is_file() && id_of(&direct).as_deref() == Some(id) {
        return Some(direct);
    }
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file() && p.extension().is_some_and(|x| x == "json"))
        .collect();
    entries.sort();
    entries.into_iter().find(|p| id_of(p).as_deref() == Some(id))
}

pub fn missions_dir() -> PathBuf {
    user_subdir("missions")
}

pub fn phases_dir() -> PathBuf {
    user_subdir("phases")
}

pub(crate) fn crews_dir() -> PathBuf {
    user_subdir("crews")
}

pub(crate) fn skills_dir() -> PathBuf {
    user_subdir("skills")
}

/// (#1284) The top tier of `mission_config::load`'s user, on-disk, embedded resolution.
pub fn mission_configs_dir() -> PathBuf {
    user_state_root().join("mission-configs")
}

/// A role's system prompt: `<root>/roles/<role-id>.md`, then `BUILTIN_ROLE_PROMPTS`.
pub(crate) fn load_role_prompt(role_id: &str) -> Option<String> {
    let user_path = roles_dir().join(format!("{role_id}.md"));
    if user_path.is_file() {
        if let Ok(content) = fs::read_to_string(&user_path) {
            return Some(content);
        }
    }
    for (id, content) in BUILTIN_ROLE_PROMPTS {
        if *id == role_id {
            return Some((*content).to_string());
        }
    }
    None
}

/// (#1550) Honors an explicit `Role.prompt_path` first, then the conventional search; an unreadable one falls
/// through, and says so.
pub(crate) fn load_role_prompt_for(role: &Role) -> Option<String> {
    if let Some(p) = &role.prompt_path {
        match fs::read_to_string(p) {
            Ok(content) => return Some(content),
            // (#1550) Say so: a silent fall-through dispatches the embedded prompt while `role show` displays the path.
            Err(e) => eprintln!(
                "darkmux: role `{}` declares prompt_path `{}` but it could not be read \
                 ({e}); falling back to the conventional prompt for `{}`",
                role.id,
                p.display(),
                role.id
            ),
        }
    }
    load_role_prompt(&role.id)
}

/// Public accessor for [`load_role_prompt`], for callers outside the crate that need the raw prompt text.
pub fn role_prompt(role_id: &str) -> Option<String> {
    load_role_prompt(role_id)
}

/// (#906) Caps a manifest file: a multi-MB one is corrupt or hostile. The same cap the unknown-key gate uses.
const MAX_MANIFEST_BYTES: u64 = darkmux_types::user_files::MAX_USER_FILE_BYTES;

fn read_json<T: serde::de::DeserializeOwned>(path: &std::path::Path) -> Result<T> {
    if let Ok(meta) = fs::metadata(path) {
        if meta.len() > MAX_MANIFEST_BYTES {
            anyhow::bail!(
                "manifest at {} is {} bytes — exceeds the {MAX_MANIFEST_BYTES} byte cap; \
                 refusing to parse (corrupt or hostile manifest?)",
                path.display(),
                meta.len()
            );
        }
    }
    let raw = fs::read_to_string(path)
        .with_context(|| format!("reading manifest at {}", path.display()))?;
    serde_json::from_str(&raw)
        .with_context(|| format!("parsing JSON at {}", path.display()))
}

fn read_all_roles(dir: &std::path::Path) -> Result<Vec<(String, Role)>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut results = Vec::new();
    let entries = fs::read_dir(dir)
        .with_context(|| format!("reading directory {}", dir.display()))?;
    for entry in entries {
        let path = match entry {
            Ok(e) => e.path(),
            Err(_) => continue,
        };
        if !path.is_file() { continue; }
        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n,
            None => continue,
        };
        if !name.ends_with(".json") { continue; }
        // Why: #892. `strip_suffix` removes one ".json"; `trim_end_matches` would strip `foo.json.json` to `foo`.
        let stem = name.strip_suffix(".json").unwrap_or(name);
        match read_json::<Role>(&path) {
            Ok(role) => {
                // The body `id` is authoritative; a filename stem that disagrees is warned about. Why: #892.
                if role.id != stem {
                    eprintln!(
                        "warning: role manifest {path:?} is filed as '{stem}.json' but its id is \
                         '{}' — the id field wins; rename the file to '{}.json' to avoid confusion",
                        role.id, role.id
                    );
                }
                results.push((role.id.clone(), role));
            }
            Err(e) => eprintln!("warning: failed to load role {path:?}: {e}"),
        }
    }
    Ok(results)
}

fn read_all_json<T: serde::de::DeserializeOwned>(dir: &std::path::Path) -> Result<Vec<(String, T)>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut results = Vec::new();
    let entries = fs::read_dir(dir)
        .with_context(|| format!("reading directory {}", dir.display()))?;
    for entry in entries {
        let path = match entry {
            Ok(e) => e.path(),
            Err(_) => continue,
        };
        if !path.is_file() { continue; }
        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n,
            None => continue,
        };
        if !name.ends_with(".json") { continue; }
        let id = name.strip_suffix(".json").unwrap_or(name).to_string();
        match read_json::<T>(&path) {
            Ok(val) => results.push((id, val)),
            Err(e) => eprintln!("warning: failed to load {path:?}: {e}"),
        }
    }
    Ok(results)
}

/// (#2268) One builtin role as embedded, with no user tier, for tests about the shipped manifest: an
/// operator's override would flip a test through `load_roles()`.
#[cfg(test)]
pub(crate) fn builtin_role(id: &str) -> Result<Option<Role>> {
    BUILTIN_ROLES
        .iter()
        .find(|(bid, _)| *bid == id)
        .map(|(_, json)| {
            serde_json::from_str::<Role>(json)
                .with_context(|| format!("builtin role `{id}` failed to parse"))
        })
        .transpose()
}

/// User roles first, then the built-ins fill the rest; `DARKMUX_HOME` relocates the root.
pub fn load_roles() -> Result<Vec<Role>> {
    let roles_dir = roles_dir();

    let mut map: BTreeMap<String, Role> = BTreeMap::new();
    for (_id, role) in read_all_roles(&roles_dir)? {
        validate_role_family(&role, RoleSource::User)?;
        map.insert(role.id.clone(), role);
    }

    for (id, json) in BUILTIN_ROLES {
        match serde_json::from_str::<Role>(json) {
            Ok(role) => {
                // Builtins get the same validation, so a builtin drifting to an unknown family fails loudly.
                validate_role_family(&role, RoleSource::Builtin)?;
                map.entry(id.to_string()).or_insert(role);
            }
            Err(e) => eprintln!("warning: failed to parse builtin role \"{id}\": {e}"),
        }
    }

    Ok(map.into_values().map(|mut role| {
        let md_path = roles_dir.join(format!("{}.md", role.id));
        if md_path.is_file() {
            role.prompt_path = Some(md_path);
        } else if let Some(_p) = &role.prompt_path {
        } else {
            role.prompt_path = None;
        }
        role
    }).collect())
}

/// Where a role came from, for `validate_role_family`'s repair hint: a file path, or "file an issue" for a builtin.
#[derive(Debug, Clone, Copy)]
pub(crate) enum RoleSource {
    User,
    /// (#3363) An eval's `roles/<id>.json` (in its `eval_dir`, or a legacy
    /// eval's root), which the caller names.
    Eval,
    Builtin,
}

/// (#590) `role_family` is `specialist`, `utility` or absent (specialist). Anything else fails loudly: a silent
/// misclassification is the bug a validated axis prevents.
pub(crate) fn validate_role_family(role: &Role, source: RoleSource) -> Result<()> {
    match role.role_family.as_deref() {
        None | Some("specialist") | Some("utility") => Ok(()),
        Some(other) => Err(match source {
            RoleSource::User => anyhow::anyhow!(
                "role `{}` has `role_family: \"{}\"`, which is not a recognized family. \
                 Valid values are \"specialist\" (works the mission/phases) or \"utility\" \
                 (supports the runtime outside mission scope); omit the field to default to \
                 \"specialist\". Update your role manifest at `{}/{}.json`.",
                role.id,
                other,
                roles_dir().display(),
                role.id
            ),
            RoleSource::Eval => anyhow::anyhow!(
                "role `{}` has `role_family: \"{}\"`, which is not a recognized family. \
                 Valid values are \"specialist\" or \"utility\"; omit the field to default to \
                 \"specialist\". Update the eval's role manifest.",
                role.id,
                other
            ),
            RoleSource::Builtin => anyhow::anyhow!(
                "internal regression: builtin role `{}` declares an unrecognized \
                 `role_family: \"{}\"` (valid: \"specialist\" / \"utility\"). Please file an \
                 issue at https://github.com/kstrat2001/darkmux/issues with the role id \
                 (`{}`) and your darkmux version (`darkmux --version`).",
                role.id, other, role.id
            ),
        }),
    }
}

/// Each crew and its file, the one that wins a shared id first ([`user_manifest_path`]'s rule). Why: #3798.
pub(crate) fn load_crews() -> Result<Vec<(PathBuf, Crew)>> {
    let dir = crews_dir();
    let mut crews = read_all_json::<Crew>(&dir)?;
    crews.sort_by(|(a, x), (b, y)| (*a != x.id, a).cmp(&(*b != y.id, b)));
    Ok(crews.into_iter().map(|(stem, c)| (dir.join(format!("{stem}.json")), c)).collect())
}

/// Each `<root>/missions/<id>/mission.json`; a plain file there is skipped, and doctor fails a pre-#148 flat one.
pub fn load_missions() -> Result<Vec<Mission>> {
    let mut warnings = Vec::new();
    let missions = read_missions(&mut warnings);
    say_once(&warnings);
    missions
}

/// [`load_missions`] without the saying: every mission it refused is a line in
/// `warnings`.
fn read_missions(warnings: &mut Vec<String>) -> Result<Vec<Mission>> {
    use crate::lifecycle;
    let missions_root = missions_dir();
    if !missions_root.is_dir() {
        return Ok(Vec::new());
    }
    let mut map: BTreeMap<String, Mission> = BTreeMap::new();
    for entry in fs::read_dir(&missions_root)
        .with_context(|| format!("reading {}", missions_root.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let mission_id = match path.file_name().and_then(|s| s.to_str()) {
            Some(s) => s.to_string(),
            None => continue,
        };
        let mission_file = lifecycle::mission_path(&mission_id);
        if !mission_file.is_file() {
            continue;
        }
        let Some(text) = read_state_text(&mission_file, "mission", warnings) else { continue };
        match parse_state::<Mission>(StateKind::Mission, &mission_file, &text) {
            Ok(m) => { map.insert(m.id.clone(), m); }
            Err(e) => warnings.push(format!("warning: failed to read mission: {e:#}")),
        }
    }

    for (id, json) in BUILTIN_MISSIONS {
        match serde_json::from_str::<Mission>(json) {
            Ok(m) => { map.entry(id.to_string()).or_insert(m); }
            Err(e) => eprintln!("warning: failed to parse builtin mission \"{id}\": {e}"),
        }
    }

    let mut out: Vec<Mission> = map.into_values().collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

/// A file that cannot be read or is not UTF-8 is a warning and `None`, so one bad file never fails every verb
/// that loads missions (#3799).
fn read_state_text(path: &std::path::Path, what: &str, warnings: &mut Vec<String>) -> Option<String> {
    match fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(e) => {
            warnings.push(format!("warning: failed to read {what}: reading {}: {e}", path.display()));
            None
        }
    }
}

/// Says each warning once per process: the serve daemon loads missions and phases on every poll.
fn say_once(warnings: &[String]) -> usize {
    warnings
        .iter()
        .filter(|line| crate::budget::first_refusal(line))
        .inspect(|line| eprintln!("{line}"))
        .count()
}

/// Every `<root>/missions/<mission-id>/phases/*.json`; each phase carries its own `mission_id`.
pub fn load_phases() -> Result<Vec<Phase>> {
    let mut warnings = Vec::new();
    let phases = read_phases(&mut warnings);
    say_once(&warnings);
    phases
}

/// Reads one mission's phase files into `map`, keyed by `(mission_id, phase_id)`; a bad file is a warning.
fn read_mission_phases(
    mission_id: &str,
    map: &mut BTreeMap<(String, String), Phase>,
    warnings: &mut Vec<String>,
) -> Result<()> {
    let phases_dir = crate::lifecycle::phases_dir(mission_id);
    if !phases_dir.is_dir() {
        return Ok(());
    }
    for phase_entry in fs::read_dir(&phases_dir)
        .with_context(|| format!("reading {}", phases_dir.display()))?
    {
        let phase_path = phase_entry?.path();
        if !phase_path.is_file() || phase_path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Some(text) = read_state_text(&phase_path, "phase", warnings) else { continue };
        match parse_state::<Phase>(StateKind::Phase, &phase_path, &text) {
            Ok(s) => { map.insert((s.mission_id.clone(), s.id.clone()), s); }
            Err(e) => warnings.push(format!("warning: failed to read phase: {e:#}")),
        }
    }
    Ok(())
}

/// [`load_phases`] without the saying: every phase file it refused is a line
/// in `warnings`.
fn read_phases(warnings: &mut Vec<String>) -> Result<Vec<Phase>> {
    let missions_root = missions_dir();
    if !missions_root.is_dir() {
        return Ok(Vec::new());
    }
    // Keyed by (mission_id, phase_id): the same phase id may recur across missions (#148).
    let mut map: BTreeMap<(String, String), Phase> = BTreeMap::new();
    for entry in fs::read_dir(&missions_root)
        .with_context(|| format!("reading {}", missions_root.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let mission_id = match path.file_name().and_then(|s| s.to_str()) {
            Some(s) => s.to_string(),
            None => continue,
        };
        read_mission_phases(&mission_id, &mut map, warnings)?;
    }

    for (_id, json) in BUILTIN_PHASES {
        match serde_json::from_str::<Phase>(json) {
            Ok(s) => { map.entry((s.mission_id.clone(), s.id.clone())).or_insert(s); }
            Err(e) => eprintln!("warning: failed to parse builtin phase \"{_id}\": {e}"),
        }
    }

    let mut out: Vec<Phase> = map.into_values().collect();
    out.sort_by(|a, b| (&a.mission_id, &a.id).cmp(&(&b.mission_id, &b.id)));
    Ok(out)
}

pub(crate) fn load_skills() -> Result<Vec<Skill>> {
    let user_dir = skills_dir();
    let mut map: BTreeMap<String, Skill> = read_all_json::<Skill>(&user_dir)?
        .into_iter()
        .map(|(stem, skill)| {
            // Why: #892. Key on the body id, so a misnamed user skill still overrides the builtin of the same id.
            if skill.id != stem {
                eprintln!(
                    "warning: skill manifest '{stem}.json' has id '{}' — the id field wins; \
                     rename the file to '{}.json' to avoid confusion",
                    skill.id, skill.id
                );
            }
            (skill.id.clone(), skill)
        })
        .collect();

    for (id, json) in BUILTIN_SKILLS {
        match serde_json::from_str::<Skill>(json) {
            Ok(c) => { map.entry(id.to_string()).or_insert(c); }
            Err(e) => eprintln!("warning: failed to parse builtin skill \"{id}\": {e}"),
        }
    }

    Ok(map.into_values().collect())
}


#[cfg(test)]
#[path = "loader_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "loader_load_per_mission_tests.rs"]
mod load_per_mission_tests;
