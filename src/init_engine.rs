//! Which engine `darkmux init` records as `default_engine`: asked of the answering engines, not the OS.
//! Recorded once; a re-run keeps it, so an engine down one morning never moves the machine. Why: #316.

use anyhow::Result;
use darkmux_profiles::engine::{self, Engine};
use darkmux_types::default_engine::{self as default_engine_setting, LMSTUDIO};
use darkmux_types::url_authority::{holds_redacted, redact_url, redact_urls_in};
use darkmux_types::endpoint::{Dialect, EndpointKind, url_names_this_machine};
use std::path::Path;

/// `mlx_lm.server`'s default address (port 8080, confirmed on mlx-lm 0.32.1).
pub const MLX_DEFAULT_URL: &str = "http://127.0.0.1:8080/v1";

/// The dialect an endpoint `init` adds speaks: `max_tokens`, the cap field
/// `mlx_lm.server` reads (the Omarchy guide's `mlx-local` endpoint, too).
const ADDED_DIALECT: &str = "chat-completions-max-tokens";

const NAMED_MODELS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    Lmstudio,
    /// An OpenAI-compatible server at `url` (its `/v1` root), the endpoint
    /// `id` when `profiles.json` already names it, and the ids it lists.
    Server { id: Option<String>, url: String, models: Vec<String> },
}

impl Found {
    fn url(&self) -> Option<&str> {
        match self {
            Found::Server { url, .. } => Some(url),
            _ => None,
        }
    }

    /// Its URL as init prints it.
    fn shown_url(&self) -> Option<String> {
        self.url().map(redact_url)
    }

    fn describe(&self) -> String {
        match self {
            Found::Lmstudio => "LM Studio (`lms ps` answers)".to_string(),
            Found::Server { id, url, models } => {
                let named = id.as_deref().map(|i| format!("endpoint `{i}`, ")).unwrap_or_default();
                format!("{named}{} (lists {})", redact_url(url), count_models(models.len()))
            }
        }
    }
}

fn count_models(n: usize) -> String {
    if n == 1 { "1 model".to_string() } else { format!("{n} models") }
}

pub fn name_models(models: &[String]) -> String {
    let shown: Vec<String> = models.iter().take(NAMED_MODELS).map(|m| format!("`{m}`")).collect();
    let more = models.len().saturating_sub(NAMED_MODELS);
    if more == 0 { shown.join(", ") } else { format!("{} and {more} more", shown.join(", ")) }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum How {
    /// It was the only one answering (or the one `--engine-url` named).
    Only,
    Asked,
    /// Several answered and no choice was made: LM Studio, listed first.
    Default,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The engine was already chosen (`from` config.json or the
    /// `DARKMUX_DEFAULT_ENGINE` variable); `init` kept it.
    Kept { engine: String, from: &'static str },
    /// `found` is this machine's engine. `endpoint` is the id `default_engine`
    /// names (added to `profiles.json` when `added`); `others` also answered.
    Chosen { found: Found, endpoint: Option<String>, added: bool, others: Vec<Found>, how: How },
    NoneAnswering { probed: Vec<String> },
    NotAnswering { url: String, error: String },
    /// Several answered, none of them LM Studio, and there was no terminal to
    /// ask on (or the answer named none of them).
    Undecided { answering: Vec<Found> },
}

impl Outcome {
    /// `written` is false on a dry run or a failed record: the lines then say what would be written.
    pub fn lines(&self, written: bool) -> Vec<String> {
        match self {
            Outcome::Kept { engine, from } => vec![kept_line(engine, from)],
            Outcome::Chosen { found, endpoint, added, others, how } => {
                let mut lines = vec![chosen_line(found, endpoint.as_deref(), *added, *how, written)];
                if !others.is_empty() {
                    let asks = if *how == How::Default && !written { " A run on a terminal asks which." } else { "" };
                    lines.push(format!(
                        "  also answering: {}. `darkmux init --engine-url <url>` records one of these instead.{asks}",
                        others.iter().map(Found::describe).collect::<Vec<_>>().join("; ")
                    ));
                }
                lines
            }
            Outcome::NoneAnswering { probed } => none_answering_lines(probed),
            Outcome::NotAnswering { url, error } => vec![format!(
                "default engine: not changed. Nothing answered `GET /models` at {shown} ({}). Start the server, \
                 then re-run `darkmux init --engine-url {shown}`.",
                redact_urls_in(error),
                shown = redact_url(url)
            )],
            Outcome::Undecided { answering } => vec![format!(
                "default engine: not set. More than one engine answers and there was no choice to record: {}. \
                 {}Re-run `darkmux init --engine-url <url>` with the one this machine should use.",
                answering.iter().map(Found::describe).collect::<Vec<_>>().join("; "),
                if written { "" } else { "A run on a terminal asks which. " }
            )],
        }
    }

    pub fn picked(found: Found) -> Self {
        Outcome::Chosen { found, endpoint: None, added: false, others: Vec::new(), how: How::Asked }
    }

    pub fn was_picked(&self) -> bool {
        matches!(self, Outcome::Chosen { how: How::Asked, .. })
    }

    pub fn url(&self) -> Option<&str> {
        match self {
            Outcome::Chosen { found, .. } => found.url(),
            _ => None,
        }
    }

    pub fn shown_url(&self) -> Option<String> {
        self.url().map(redact_url)
    }

    /// As init prints them.
    pub fn unrecorded_urls(&self, refused: bool) -> Vec<String> {
        match self {
            Outcome::Undecided { answering } => answering.iter().filter_map(Found::shown_url).collect(),
            _ if refused => self.shown_url().into_iter().collect(),
            _ => Vec::new(),
        }
    }

    /// The models the chosen OpenAI-compatible server lists, and the name to
    /// give it in messages; `None` when the engine is LM Studio or unknown.
    pub fn server(&self) -> Option<(String, &[String])> {
        match self {
            Outcome::Chosen { found: Found::Server { id, url, models }, endpoint, .. } => {
                Some((endpoint.clone().or_else(|| id.clone()).unwrap_or_else(|| redact_url(url)), models))
            }
            _ => None,
        }
    }
}

fn chosen_line(found: &Found, endpoint: Option<&str>, added: bool, how: How, written: bool) -> String {
    let how = match how {
        How::Only => "the one answering",
        How::Asked => "chosen",
        How::Default => "listed first; no choice was made",
    };
    let (set, add) = if written { ("set", "added") } else { ("would set", "would be added") };
    match (found, endpoint) {
        (Found::Server { url, .. }, Some(id)) => {
            let added = if added { format!(", endpoint `{id}` {add} to profiles.json") } else { String::new() };
            format!(
                "default engine: `{id}` at {} ({how}; {set} `default_engine` in config.json{added}). It loads \
                 whichever model a request names and does not report what it holds.",
                redact_url(url)
            )
        }
        _ => format!("default engine: LM Studio ({how})."),
    }
}

fn kept_line(engine: &str, from: &str) -> String {
    let back = if engine.trim().eq_ignore_ascii_case(LMSTUDIO) {
        String::new()
    } else {
        format!("; `darkmux config set {} {LMSTUDIO}` goes back to LM Studio", default_engine_setting::KEY)
    };
    format!("default engine: `{engine}` (from {from}; `darkmux init --engine-url <url>` records a server{back})")
}

fn none_answering_lines(probed: &[String]) -> Vec<String> {
    vec![
        format!("default engine: none answering, nothing recorded. Probed: {}.", redact_urls_in(&probed.join(", "))),
        "  the config keeps `lmstudio`: start LM Studio (open the app, or `lms server start`) and it is used. \
         For another engine, start it and record it with `darkmux init --engine-url <url>` (`mlx_lm.server \
         --model <model>` serves on http://127.0.0.1:8080)."
            .to_string(),
    ]
}

/// Asks the engines whether they answer. A trait so tests decide.
pub trait Probe {
    fn lmstudio_answers(&self) -> bool;
    fn served(&self, url: &str) -> Result<Vec<String>>;
    fn well_known(&self) -> Vec<String> {
        vec![MLX_DEFAULT_URL.to_string()]
    }
}

pub struct LiveProbe;

impl Probe for LiveProbe {
    fn lmstudio_answers(&self) -> bool {
        engine::lmstudio().loaded().is_ok()
    }

    fn served(&self, url: &str) -> Result<Vec<String>> {
        if let Some(servers) = test_servers() {
            anyhow::ensure!(servers.iter().any(|s| same_url(s, url)), "not a test server: {}", redact_url(url));
        }
        let catalog = engine::OpenAiCompatible::new(url, url).catalog()?;
        Ok(catalog.into_iter().map(|m| m.model_key).collect())
    }

    fn well_known(&self) -> Vec<String> {
        if let Some(v) = test_servers() {
            return v;
        }
        vec![MLX_DEFAULT_URL.to_string()]
    }
}

/// Set (even empty), the only servers `LiveProbe` reaches, so no test reaches a server this machine runs.
/// A test hook, not an operator knob.
pub const TEST_SERVERS_HOOK: &str = "DARKMUX_TEST_INIT_SERVERS";

fn test_servers() -> Option<Vec<String>> {
    let v = std::env::var(TEST_SERVERS_HOOK).ok()?;
    Some(v.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect())
}

/// Picks one of several answering engines (LM Studio first, when it is one).
pub trait Ask {
    /// The index chosen, or `None` when there is no one to ask or the answer
    /// named none of them.
    fn choose(&mut self, options: &[Found]) -> Option<usize>;
}

/// `writes` says what picking an engine writes, so a pick is the yes. Why: #3962.
pub struct TerminalAsk<'a> {
    pub writes: &'a dyn Fn(&Found) -> Option<String>,
}

impl Ask for TerminalAsk<'_> {
    fn choose(&mut self, options: &[Found]) -> Option<usize> {
        let on_terminal = crate::init_detect::on_a_terminal();
        prompt_choice(on_terminal, options, self.writes, &mut std::io::stdin().lock(), &mut std::io::stderr())
    }
}

/// Nobody to ask, or no line read, is no choice.
pub fn prompt_choice(
    interactive: bool,
    options: &[Found],
    writes: &dyn Fn(&Found) -> Option<String>,
    input: &mut dyn std::io::BufRead,
    out: &mut dyn std::io::Write,
) -> Option<usize> {
    if !interactive {
        return None;
    }
    let _ = writeln!(out, "darkmux init: more than one engine answers on this machine:");
    for (i, f) in options.iter().enumerate() {
        let picking = writes(f).map(|w| format!("; picking it will {w}")).unwrap_or_default();
        // The operator picks by what is shown: strict, so an id or url read
        // from an engine shows every mark and escape as text.
        let _ = writeln!(out, "  {}) {}", i + 1, darkmux_types::user_files::escape_text_strict(&format!("{}{picking}", f.describe())));
    }
    let _ = write!(out, "Which is this machine's engine? (a number; Enter records none): ");
    let _ = out.flush();
    parse_choice(&crate::init_detect::read_answer(input)?, options.len())
}

/// An answer to [`TerminalAsk`]: a number in range is that option, anything else (an empty line too) is none.
pub fn parse_choice(line: &str, n: usize) -> Option<usize> {
    line.trim().parse::<usize>().ok().filter(|i| (1..=n).contains(i)).map(|i| i - 1)
}

/// The `/v1` root an `--engine-url` names: as given, or with `/v1` added when
/// it names only a host.
pub fn engine_url(given: &str) -> std::result::Result<String, String> {
    let given = given.trim().trim_end_matches('/');
    let shown = redact_url(given);
    if holds_redacted(given) {
        return Err(format!("`{shown}` holds a credential darkmux printed as redacted; give the whole URL again"));
    }
    let Some((scheme, rest)) = given.split_once("://") else {
        return Err(format!("`{shown}` is not a URL; give one like {MLX_DEFAULT_URL}"));
    };
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") || rest.is_empty() {
        return Err(format!("`{shown}` is not an http(s) URL; give one like {MLX_DEFAULT_URL}"));
    }
    if darkmux_types::endpoint::url_has_userinfo(given) {
        return Err(format!(
            "`{shown}` cannot be recorded: {}. Give the URL without it, then name the key in that endpoint's `auth` in \
             profiles.json",
            darkmux_types::endpoint::CREDENTIAL_IN_URL
        ));
    }
    Ok(if rest.contains('/') { given.to_string() } else { format!("{given}/v1") })
}

fn same_url(a: &str, b: &str) -> bool {
    a.trim().trim_end_matches('/').eq_ignore_ascii_case(b.trim().trim_end_matches('/'))
}

/// Unmanaged, not the Messages dialect, and a URL naming this machine:
/// a remote server is never this machine's engine.
pub fn local_endpoints(registry_json: &str) -> Vec<(String, String)> {
    let Ok(mut reg) = darkmux_profiles::profiles::parse_registry_lenient(registry_json) else {
        return Vec::new();
    };
    reg.materialize_endpoints();
    reg.endpoints
        .iter()
        .filter_map(|(id, ep)| {
            let url = ep.url.as_deref()?;
            let local = matches!(ep.kind(), Ok(EndpointKind::Unmanaged))
                && ep.resolved_dialect().is_ok_and(|d| d != Dialect::Messages)
                && url_names_this_machine(url);
            local.then(|| (id.clone(), url.to_string()))
        })
        .collect()
}

/// Every engine answering, in the order suggested (LM Studio first), and every
/// address probed. With `explicit`, only that URL is probed.
pub fn detect(
    probe: &dyn Probe,
    registry_json: &str,
    explicit: Option<&str>,
) -> (Vec<Found>, Vec<String>, Option<String>) {
    let known = local_endpoints(registry_json);
    let mut urls: Vec<String> = match explicit {
        Some(u) => vec![u.to_string()],
        None => known.iter().map(|(_, u)| u.clone()).chain(probe.well_known()).collect(),
    };
    let mut seen: Vec<String> = Vec::new();
    urls.retain(|u| {
        let fresh = !seen.iter().any(|s| same_url(s, u));
        seen.push(u.clone());
        fresh
    });
    let mut answering = Vec::new();
    let mut probed = Vec::new();
    let mut last_error = None;
    if explicit.is_none() {
        probed.push(format!("LM Studio (`{} ps`)", darkmux_types::config_access::lms_bin()));
        if probe.lmstudio_answers() {
            answering.push(Found::Lmstudio);
        }
    }
    for url in urls {
        probed.push(url.clone());
        match probe.served(&url) {
            Ok(models) => {
                let id = known.iter().find(|(_, u)| same_url(u, &url)).map(|(i, _)| i.clone());
                answering.push(Found::Server { id, url, models });
            }
            Err(e) => last_error = Some(format!("{e:#}")),
        }
    }
    (answering, probed, last_error)
}

/// Which answering engine to record. `ask` is consulted only when several
/// answer and none was named explicitly.
pub fn decide(
    answering: Vec<Found>,
    probed: Vec<String>,
    explicit: Option<&str>,
    last_error: Option<String>,
    ask: Option<&mut dyn Ask>,
) -> Outcome {
    if let Some(url) = explicit {
        if answering.is_empty() {
            return Outcome::NotAnswering { url: url.to_string(), error: last_error.unwrap_or_default() };
        }
        return chosen(answering, 0, How::Only);
    }
    match answering.len() {
        0 => Outcome::NoneAnswering { probed },
        1 => chosen(answering, 0, How::Only),
        _ => pick_among(answering, ask),
    }
}

fn pick_among(answering: Vec<Found>, ask: Option<&mut dyn Ask>) -> Outcome {
    match ask.and_then(|a| a.choose(&answering)) {
        Some(i) if i < answering.len() => chosen(answering, i, How::Asked),
        _ if answering[0] == Found::Lmstudio => chosen(answering, 0, How::Default),
        _ => Outcome::Undecided { answering },
    }
}

fn chosen(mut all: Vec<Found>, i: usize, how: How) -> Outcome {
    let found = all.remove(i);
    Outcome::Chosen { found, endpoint: None, added: false, others: all, how }
}

/// The endpoint id `init` gives a server it adds: `local-<port>`, or
/// `local-engine` without a port, with `-2`, `-3`… when the id is taken.
pub fn new_endpoint_id(url: &str, taken: &[String]) -> String {
    let authority = url.split_once("://").map_or(url, |(_, r)| r).split('/').next().unwrap_or_default();
    let port = authority.rsplit_once(':').map(|(_, p)| p).filter(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    let base = port.map_or_else(|| "local-engine".to_string(), |p| format!("local-{p}"));
    let mut id = base.clone();
    let mut n = 2;
    while taken.iter().any(|t| t == &id) {
        id = format!("{base}-{n}");
        n += 1;
    }
    id
}

/// Text-level, like every `init` edit of the operator's file; an edit that would not read back is refused.
pub fn add_endpoint(registry_json: &str, id: &str, url: &str) -> std::result::Result<String, String> {
    let q = |s: &str| serde_json::to_string(s).expect("a string serializes");
    let entry = format!("{}: {{ \"url\": {}, \"dialect\": \"{ADDED_DIALECT}\" }}", q(id), q(url));
    let out = match endpoints_open_brace(registry_json) {
        Some(open) => {
            let empty = registry_json[open + 1..].trim_start().starts_with('}');
            let sep = if empty { "\n  " } else { "," };
            format!("{}\n    {entry}{sep}{}", &registry_json[..=open], &registry_json[open + 1..])
        }
        None => {
            let root = registry_json.find('{').ok_or("the registry is not a JSON object")?;
            format!(
                "{}\n  \"endpoints\": {{\n    {entry}\n  }},{}",
                &registry_json[..=root],
                &registry_json[root + 1..]
            )
        }
    };
    let back: serde_json::Value =
        serde_json::from_str(&out).map_err(|e| format!("adding endpoint `{id}` would not parse ({e})"))?;
    if back.pointer(&format!("/endpoints/{id}/url")).and_then(|v| v.as_str()) != Some(url) {
        return Err(format!("adding endpoint `{id}` did not read back as written"));
    }
    Ok(out)
}

/// The key appears only at the top level (a model names its `"endpoint"`), so the first match is it.
fn endpoints_open_brace(text: &str) -> Option<usize> {
    let key = "\"endpoints\"";
    let mut from = 0;
    while let Some(i) = text[from..].find(key) {
        let after = from + i + key.len();
        let rest = text[after..].trim_start();
        if let Some(value) = rest.strip_prefix(':') {
            let value_trim = value.trim_start();
            if value_trim.starts_with('{') {
                return Some(text.len() - value_trim.len());
            }
        }
        from = after;
    }
    None
}

pub const FROM_ENV: &str = default_engine_setting::ENV;

/// Read from the file: `init` may run before any config tier is loaded.
pub fn configured(config_path: &Path) -> (String, &'static str) {
    if let Ok(v) = std::env::var(default_engine_setting::ENV) {
        if !v.trim().is_empty() {
            return (v, FROM_ENV);
        }
    }
    let engine = std::fs::read_to_string(config_path)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v.get(default_engine_setting::KEY)?.as_str().map(str::to_string))
        .unwrap_or_else(|| LMSTUDIO.to_string());
    (engine, "config.json")
}

/// Only while nothing chose an engine: a tuned registry or a recorded engine is never moved by one
/// that is down one morning. Why: #316.
pub fn may_detect(registry_json: &str, engine: &str, from: &str) -> bool {
    from != FROM_ENV
        && engine.trim().eq_ignore_ascii_case(LMSTUDIO)
        && crate::init::has_placeholder_slot(registry_json)
}

/// Checked before anything is written: the variable overrides config.json, `DARKMUX_PROFILES` points
/// elsewhere, or the setting would not resolve against the new registry.
pub fn record_blocker(new_registry: &str, id: &str, registry_path: &Path) -> Option<String> {
    if let Ok(v) = std::env::var(default_engine_setting::ENV).map(|v| v.trim().to_string()) {
        if !v.is_empty() {
            return Some(format!(
                "{FROM_ENV}=`{v}` is set and overrides config.json; unset it, then re-run `darkmux init`."
            ));
        }
    }
    if let Ok(p) = std::env::var("DARKMUX_PROFILES") {
        if !p.trim().is_empty() && !same_file(Path::new(p.trim()), registry_path) {
            return Some(format!(
                "DARKMUX_PROFILES points dispatch at {}, not at {}, the registry init writes; unset it, or add \
                 the endpoint there by hand.",
                p.trim(),
                registry_path.display()
            ));
        }
    }
    let reg = match darkmux_profiles::profiles::parse_registry_lenient(new_registry) {
        Ok(mut r) => {
            r.materialize_endpoints();
            r
        }
        Err(e) => return Some(format!("the registry would not load ({e:#})")),
    };
    default_engine_setting::resolve(id, darkmux_types::config_access::Source::Config, &reg)
        .err()
        .map(|e| format!("`{id}` would not resolve: {}", e.problem))
}

/// Resolved (macOS `/tmp` is a link), else by spelling: the registry may not exist yet on a dry run.
fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

pub fn endpoint_url(registry_json: &str, id: &str) -> Option<String> {
    let mut reg = darkmux_profiles::profiles::parse_registry_lenient(registry_json).ok()?;
    reg.materialize_endpoints();
    reg.endpoints.get(id)?.url.clone()
}

/// `Err` names why nothing could be recorded.
pub fn plan_record(outcome: &mut Outcome, registry_json: &str) -> std::result::Result<Option<String>, String> {
    let Outcome::Chosen { found: Found::Server { id, url, .. }, endpoint, added, .. } = outcome else {
        return Ok(None);
    };
    if let Some(existing) = id.clone() {
        *endpoint = Some(existing);
        return Ok(None);
    }
    let taken: Vec<String> = darkmux_profiles::profiles::parse_registry_lenient(registry_json)
        .map(|r| r.endpoints.keys().cloned().collect())
        .unwrap_or_default();
    let new_id = new_endpoint_id(url, &taken);
    let text = add_endpoint(registry_json, &new_id, url)?;
    *endpoint = Some(new_id);
    *added = true;
    Ok(Some(text))
}

#[cfg(test)]
#[path = "init_engine_tests.rs"]
mod tests;
