//! The answering seat, dispatched only when the router refuses. Wall 5: it has no hands; every fact it can cite is
//! gathered zero-model by [`assemble_grounding`] before its one tool-less call. Why: #1698.

use crate::crew::radio_persona::{answer_token_cap, answering_system_prompt};
use crate::radio::{CatalogEntry, RadioSurface};
use anyhow::{Context, Result};
use std::collections::VecDeque;


/// Process-RAM only, dies with the process, deliberately. Why: #1698.
#[derive(Debug, Clone)]
pub struct ShelfEntry {
    pub command: String,
    pub args: String,
    pub rendered: String,
    pub timestamp_unix: u64,
}

/// Why: #1698.
pub const SHELF_CAPACITY: usize = 3;

/// Written on every command execution, read only by [`assemble_grounding`]. The CLI has no persistent session, so
/// it always answers against an empty shelf. Why: #1698.
#[derive(Debug, Clone, Default)]
pub struct ArtifactShelf {
    entries: VecDeque<ShelfEntry>,
}

impl ArtifactShelf {
    pub fn push(&mut self, entry: ShelfEntry) {
        self.entries.push_back(entry);
        while self.entries.len() > SHELF_CAPACITY {
            self.entries.pop_front();
        }
    }

    /// Oldest first, the order [`Sections::render`] renders in.
    pub fn entries(&self) -> impl Iterator<Item = &ShelfEntry> {
        self.entries.iter()
    }
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The one construction site both `acp.rs` call sites use. Truncates at write time: sessions are never evicted
/// and the process is long-lived, so an assembly-only cap would let RAM grow. Why: #1698.
pub fn shelf_entry(command: &str, args: &str, rendered: &str) -> ShelfEntry {
    ShelfEntry {
        command: command.to_string(),
        args: args.to_string(),
        rendered: truncate_chars(rendered, SHELF_ENTRY_CAP_CHARS),
        timestamp_unix: now_unix(),
    }
}

// Char-based caps at about 4 chars per token, no tokenizer dependency; the issue's numbers are token targets. Why: #1698.

const CATALOG_CAP_CHARS: usize = 3_200;
const CONFIG_CAP_CHARS: usize = 3_200;
const BOARD_CAP_CHARS: usize = 1_600;
pub(crate) const FLEET_CAP_CHARS: usize = 4_000;
/// Sized from `radio_index`'s cap test with headroom; the largest section, and the last generic one dropped. Why: #2043.
pub const VERB_INDEX_CAP_CHARS: usize = 16_000;
const SHELF_ENTRY_CAP_CHARS: usize = 6_000;
const DEEP_ARTIFACT_CAP_CHARS: usize = 6_000;
/// Excludes the persona system prompt and the user's own question. Why: #1698.
const HARD_CAP_CHARS: usize = 40_000;

pub(crate) fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars).collect();
    out.push_str(" …[truncated]");
    out
}

#[derive(Debug, Clone, Default)]
struct Sections {
    /// Never dropped by the budget: a few dozen characters, and the one fact that decides which command syntax is real. Why: #1861.
    surface: Option<String>,
    catalog: Option<String>,
    config: Option<String>,
    board: Option<String>,
    /// Machine-local scope only.
    fleet: Option<String>,
    help: Option<String>,
    shelf: Vec<String>,
    deep_artifact: Option<String>,
}

impl Sections {
    fn total_chars(&self) -> usize {
        [&self.surface, &self.catalog, &self.config, &self.board, &self.fleet, &self.help, &self.deep_artifact]
            .into_iter()
            .flatten()
            .map(|s| s.chars().count())
            .sum::<usize>()
            + self.shelf.iter().map(|s| s.chars().count()).sum::<usize>()
    }

    /// Drop order: shelf (oldest first), board, fleet, help, deep artifact, config, catalog. The per-section caps
    /// together exceed the hard cap, so a full shelf and a named artifact reach it. Why: #1698, #3733.
    fn enforce_budget(&mut self) {
        while self.total_chars() > HARD_CAP_CHARS {
            // Radio is interactive help, so "how do I" grounding outlives "what am I working on"; a named artifact outlives all three.
            if !self.shelf.is_empty() {
                self.shelf.remove(0);
                continue;
            }
            if self.board.take().is_some() {
                continue;
            }
            if self.fleet.take().is_some() {
                continue;
            }
            if self.help.take().is_some() {
                continue;
            }
            if self.deep_artifact.take().is_some() {
                continue;
            }
            if self.config.take().is_some() {
                continue;
            }
            if self.catalog.take().is_some() {
                continue;
            }
            break;
        }
    }

    fn render(&self) -> String {
        let mut out = String::new();
        if let Some(s) = &self.surface {
            out.push_str(s);
            out.push('\n');
        }
        if let Some(c) = &self.catalog {
            out.push_str("Available commands:\n");
            out.push_str(c);
            out.push('\n');
        }
        if let Some(c) = &self.config {
            out.push_str("\nCurrent config (darkmux config list):\n");
            out.push_str(c);
            out.push('\n');
        }
        if let Some(b) = &self.board {
            out.push_str("\nMission board summary:\n");
            out.push_str(b);
            out.push('\n');
        }
        if let Some(f) = &self.fleet {
            out.push_str("\nFleet (the user's machines running darkmux):\n");
            out.push_str(f);
        }
        if let Some(h) = &self.help {
            out.push_str(
                "\ndarkmux command index (every runnable verb, its options, one line each; \
                 when the answer is a command, name it exactly as listed here):\n",
            );
            out.push_str(h);
            out.push('\n');
        }
        if !self.shelf.is_empty() {
            out.push_str("\nRecent command outputs this session (oldest first):\n");
            for (i, s) in self.shelf.iter().enumerate() {
                out.push_str(&format!("--- shelf entry {} ---\n", i + 1));
                out.push_str(s);
                out.push('\n');
            }
        }
        if let Some(a) = &self.deep_artifact {
            out.push_str("\nDeep artifact (named in the user's message):\n");
            out.push_str(a);
            out.push('\n');
        }
        out
    }
}

fn render_catalog_block(catalog: &[CatalogEntry]) -> String {
    let mut out = String::new();
    for entry in catalog {
        out.push_str("- ");
        out.push_str(&entry.id);
        out.push_str(": ");
        out.push_str(&entry.description);
        if let Some(hint) = &entry.hint {
            out.push_str(" (hint: ");
            out.push_str(hint);
            out.push(')');
        }
        out.push('\n');
    }
    truncate_chars(&out, CATALOG_CAP_CHARS)
}

fn render_config_block(cfg_json: &str) -> String {
    truncate_chars(cfg_json, CONFIG_CAP_CHARS)
}

/// Why: #1861, #2043.
fn render_help_block() -> String {
    let index = crate::radio_index::render_verb_index(&command_verb_index());
    truncate_chars(&index, VERB_INDEX_CAP_CHARS)
}

/// Grounding for one answer, not a listing: `darkmux mission status` shows the rest. Why: #1713.
const RECENT_MISSIONS_IN_BOARD_BLOCK: usize = 5;

/// A floor of named missions on a board dominated by minted runs, so the operator's own work reaches the bundle. Why: #1717.
const NAMED_MISSION_FLOOR_IN_BOARD_BLOCK: usize = 3;

/// Each id is capped first, so an over-long id is visibly elided instead of cut into a plausible id. Why: #1714.
const BOARD_ID_CAP_CHARS: usize = 56;

/// Kept local: a model-facing word should not change when a board's presentation does.
fn status_word(s: crate::crew::types::MissionStatus) -> &'static str {
    use crate::crew::types::MissionStatus as M;
    match s {
        M::Active => "active",
        M::Finalized => "finalized",
        M::Aborted => "aborted",
        M::Unknown => "unknown",
    }
}

/// Always-on and cheap: counts by status, open ids, the most recent missions (minted rows marked `auto`) and a floor
/// of named missions. The loader half; [`render_board_block_from`] is the pure core. Why: #1713, #1717.
fn render_board_block() -> Option<String> {
    let missions = crate::crew::loader::load_missions().ok()?;
    render_board_block_from(&missions)
}

/// Why: #1714.
fn render_board_block_from(missions: &[crate::crew::types::Mission]) -> Option<String> {
    if missions.is_empty() {
        return Some("no missions yet.".to_string());
    }
    use crate::crew::types::MissionStatus;
    let count = |s: MissionStatus| missions.iter().filter(|m| m.status == s).count();
    let mut out = format!(
        "{} mission(s) total — {} active, {} finalized, {} aborted.\n",
        missions.len(),
        count(MissionStatus::Active),
        count(MissionStatus::Finalized),
        count(MissionStatus::Aborted)
    );

    // `auto` is defined once, before either id-bearing line, and marks every minted id: once defined, an unmarked id
    // reads as one the operator typed. Same predicate as the CLI board. Why: #1717.
    out.push_str(
        "(\"auto\" marks a run the darkmux CLI launched by itself, not something the user \
         typed.)\n",
    );

    // Kept as mission refs so the floor below excludes exactly what was emitted. Why: #1717.
    let live_missions: Vec<&crate::crew::types::Mission> = missions
        .iter()
        .filter(|m| m.status == MissionStatus::Active)
        .take(5)
        .collect();
    let live: Vec<String> = live_missions
        .iter()
        .map(|m| {
            let marker = if m.is_minted_run() { " (auto)" } else { "" };
            format!("{}{marker}", elide(&m.id, BOARD_ID_CAP_CHARS))
        })
        .collect();
    if !live.is_empty() {
        out.push_str("Active: ");
        out.push_str(&live.join(", "));
        out.push('\n');
    }

    // The most recent missions whatever their status, in the board's own order. Why: #1713, #1714.
    let mut recent: Vec<&crate::crew::types::Mission> = missions.iter().collect();
    recent.sort_by_key(|m| std::cmp::Reverse(crate::mission_status::last_activity(m)));
    let top: Vec<&crate::crew::types::Mission> =
        recent.iter().take(RECENT_MISSIONS_IN_BOARD_BLOCK).copied().collect();

    out.push_str("Most recent (newest first): ");
    let rows: Vec<String> = top
        .iter()
        .map(|m| {
            let marker = if m.is_minted_run() { ", auto" } else { "" };
            format!("{} ({}{marker})", elide(&m.id, BOARD_ID_CAP_CHARS), status_word(m.status))
        })
        .collect();
    out.push_str(&rows.join(", "));
    out.push('\n');

    // Tops up named missions not shown in any list above (`filter().take(N)`, so an excluded mission does not shrink
    // the floor). Emitted only when there is something to add. Why: #1717.
    let extra_named: Vec<String> = recent
        .iter()
        .filter(|m| {
            !m.is_minted_run()
                && !top.iter().any(|t| t.id == m.id)
                && !live_missions.iter().any(|l| l.id == m.id)
        })
        .take(NAMED_MISSION_FLOOR_IN_BOARD_BLOCK)
        .map(|m| format!("{} ({})", elide(&m.id, BOARD_ID_CAP_CHARS), status_word(m.status)))
        .collect();
    if !extra_named.is_empty() {
        out.push_str("Also tracking (named work not in the list above): ");
        out.push_str(&extra_named.join(", "));
        out.push('\n');
    }

    Some(truncate_chars(&out, BOARD_CAP_CHARS))
}

/// Unlike [`truncate_chars`], whose verbose marker would be absurd per id.
fn elide(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// A `mission <token>` phrase names one mission to fetch in full: local, read-only, zero-model. Why: #1698.
fn detect_mission_mention(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let idx = lower.find("mission ")?;
    let rest = &text[idx + "mission ".len()..];
    let token: String = rest
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    (!token.is_empty()).then_some(token)
}

/// `None` when no mission with that id (case-insensitively) exists.
fn render_mission_deep_artifact(mission_token: &str) -> Option<String> {
    let missions = crate::crew::loader::load_missions().ok()?;
    let mission = missions.iter().find(|m| m.id.eq_ignore_ascii_case(mission_token))?;
    let phases = crate::crew::loader::load_phases().ok().unwrap_or_default();
    use crate::crew::types::PhaseStatus;
    let mine: Vec<_> = phases.iter().filter(|p| p.mission_id == mission.id).collect();
    let mut out = format!(
        "mission `{}` — status: {:?}, {} phase(s).\n{}\n",
        mission.id,
        mission.status,
        mine.len(),
        mission.description
    );
    for p in &mine {
        out.push_str(&format!("  - phase `{}` ({:?})\n", p.id, p.status));
    }
    let complete = mine.iter().filter(|p| p.status == PhaseStatus::Complete).count();
    out.push_str(&format!("  {complete}/{} phases complete.\n", mine.len()));
    Some(truncate_chars(&out, DEEP_ARTIFACT_CAP_CHARS))
}

/// What may go into a bundle when the seat may be remote: `RemoteSafe` keeps only what the machine already
/// publishes (catalog and `--help`). An allowlist must still withhold the board's work-derived ids. Why: #1698, #1714.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroundingScope {
    Full,
    RemoteSafe,
}

/// `fleet` is already rendered (it reads the network) and included only at machine-local scope. `surface` is
/// handed over as data because it decides which command syntax is real. Why: #1861.
pub fn assemble_grounding(
    text: &str,
    catalog: &[CatalogEntry],
    shelf: &ArtifactShelf,
    fleet: Option<&str>,
    scope: GroundingScope,
    surface: RadioSurface,
) -> String {
    let machine_local = scope == GroundingScope::Full;
    let mut sections = Sections {
        surface: Some(render_surface_block(surface)),
        // The catalog is already sent to the client on every `session/new`; `--help` is public.
        catalog: Some(render_catalog_block(catalog)),
        help: Some(render_help_block()),
        // Machine-local only.
        config: machine_local.then(config_block).flatten(),
        board: machine_local.then(render_board_block).flatten(),
        // Machine-local only: machine ids, loaded models and grants never go to a hosted endpoint.
        fleet: fleet.filter(|_| machine_local).map(|f| truncate_chars(f, FLEET_CAP_CHARS)),
        shelf: if machine_local {
            shelf
                .entries()
                .map(|e| {
                    truncate_chars(
                        &format!(
                            "command: /{} {} (t={})\noutput: {}",
                            e.command, e.args, e.timestamp_unix, e.rendered
                        ),
                        SHELF_ENTRY_CAP_CHARS,
                    )
                })
                .collect()
        } else {
            Vec::new()
        },
        deep_artifact: machine_local
            .then(|| detect_mission_mention(text).and_then(|m| render_mission_deep_artifact(&m)))
            .flatten(),
    };
    sections.enforce_budget();
    sections.render()
}

fn config_block() -> Option<String> {
    let path = darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser).config;
    crate::config_cmd::list_at(&path).ok().map(|s| render_config_block(&s))
}

/// The one fact that decides which command syntax is real; stated in the grounding and the persona alike. Why: #1861.
fn render_surface_block(surface: RadioSurface) -> String {
    match surface {
        // A surface this build does not name gets the command-line wording: it
        // promises the user nothing that only a panel can run.
        RadioSurface::Cli | RadioSurface::Unknown => "Surface: command line (`darkmux radio`). There is no shell here \
             that runs `/anything` — a catalog command is invoked by radio itself, never typed \
             by the user. Never write a bare `/id`, and never name a catalog command by its id \
             alone: `review` on its own is not something the user can run. Name a catalog \
             command as `darkmux mission launch <id>`, which runs that exact command directly; \
             name any other darkmux verb as the full line from the command index below."
            .to_string(),
        RadioSurface::Panel => "Surface: editor panel. A catalog command runs as `/mission \
             launch <id>` (e.g. `/mission launch pr-list`); `/mission list` lists the launchable \
             ids and `/mission show <mission id>` shows one mission. `/<id>` on its own is not a \
             command here, and never name a catalog command by its id alone. Any other darkmux \
             verb is a command the user types in a separate darkmux CLI shell, not in this panel \
             — name it as the full line from the command index below."
            .to_string(),
    }
}


/// Takes the fully assembled user message; the persona system prompt is baked in by [`dispatch_answerer_call_with`].
pub type AnswererCall<'a> = dyn FnMut(&str, Option<crate::fleet::Boundary>) -> Result<String> + 'a;

#[derive(Debug, Clone)]
pub struct AnswerOutcome {
    /// Verbatim: a reply naming an unrunnable command never becomes an `AnswerOutcome`. Why: #2050.
    pub text: String,
    /// `text` plus the live listing, appended only when it names an advertised `/command` on the panel. Why: #1698, #1861.
    pub rendered: String,
}

/// A cheap deterministic heuristic: no NLP, no second model call.
fn answer_references_a_command(text: &str) -> bool {
    text.to_ascii_lowercase().contains(&format!("/{}", crate::acp_panel::MISSION_COMMAND))
}

/// A detector, not a repair: the first reference in `reply` to a command not runnable on `surface`; the caller
/// discards the whole reply, since text surgery left fluent, misleading prose. Coverage limits are pinned by tests. Why: #2050, #3123.
fn unrunnable_reference(
    reply: &str,
    catalog: &[CatalogEntry],
    verb_index: &[crate::radio_index::VerbEntry],
    surface: RadioSurface,
) -> Option<String> {
    // Fences first, so a fence body is excluded deterministically rather than by backtick parity.
    reply.split("```").enumerate().find_map(|(i, chunk)| {
        if i % 2 == 0 {
            chunk_unrunnable_reference(chunk, catalog, verb_index, surface)
        } else {
            fenced_unrunnable_command(chunk, verb_index)
        }
    })
}

/// The one shape judged inside a fence: a line starting with `darkmux`. A first word ending in `:` is a log line.
/// The rest of the fence stays quoted material. Why: #3123.
fn fenced_unrunnable_command(fence: &str, verb_index: &[crate::radio_index::VerbEntry]) -> Option<String> {
    fence.lines().find_map(|line| {
        let words: Vec<&str> = line.split_whitespace().collect();
        let k = words.iter().position(|w| !is_a_shell_prompt_word(w))?;
        let binary = words[k];
        let is_darkmux = binary.eq_ignore_ascii_case("darkmux")
            || binary.rsplit('/').next().is_some_and(|b| b.eq_ignore_ascii_case("darkmux") && binary.contains('/'));
        if !is_darkmux || words.get(k + 1).is_some_and(|w| w.ends_with(':')) {
            return None;
        }
        let rest = words[k + 1..].join(" ");
        (!darkmux_reference_is_valid(&rest, verb_index)).then(|| line.trim().to_string())
    })
}

fn is_a_shell_prompt_word(word: &str) -> bool {
    word == "sudo"
        || word.contains('@')
        || word.starts_with('~')
        || word.ends_with(['$', '%', '>', '#'])
}

#[cfg(test)]
fn names_an_unrunnable_command(
    reply: &str,
    catalog: &[CatalogEntry],
    verb_index: &[crate::radio_index::VerbEntry],
    surface: RadioSurface,
) -> bool {
    unrunnable_reference(reply, catalog, verb_index, surface).is_some()
}

/// Pass 1 is decoration-independent (every `/id`, every framed `darkmux` reference); pass 2 judges closed code
/// spans only, for the shapes whose only instruction signal is the markup. Why: #2050.
fn chunk_unrunnable_reference(
    chunk: &str,
    catalog: &[CatalogEntry],
    verb_index: &[crate::radio_index::VerbEntry],
    surface: RadioSurface,
) -> Option<String> {
    let undecorated = decoration_stripped(chunk);
    let tokens = tokenize(&undecorated);
    if let Some(found) = unrunnable_slash_reference(&undecorated, &tokens, catalog, surface) {
        return Some(found);
    }
    if let Some(found) = unrunnable_prose_darkmux_reference(&undecorated, &tokens, verb_index) {
        return Some(found);
    }
    for raw in closed_code_spans(chunk) {
        let span = raw.trim();
        if let Some(rest) = strip_darkmux_prefix(span) {
            if !darkmux_reference_is_valid(rest, verb_index) {
                return Some(span.to_string());
            }
        } else if is_a_bare_catalog_id(span, catalog) && !span_is_named(chunk, raw) {
            return Some(span.to_string());
        }
    }
    None
}

/// Right after a backticked catalog id, these say the span names a config rather than handing it over.
const CATALOG_NAME_NOUNS: &[&str] =
    &["mission", "missions", "config", "configs", "configuration", "pipeline", "workflow"];

/// A cue list in front was tried first and missed most handovers; the name shape is narrow. Why: #3123.
fn span_is_named(chunk: &str, span: &str) -> bool {
    let offset = span.as_ptr() as usize - chunk.as_ptr() as usize;
    // Past the span and its closing backtick.
    let after = chunk.get(offset + span.len() + 1..).unwrap_or_default();
    let word: String = after.trim_start_matches(' ').chars().take_while(|c| c.is_alphabetic()).collect();
    CATALOG_NAME_NOUNS.contains(&word.to_ascii_lowercase().as_str())
}

/// `_` is legal in a command id, and `~` stays glued to the `/` after it so `~/runs` never reads as `/runs`. Why: #2050.
const FRAMING_DECORATION: &[char] =
    &['`', '*', '(', ')', '[', ']', '{', '}', '"', '\'', '\u{2018}', '\u{2019}'];

/// Whitespace to `char::is_whitespace`, so it ends a token like a space while staying distinguishable from one.
const DECORATION_MARK: char = '\u{000B}';

fn decoration_stripped(chunk: &str) -> Vec<char> {
    chunk
        .chars()
        .map(|c| {
            if FRAMING_DECORATION.contains(&c) {
                DECORATION_MARK
            } else {
                c
            }
        })
        .collect()
}

struct Token {
    text: String,
    start: usize,
    end: usize,
}

fn tokenize(chars: &[char]) -> Vec<Token> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_whitespace() {
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && !chars[i].is_whitespace() {
            i += 1;
        }
        out.push(Token { text: chars[start..i].iter().collect(), start, end: i });
    }
    out
}

/// A scanner, not `split('`')`: one unmatched backtick would invert every later span. An odd count can mispair,
/// and the decoration-aware pass covers that case. Why: #2050.
fn closed_code_spans(chunk: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = chunk;
    while let Some(open) = rest.find('`') {
        let after = &rest[open + 1..];
        let Some(close) = after.find('`') else { break };
        out.push(&after[..close]);
        rest = &after[close + 1..];
    }
    out
}

fn is_command_id_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == '_'
}

/// Trimmed before any shape test, and it ends a multi-word candidate: a clause boundary is a command-path boundary. Why: #2050.
fn is_trailing_punctuation(c: char) -> bool {
    matches!(c, '.' | ',' | ';' | ':' | '?' | '!' | '"' | '\'' | '\u{2026}')
}

/// Prose's counterpart to markup: what frames a reference as something to do rather than a description. Why: #2050.
const REFERENCE_INVOCATION_CUES: &[&str] = &[
    "run", "runs", "running", "ran", "type", "types", "typing", "try", "tries", "trying", "use",
    "uses", "using", "execute", "executes", "executing", "invoke", "invokes", "invoking", "call",
    "calls", "calling", "launch", "launches", "launching", "start", "starts", "enter", "enters",
    "issue", "issues", "do", "does", "want", "wants", "simply", "just", "via", "$", ">", "%",
];

/// Closed and small; no entry can be a verb token, guarded by `no_stop_word_collides_with_a_real_verb_token`.
const REFERENCE_STOP_WORDS: &[&str] = &[
    "a", "an", "the", "is", "are", "was", "were", "be", "been", "am", "to", "of", "in", "on", "at",
    "by", "for", "from", "with", "into", "onto", "and", "or", "but", "so", "if", "then", "when",
    "while", "because", "it", "its", "this", "that", "these", "those", "there", "here", "you",
    "your", "we", "our", "they", "their", "i", "my", "will", "would", "could", "should", "may",
    "might", "must", "has", "have", "had", "did", "not", "no", "as", "than",
];

/// An em dash or a lone bullet is its own token; two is enough without letting a distant cue frame a later word.
const MAX_PUNCTUATION_TOKENS_BEFORE_A_CUE: usize = 2;

/// Case is not a signal: rejecting capitalized words missed `machine Roster`. Why: #2050.
fn looks_like_a_verb_token(word: &str) -> bool {
    !word.is_empty() && (word.starts_with('-') || word.chars().all(is_command_id_char))
}

/// Case-insensitive: a line break or list item routinely capitalizes one.
fn is_a_reference_stop_word(word: &str) -> bool {
    REFERENCE_STOP_WORDS.iter().any(|stop| word.eq_ignore_ascii_case(stop))
}

/// Framing replaced a filesystem-root allowlist that missed darkmux's own mounts. A backticked single-segment path
/// still reads as a command, by decision. Why: #2050.
fn token_is_framed(chars: &[char], tokens: &[Token], k: usize) -> bool {
    let token = &tokens[k];
    if (token.start > 0 && chars[token.start - 1] == DECORATION_MARK)
        || chars.get(token.end).is_some_and(|c| *c == DECORATION_MARK)
    {
        return true;
    }
    let mut skipped = 0;
    let mut j = k;
    while j > 0 {
        j -= 1;
        let core = tokens[j].text.trim_matches(|c: char| !c.is_alphanumeric() && !matches!(c, '$' | '>' | '%'));
        if core.is_empty() {
            // A pure-punctuation token (an em dash, a bullet) does not
            // break the cue's reach, but only a couple of them.
            skipped += 1;
            if skipped > MAX_PUNCTUATION_TOKENS_BEFORE_A_CUE {
                return false;
            }
            continue;
        }
        return REFERENCE_INVOCATION_CUES.iter().any(|cue| core.eq_ignore_ascii_case(cue));
    }
    false
}

/// Starts with `/` and has no second segment or file extension, so paths and URLs stay out; a sentence-final
/// `/machine.` still yields `machine`. Why: #2050.
fn slash_candidate_id(token: &str) -> Option<String> {
    let chars: Vec<char> = token.chars().collect();
    if chars.first() != Some(&'/') {
        return None;
    }
    let mut end = 1;
    while end < chars.len() && is_command_id_char(chars[end]) {
        end += 1;
    }
    if end == 1 {
        return None;
    }
    let next = chars.get(end).copied();
    let is_a_path =
        next == Some('/') || (next == Some('.') && chars.get(end + 1).is_some_and(|c| c.is_ascii_alphanumeric()));
    (!is_a_path).then(|| chars[1..end].iter().collect())
}

/// Ordered: the panel's only command is `/mission`. An advertised id as `/<id>` is unrunnable everywhere; anything
/// else must be [`token_is_framed`] to count.
fn unrunnable_slash_reference(
    chars: &[char],
    tokens: &[Token],
    catalog: &[CatalogEntry],
    surface: RadioSurface,
) -> Option<String> {
    tokens.iter().enumerate().find_map(|(k, token)| {
        let id = slash_candidate_id(&token.text)?;
        if k > 0 && is_an_http_method(&tokens[k - 1].text) && !is_an_advertised_id(&id, catalog) {
            return None;
        }
        if id.eq_ignore_ascii_case(crate::acp_panel::MISSION_COMMAND) {
            let unrunnable = surface != RadioSurface::Panel || !mission_verb_is_runnable(&tokens[k + 1..], catalog);
            // Named with the words that made it unrunnable: `/mission`
            // itself is real on the panel.
            let args: String = (k + 1..k + 3).filter_map(|i| bare_word(tokens.get(i))).map(|w| format!(" {w}")).collect();
            return unrunnable.then(|| format!("/{id}{args}"));
        }
        (is_an_advertised_id(&id, catalog) || token_is_framed(chars, tokens, k)).then(|| format!("/{id}"))
    })
}

/// A route the daemon serves, not a command; never for an advertised id. Why: #3123.
fn is_an_http_method(word: &str) -> bool {
    ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD"].contains(&word)
}

fn bare_word(token: Option<&Token>) -> Option<&str> {
    token.map(|t| t.text.trim_matches(|c: char| ".,;:!?".contains(c))).filter(|w| !w.is_empty())
}

/// `list`, `show <id>`, or `launch <id>` naming a catalog id (or the `<id>` placeholder).
fn mission_verb_is_runnable(rest: &[Token], catalog: &[CatalogEntry]) -> bool {
    match bare_word(rest.first()) {
        Some(verb) if verb.eq_ignore_ascii_case("list") => true,
        Some(verb) if verb.eq_ignore_ascii_case("show") => bare_word(rest.get(1)).is_some(),
        Some(verb) if verb.eq_ignore_ascii_case("launch") => {
            bare_word(rest.get(1)).is_some_and(|id| id.starts_with('<') || is_an_advertised_id(id, catalog))
        }
        _ => false,
    }
}

/// Case-insensitive, as a config id resolves.
fn is_an_advertised_id(id: &str, catalog: &[CatalogEntry]) -> bool {
    catalog.iter().any(|c| c.id.eq_ignore_ascii_case(id))
}

/// Only the name folds: clap's subcommand matching is case-sensitive. Why: #2050.
fn strip_darkmux_prefix(span: &str) -> Option<&str> {
    let (head, rest) = span.split_at_checked(7)?;
    if !head.eq_ignore_ascii_case("darkmux") {
        return None;
    }
    let trimmed = rest.trim_start();
    (trimmed.len() < rest.len()).then_some(trimmed)
}

/// The candidacy gate for bare prose; a wholly invented top-level verb is missed by decision. Why: #2050.
fn is_a_top_level_verb_token(word: &str, verb_index: &[crate::radio_index::VerbEntry]) -> bool {
    verb_index.iter().any(|v| v.path.split(' ').next() == Some(word))
}

/// Accepted in bare prose, not in a code span: a group node alone exits with a usage error. Why: #2050.
fn names_a_verb_node(path: &str, verb_index: &[crate::radio_index::VerbEntry]) -> bool {
    verb_index.iter().any(|v| v.path == path || v.path.starts_with(&format!("{path} ")))
}

/// Why: #2050.
fn unrunnable_prose_darkmux_reference(
    chars: &[char],
    tokens: &[Token],
    verb_index: &[crate::radio_index::VerbEntry],
) -> Option<String> {
    for (k, token) in tokens.iter().enumerate() {
        let name = token.text.trim_end_matches(is_trailing_punctuation);
        if !name.eq_ignore_ascii_case("darkmux") || !token_is_framed(chars, tokens, k) {
            continue;
        }
        let mut candidate: Vec<&str> = Vec::new();
        for following in &tokens[k + 1..] {
            let core = following.text.trim_end_matches(is_trailing_punctuation);
            if core.is_empty() || !looks_like_a_verb_token(core) || is_a_reference_stop_word(core) {
                break;
            }
            candidate.push(core);
            // A clause boundary is a command-path boundary. No length cap: `verb_path_matches` validates on a prefix. Why: #2050.
            if core.len() < following.text.len() {
                break;
            }
        }
        let Some(first) = candidate.first() else { continue };
        if !first.starts_with('-') && !is_a_top_level_verb_token(first, verb_index) {
            continue;
        }
        let path = candidate.join(" ");
        if !darkmux_reference_is_valid(&path, verb_index) && !names_a_verb_node(&path, verb_index) {
            return Some(format!("{name} {path}"));
        }
    }
    None
}
/// Exactly an advertised id handed over in a code span: runnable on neither surface. A span followed by a noun
/// that names it passes; a bare mention with no such noun still costs the reply. Why: #2050, #3123.
fn is_a_bare_catalog_id(span: &str, catalog: &[CatalogEntry]) -> bool {
    let id = span.trim();
    !id.is_empty() && catalog.iter().any(|c| c.id.eq_ignore_ascii_case(id))
}

/// A real leaf at a word boundary, or `--help` / `--version` at any node: the index holds leaves only, so
/// `darkmux --help` would otherwise be rejected.
fn darkmux_reference_is_valid(rest: &str, verb_index: &[crate::radio_index::VerbEntry]) -> bool {
    if verb_index.iter().any(|v| verb_path_matches(&v.path, rest)) {
        return true;
    }
    let words: Vec<&str> = rest.split_whitespace().collect();
    let verb_words: Vec<&str> = words.iter().copied().take_while(|w| !w.starts_with('-')).collect();
    let asks_for_help =
        words[verb_words.len()..].iter().any(|w| matches!(*w, "--help" | "-h" | "--version" | "-V"));
    if !asks_for_help {
        return false;
    }
    let prefix = verb_words.join(" ");
    prefix.is_empty() || verb_index.iter().any(|v| verb_path_matches(&v.path, &prefix) || v.path.starts_with(&format!("{prefix} ")))
}

fn verb_path_matches(path: &str, content: &str) -> bool {
    content == path || content.strip_prefix(path).is_some_and(|rest| rest.starts_with(char::is_whitespace))
}

/// One index for both the grounding and the validator, so two clap trees cannot drift. Why: #1861.
fn command_verb_index() -> Vec<crate::radio_index::VerbEntry> {
    use clap::CommandFactory;
    crate::radio_index::build_verb_index(&crate::cli::Cli::command())
}

/// Facts before the question. Not golden-tested: the message embeds live process state that drifts run to run.
pub fn build_answer_message(text: &str, grounding: &str) -> String {
    format!(
        "{grounding}\nThe user's message did not match any advertised command exactly, so \
         you're answering it directly:\n---\n{}\n---\n",
        text.trim()
    )
}

/// Full grounding goes out under `ManagedOnly`, enforced by the peer. A peer that refuses at the boundary is asked
/// once more with hosted-safe grounding, with one stderr line; a local seat ignores the boundary.
fn ask_answering_seat(
    text: &str,
    catalog: &[CatalogEntry],
    shelf: &ArtifactShelf,
    fleet: Option<&str>,
    scope: GroundingScope,
    surface: RadioSurface,
    call: &mut AnswererCall<'_>,
) -> Result<String> {
    let message = build_answer_message(text, &assemble_grounding(text, catalog, shelf, fleet, scope, surface));
    if scope != GroundingScope::Full {
        return call(&message, None);
    }
    match call(&message, Some(crate::fleet::Boundary::ManagedOnly)) {
        Err(e) if refused_at_boundary(&e) => {
            eprintln!(
                "darkmux radio: the answering seat's machine runs that profile on a hosted endpoint, so \
                 this question is sent with the command catalog and `--help` only (this machine's config, \
                 mission board and artifact shelf are withheld)"
            );
            let safe = assemble_grounding(text, catalog, shelf, None, GroundingScope::RemoteSafe, surface);
            call(&build_answer_message(text, &safe), None)
        }
        other => other,
    }
}

/// Read from the refusal's typed code, never its sentence.
fn refused_at_boundary(e: &anyhow::Error) -> bool {
    e.downcast_ref::<crate::fleet::SubmitRefused>().is_some_and(|r| r.code == crate::fleet::RefusalCode::Boundary)
}

pub fn answer(
    text: &str,
    catalog: &[CatalogEntry],
    shelf: &ArtifactShelf,
    fleet: Option<&str>,
    scope: GroundingScope,
    surface: RadioSurface,
    call: &mut AnswererCall<'_>,
) -> Result<AnswerOutcome> {
    note_fallback(None);
    let raw = ask_answering_seat(text, catalog, shelf, fleet, scope, surface, call)
        .map_err(|e| anyhow::Error::new(SeatUnavailable { why: format!("{e:#}") }))?;
    let fallback_note = FALLBACK_NOTE.with(|n| n.borrow_mut().take());
    let reply = raw.trim().to_string();
    // A reply naming an unrunnable command is discarded whole, never edited: every salvage shipped broken prose. An
    // `Err`, because both callers print the plain refusal and the live listing for it. Why: #1861, #2050.
    if reply.is_empty() {
        anyhow::bail!("the answering seat returned no usable text");
    }
    if let Some(found) = unrunnable_reference(&reply, catalog, &command_verb_index(), surface) {
        anyhow::bail!(
            "the answering seat's reply named `{found}`, a command that cannot be run on this \
             surface, and the rest of the reply was written around it"
        );
    }
    // The bare listing, not `not_a_command_message`, which would say the message failed right after it was answered.
    // Panel-only: a slash list is wrong on the CLI. Why: #1698, #1861.
    let listing = crate::acp_panel::command_listing();
    let rendered = if surface == RadioSurface::Panel && answer_references_a_command(&reply) {
        format!("{reply}\n\n{listing}")
    } else {
        reply.clone()
    };
    let rendered = match fallback_note {
        Some(note) => format!("{note}\n\n{rendered}"),
        None => rendered,
    };
    Ok(AnswerOutcome { text: reply, rendered })
}

/// `Default` (both `None`) falls through to the `config.json` tier exactly. Why: #1698.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AnswererOverrides {
    pub profile_name: Option<String>,
    pub humor: Option<u8>,
}

/// Parsed once, so no decision about the seat can read `studio-host@studio` as a profile literally named that.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AnsweringSeat {
    /// `None` lets dispatch's `role_profiles.radio-host` then `default_profile` precedence decide.
    Here { explicit: Option<String> },
    /// The peer runs it on its own `profile`; whether that is local or hosted, and its busy policy, are the peer's.
    Peer { profile: String, machine: String },
}

/// `explicit` wins over `binding`. An unaddressed binding is resolved by dispatch against the local registry.
/// A malformed address is the `Err`, naming the fix.
fn answering_seat_from(explicit: Option<&str>, binding: Option<&str>) -> Result<AnsweringSeat, String> {
    let (reference, is_explicit) = match (explicit, binding) {
        (Some(e), _) => (e, true),
        (None, Some(b)) => (b, false),
        (None, None) => return Ok(AnsweringSeat::Here { explicit: None }),
    };
    let address = darkmux_types::profile_address::ProfileAddress::parse(reference)?;
    Ok(match address.machine {
        Some(machine) => AnsweringSeat::Peer { profile: address.profile, machine },
        None if is_explicit => AnsweringSeat::Here { explicit: Some(address.profile) },
        None => AnsweringSeat::Here { explicit: None },
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SeatSource {
    Session,
    OwnSetting,
    HubDefault(crate::fleet_defaults::HubDefaultSeen),
    BuiltIn,
}

struct SeatInputs<'a> {
    picker: Option<&'a str>,
    own: Option<&'a str>,
    binding: Option<&'a str>,
}

struct SeatReference {
    explicit: Option<String>,
    binding: Option<String>,
    source: SeatSource,
}

/// The hub is asked only when nothing on this machine names a seat. Why: #3022.
fn seat_reference(
    inputs: &SeatInputs<'_>,
    hub: impl FnOnce() -> Option<crate::fleet_defaults::HubDefaultSeen>,
) -> SeatReference {
    let explicit = |reference: &str, source: SeatSource| SeatReference {
        explicit: Some(reference.to_string()),
        binding: None,
        source,
    };
    if let Some(picker) = inputs.picker {
        return explicit(picker, SeatSource::Session);
    }
    if let Some(own) = inputs.own {
        return explicit(own, SeatSource::OwnSetting);
    }
    if let Some(binding) = inputs.binding {
        return SeatReference { explicit: None, binding: Some(binding.to_string()), source: SeatSource::OwnSetting };
    }
    match hub() {
        Some(seen) => match seen.answerer_profile().map(str::to_string) {
            Some(reference) => explicit(&reference, SeatSource::HubDefault(seen)),
            None => SeatReference { explicit: None, binding: None, source: SeatSource::BuiltIn },
        },
        None => SeatReference { explicit: None, binding: None, source: SeatSource::BuiltIn },
    }
}

/// One resolution for the dispatch, the grounding scope and the busy target: two copies would be a data-boundary
/// bug. A hub default must be an address: a bare name would be this machine's own profile of that name.
fn resolve_answering(
    overrides: &AnswererOverrides,
    hub: impl FnOnce() -> Option<crate::fleet_defaults::HubDefaultSeen>,
) -> Result<(AnsweringSeat, SeatSource), String> {
    let own = darkmux_types::config_access::radio_answerer_profile();
    let binding = darkmux_types::config_access::role_profile("radio-host");
    let reference = seat_reference(
        &SeatInputs { picker: overrides.profile_name.as_deref(), own: own.as_deref(), binding: binding.as_deref() },
        hub,
    );
    let seat = answering_seat_from(reference.explicit.as_deref(), reference.binding.as_deref())
        .and_then(|seat| match (&reference.source, &seat) {
            (SeatSource::HubDefault(seen), AnsweringSeat::Here { .. }) if !names_a_machine(seen.answerer_profile()) => {
                Err(format!(
                    "the fleet default from the hub, `{}`, names no machine: it must be `<profile>@<machine>`",
                    seen.answerer_profile().unwrap_or_default()
                ))
            }
            _ => Ok(seat),
        })
        .map_err(|e| match &reference.source {
            SeatSource::HubDefault(_) => format!("the fleet default from the hub is unusable: {e}"),
            _ => e,
        })?;
    Ok((local_when_naming_this_machine(seat), reference.source))
}

fn names_a_machine(reference: Option<&str>) -> bool {
    reference
        .and_then(|r| darkmux_types::profile_address::ProfileAddress::parse(r).ok())
        .is_some_and(|a| a.machine.is_some())
}

fn resolved_answering_seat(overrides: &AnswererOverrides) -> Result<AnsweringSeat, String> {
    resolve_answering(overrides, crate::fleet_defaults::hub_default).map(|(seat, _)| seat)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SeatProvenance {
    seat: String,
    source: SeatSource,
}

impl SeatProvenance {
    fn of(seat: &AnsweringSeat, source: SeatSource) -> Self {
        let seat = match seat {
            AnsweringSeat::Here { explicit: Some(profile) } => profile.clone(),
            AnsweringSeat::Here { explicit: None } => "this machine's default profile".to_string(),
            AnsweringSeat::Peer { profile, machine } => format!("{profile}@{machine}"),
        };
        Self { seat, source }
    }

    fn of_with_binding(seat: &AnsweringSeat, source: SeatSource, binding: Option<&str>) -> Self {
        match (seat, binding) {
            (AnsweringSeat::Here { explicit: None }, Some(b)) => Self { seat: b.to_string(), source },
            _ => Self::of(seat, source),
        }
    }

    /// `deep@studio, fleet default from the hub, last seen 3m ago`.
    pub(crate) fn describe(&self, now_ms: u64) -> String {
        use crate::fleet_defaults::HubDefaultOrigin;
        let seat = &self.seat;
        match &self.source {
            SeatSource::Session => format!("{seat}, chosen for this session"),
            SeatSource::OwnSetting => format!("{seat}, this machine's setting"),
            SeatSource::BuiltIn => format!("{seat}, built-in"),
            SeatSource::HubDefault(seen) => {
                let unreachable = match seen.origin {
                    HubDefaultOrigin::Live => "",
                    HubDefaultOrigin::LastKnown => " (the hub could not be reached; this is the copy saved here)",
                };
                format!("{seat}, fleet default from the hub, last seen {} ago{unreachable}", seen.age_words(now_ms))
            }
        }
    }
}

pub(crate) fn answering_seat_provenance(overrides: &AnswererOverrides) -> Result<SeatProvenance, String> {
    resolve_answering(overrides, crate::fleet_defaults::hub_default).map(|(seat, source)| SeatProvenance::of(&seat, source))
}

/// The same `routing_decision` `dispatch_routed_via` uses: an address naming this machine runs here, so its data
/// boundary is the local one; an unresolvable machine id stays a [`AnsweringSeat::Peer`].
fn local_when_naming_this_machine(seat: AnsweringSeat) -> AnsweringSeat {
    use crate::crew::dispatch::{routing_decision, RoutingDecision};
    match seat {
        AnsweringSeat::Peer { profile, machine } => {
            let local = darkmux_flow::resolve_machine_id();
            match routing_decision(Some(&machine), local.as_deref()) {
                RoutingDecision::Local { .. } => AnsweringSeat::Here { explicit: Some(profile) },
                RoutingDecision::Remote { .. } => AnsweringSeat::Peer { profile, machine },
            }
        }
        here @ AnsweringSeat::Here { .. } => here,
    }
}

/// `RemoteSafe` for a hosted endpoint on this machine; fails closed, also for a malformed address. A fleet peer gets
/// `Full` and enforces it itself (the job carries `managed_only`).
pub fn grounding_scope_for(overrides: &AnswererOverrides) -> GroundingScope {
    match resolved_answering_seat(overrides) {
        Ok(AnsweringSeat::Here { explicit }) => {
            if crate::crew::dispatch::dispatch_leaves_this_machine("radio-host", explicit.as_deref(), None) {
                GroundingScope::RemoteSafe
            } else {
                GroundingScope::Full
            }
        }
        Ok(AnsweringSeat::Peer { .. }) => GroundingScope::Full,
        Err(_) => GroundingScope::RemoteSafe,
    }
}

/// `single_shot` returns empty content as `Ok("")` on purpose: radio is the judge, and no text is a failed answer.
pub fn answer_text(stdout: &str, cap: u32) -> Result<String> {
    let text = stdout.trim();
    if text.is_empty() {
        anyhow::bail!(
            "the answering seat returned no text. A reasoning model can spend its whole \
             {cap}-token per-call budget thinking and emit nothing; retry, or raise \
             `runtime.max_tokens_per_call` (`darkmux config set runtime.max_tokens_per_call N`)."
        );
    }
    Ok(text.to_string())
}

/// Here: this machine's `radio-host` persona with humor and surface substituted. Peer: only humor, surface and
/// token budget cross, the peer builds its own persona; an unreachable peer falls back to this machine once. Why: #3116.
pub fn dispatch_answerer_call_with(
    user_message: &str,
    overrides: &AnswererOverrides,
    surface: RadioSurface,
    boundary: Option<crate::fleet::Boundary>,
) -> Result<String> {
    let humor = overrides.humor.unwrap_or_else(darkmux_types::config_access::radio_humor);
    let (seat, source) = resolve_answering(overrides, crate::fleet_defaults::hub_default)
        .map_err(|e| anyhow::anyhow!("radio answering seat: {e}"))?;
    let binding = darkmux_types::config_access::role_profile(crate::crew::loader::RADIO_HOST_ROLE_ID);
    darkmux_types::diag_eprintln!(
        "radio: answering seat: {}",
        SeatProvenance::of_with_binding(&seat, source, binding.as_deref()).describe(darkmux_flow::presence::now_ms())
    );
    let cap = answer_token_cap();
    let run_here = |profile_name: Option<String>| -> Result<String> {
        let opts = answerer_opts(user_message, cap, profile_name, None, Some(answering_system_prompt(humor, surface)?));
        let result =
            crate::fleet::dispatch_routed_single_shot(opts, None, boundary, crate::crew::dispatch::dispatch_local_single_shot)?;
        answer_text(&result.stdout, cap)
    };
    match &seat {
        AnsweringSeat::Here { explicit } => run_here(explicit.clone()),
        AnsweringSeat::Peer { profile, machine } => {
            let address = format!("{profile}@{machine}");
            let ask_peer = || -> Result<String> {
                let opts = answerer_opts(user_message, cap, Some(profile.clone()), Some(machine.clone()), None);
                let job = crate::fleet::SingleShotJob { humor, surface, max_completion_tokens: cap };
                let submit = || {
                    crate::fleet::dispatch_routed_single_shot(
                        opts,
                        Some(job),
                        boundary,
                        crate::crew::dispatch::dispatch_local_single_shot,
                    )
                };
                let result = submit_after_check(
                    &address,
                    crate::crew::loader::RADIO_HOST_ROLE_ID,
                    boundary,
                    crate::fleet::check_route,
                    submit,
                )
                .map_err(|e| e.context(format!("the answering seat `{address}`")))?;
                answer_text(&result.stdout, cap)
            };
            with_local_fallback(
                &address,
                ask_peer,
                || local_fallback_seat(binding.as_deref(), overrides),
                |p| run_here(Some(p.to_string())),
            )
        }
    }
}

/// Refused when it would send this machine's state to a hosted endpoint, or when its model is busy. Why: #3116, #2917.
fn local_fallback_seat(binding: Option<&str>, overrides: &AnswererOverrides) -> Result<String, String> {
    use crate::crew::dispatch::{routing_decision, RoutingDecision};
    let here = darkmux_flow::resolve_machine_id();
    let default_profile =
        darkmux_profiles::profiles::load_registry_quiet(None).ok().and_then(|l| l.registry.default_profile);
    let names_here = |m: &str| matches!(routing_decision(Some(m), here.as_deref()), RoutingDecision::Local { .. });
    usable_local_seat(
        local_fallback_profile(binding, default_profile.as_deref(), names_here),
        |p| crate::crew::dispatch::dispatch_leaves_this_machine(crate::crew::loader::RADIO_HOST_ROLE_ID, Some(p), None),
        |p| {
            let local = AnswererOverrides { profile_name: Some(p.to_string()), humor: overrides.humor };
            crate::radio_busy::answering_seat_busy(&local).is_some()
        },
    )
}

/// Never a hosted endpoint (the question was grounded for a peer), never a busy model. Why: #3116, #2917.
fn usable_local_seat(
    profile: Option<String>,
    hosted: impl Fn(&str) -> bool,
    busy: impl Fn(&str) -> bool,
) -> Result<String, String> {
    match profile {
        None => Err("no local profile is set (`role_profiles.radio-host` or `default_profile`)".to_string()),
        Some(p) if hosted(&p) => Err(format!("`{p}` runs on a hosted endpoint, and this question carries this machine's state")),
        Some(p) if busy(&p) => Err(format!("`{p}`'s model is busy")),
        Some(p) => Ok(p),
    }
}

fn answerer_opts(
    user_message: &str,
    cap: u32,
    profile_name: Option<String>,
    machine: Option<String>,
    system_prompt_override: Option<String>,
) -> crate::crew::dispatch::DispatchOpts {
    crate::crew::dispatch::DispatchOpts {
        declared_runtimes: Default::default(),
        model_endpoint_only: false,
        workdir_git_writable: false,
        finding_sites: None,
        // (#2914) Work never runs on the utility model.
        allow_utility_model: false,
        remote_origin: None,
        live_channel: true,
        brief_refs: Vec::new(),
        workspace_read_only: false,
        record_context: None,
        resume_from: None,
        host_out: None,
        max_turns_override: None,
        timeout_override_seconds: None, // (#2480)
        role_id: crate::crew::loader::RADIO_HOST_ROLE_ID.to_string(),
        message: user_message.to_string(),
        session: crate::radio::radio_session("radio-host"),
        timeout_seconds: 300,
        skip_preflight: false,
        json: false,
        workdir: None,
        phase_id: None,
        machine,
        wait: true,
        compaction: crate::crew::dispatch::CompactionDispatchArgs::default(),
        // The session picker wins over `radio.answerer_profile`, which wins over the role binding. Why: #1698.
        profile_name,
        config_path: None,
        force_container: false,
        max_completion_tokens: Some(cap),
        image: None,
        sandbox: None,
        model_base_url_override: None,
        step_id: None,
        system_prompt_override,
        lab_inputs: None,
        project_role_commit: None,
    }
}

/// The receiver answers `check` with every gate a real job meets, so a refusal comes back typed and radio never
/// sends a job it was told would be refused.
fn submit_after_check<T>(
    address: &str,
    role: &str,
    boundary: Option<crate::fleet::Boundary>,
    check: impl FnOnce(&str, &str, Option<crate::fleet::Boundary>) -> crate::fleet::CheckOutcome,
    submit: impl FnOnce() -> Result<T>,
) -> Result<T> {
    use crate::fleet::CheckOutcome;
    match check(address, role, boundary) {
        CheckOutcome::Routable { .. } => submit(),
        CheckOutcome::Refused { code, reason } => Err(crate::fleet::SubmitRefused { code, reason }.into()),
        CheckOutcome::Unanswered { detail } => Err(SeatUnreachable { detail }.into()),
    }
}

/// Distinct from a reply radio rejected: this one says nothing about the question or about darkmux.
#[derive(Debug)]
pub struct SeatUnavailable {
    why: String,
}

impl std::fmt::Display for SeatUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the answering seat was unavailable: {}", self.why)
    }
}

impl std::error::Error for SeatUnavailable {}

/// The one failure radio answers past, on this machine's own seat; nothing was sent. Why: #3116.
#[derive(Debug)]
pub struct SeatUnreachable {
    detail: String,
}

impl std::fmt::Display for SeatUnreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the route could not be checked: {}", self.detail)
    }
}

impl std::error::Error for SeatUnreachable {}

/// The `role_profiles.radio-host` binding when it names no other machine, else `default_profile`. Why: #3116.
fn local_fallback_profile(
    binding: Option<&str>,
    default_profile: Option<&str>,
    names_here: impl Fn(&str) -> bool,
) -> Option<String> {
    let local_binding = binding
        .and_then(|b| darkmux_types::profile_address::ProfileAddress::parse(b).ok())
        .filter(|a| a.machine.as_deref().is_none_or(&names_here))
        .map(|a| a.profile);
    local_binding.or_else(|| default_profile.map(str::to_string))
}

/// One step only, and the reason the peer was not reached is shown (a missing token or a pin mismatch must not
/// be answered around silently). Every other failure is returned as it was. Why: #3116.
fn with_local_fallback(
    address: &str,
    primary: impl FnOnce() -> Result<String>,
    fallback: impl FnOnce() -> Result<String, String>,
    run_local: impl FnOnce(&str) -> Result<String>,
) -> Result<String> {
    let e = match primary() {
        Ok(text) => return Ok(text),
        Err(e) => e,
    };
    let Some(unreachable) = e.chain().find_map(|c| c.downcast_ref::<SeatUnreachable>()) else {
        return Err(e);
    };
    // A stop, not the peer, ended the wait. Why: #3732.
    if darkmux_types::interrupt::is_set() {
        return Err(e);
    }
    let profile = match fallback() {
        Ok(profile) => profile,
        Err(why) => return Err(anyhow::anyhow!("{e:#}; no seat here could answer instead: {why}")),
    };
    match run_local(&profile) {
        Ok(text) => {
            note_fallback(Some(format!(
                "Answered here by `{profile}`, because `{address}` could not be reached ({}).",
                unreachable.detail
            )));
            Ok(text)
        }
        Err(local) => Err(anyhow::anyhow!("{e:#}; this machine's own seat, `{profile}`, also failed: {local:#}")),
    }
}

thread_local! {
    /// Set by the production call and taken by [`answer`] on the same thread, so the reply stays the seat's own words. Why: #3116.
    static FALLBACK_NOTE: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

fn note_fallback(note: Option<String>) {
    FALLBACK_NOTE.with(|n| *n.borrow_mut() = note);
}

/// Nothing about darkmux's features and no catalog: the question was never judged unanswerable.
pub fn seat_unavailable_notice(e: &anyhow::Error) -> Option<String> {
    let seat = e.chain().find_map(|c| c.downcast_ref::<SeatUnavailable>())?;
    Some(format!("radio: {seat}. Your question was not answered."))
}

/// The same seat resolution the dispatch uses, so the instance checked is the instance sent to. `None` for a hosted,
/// unresolvable or peer seat. Why: #2917.
pub fn answering_seat_target(overrides: &AnswererOverrides) -> Option<crate::crew::dispatch::LocalTarget> {
    match resolved_answering_seat(overrides) {
        Ok(AnsweringSeat::Here { explicit }) => {
            crate::crew::dispatch::dispatch_local_target("radio-host", explicit.as_deref(), None)
        }
        Ok(AnsweringSeat::Peer { .. }) | Err(_) => None,
    }
}

/// Decided before anything is sent, so the request never queues inside LM Studio. Why: #2917.
#[derive(Debug, Clone)]
pub enum LiveAnswer {
    Answered(AnswerOutcome),
    Busy(crate::radio_busy::BusyReport),
}

/// The one call site for both the ACP channel and the CLI. Checks busy first, before the data boundary and before
/// grounding is assembled. Why: #2917.
pub fn answer_live(
    text: &str,
    catalog: &[CatalogEntry],
    shelf: &ArtifactShelf,
    overrides: &AnswererOverrides,
    surface: RadioSurface,
) -> Result<LiveAnswer> {
    if let Some(busy) = crate::radio_busy::answering_seat_busy(overrides) {
        return Ok(LiveAnswer::Busy(busy));
    }
    // The boundary is decided here, before assembly: the dispatch only sees the finished message. Why: #1698.
    let scope = grounding_scope_for(overrides);
    if scope == GroundingScope::RemoteSafe {
        eprintln!(
            "[darkmux-acp] radio answering seat resolves to a REMOTE endpoint — grounding limited \
             to the command catalog and `--help`; the config surface, mission board, artifact \
             shelf, and any deep artifact are withheld (they never leave this machine)."
        );
    }
    let fleet = (scope == GroundingScope::Full).then(fleet_grounding).flatten();
    answer(text, catalog, shelf, fleet.as_deref(), scope, surface, &mut |m: &str, boundary| {
        dispatch_answerer_call_with(m, overrides, surface, boundary)
    })
    .map(LiveAnswer::Answered)
    .context("dispatching the radio answering seat")
}

/// The same view `machine list` and `GET /fleet/view` give. `None` when it lists no machine.
pub fn fleet_grounding() -> Option<String> {
    let view = crate::machine_list::local_fleet_view();
    (!view.machines.is_empty()).then(|| crate::machine_list::render_grounding(&view))
}

/// Empty on a registry load failure, so the picker degrades instead of breaking `session/new`. Why: #1698.
pub fn available_profile_names() -> Vec<String> {
    darkmux_profiles::profiles::load_registry(None)
        .map(|loaded| loaded.registry.profiles.keys().cloned().collect())
        .unwrap_or_default()
}

/// The ACP v1 schema has no numeric config-option kind, so the 0-100 dial is a preset ladder. Why: #1698.
pub const HUMOR_PRESETS: &[u8] = &[10, 50, 75, 100];

#[cfg(test)]
mod tests {

    #[test]
    fn a_profile_address_is_a_peer_seat() {
        assert_eq!(
            answering_seat_from(Some("deep@studio"), None),
            Ok(AnsweringSeat::Peer { profile: "deep".into(), machine: "studio".into() })
        );
    }

    #[test]
    fn an_address_bound_to_the_radio_host_role_is_a_peer_seat() {
        assert_eq!(
            answering_seat_from(None, Some("deep@studio")),
            Ok(AnsweringSeat::Peer { profile: "deep".into(), machine: "studio".into() })
        );
    }


    fn hub_says(profile: Option<&str>) -> Option<crate::fleet_defaults::HubDefaultSeen> {
        use crate::fleet_defaults::{HubDefaultOrigin, HubDefaultSeen};
        use darkmux_serve::machine_card::{CardFleetDefaults, CardRadioDefaults, FLEET_DEFAULTS_VERSION};
        Some(HubDefaultSeen {
            hub: "studio".into(),
            seen_at_ms: 1_000,
            origin: HubDefaultOrigin::Live,
            defaults: CardFleetDefaults {
                version: FLEET_DEFAULTS_VERSION,
                radio: CardRadioDefaults { answerer_profile: profile.map(str::to_string) },
            },
        })
    }

    fn reference(picker: Option<&str>, own: Option<&str>, binding: Option<&str>, hub: Option<&str>) -> SeatReference {
        seat_reference(&SeatInputs { picker, own, binding }, || hub_says(hub))
    }

    /// Why: #3022.
    #[test]
    fn the_seat_is_own_then_hub_then_built_in() {
        let r = reference(None, Some("mine"), None, Some("deep@studio"));
        assert_eq!((r.explicit.as_deref(), r.source), (Some("mine"), SeatSource::OwnSetting));
        let r = reference(Some("picked"), Some("mine"), None, Some("deep@studio"));
        assert_eq!((r.explicit.as_deref(), r.source), (Some("picked"), SeatSource::Session));
        let r = reference(None, None, Some("bound"), Some("deep@studio"));
        assert_eq!((r.binding.as_deref(), r.explicit, r.source), (Some("bound"), None, SeatSource::OwnSetting));
        let r = reference(None, None, None, Some("deep@studio"));
        assert_eq!(r.explicit.as_deref(), Some("deep@studio"));
        assert!(matches!(r.source, SeatSource::HubDefault(_)));
        let r = reference(None, None, None, None);
        assert_eq!((r.explicit, r.binding, r.source), (None, None, SeatSource::BuiltIn));
        let r = reference(None, None, None, None);
        assert_eq!(r.source, SeatSource::BuiltIn, "a hub that states no default leaves the built-in");
        for set in [(Some("p"), None, None), (None, Some("o"), None), (None, None, Some("b"))] {
            seat_reference(&SeatInputs { picker: set.0, own: set.1, binding: set.2 }, || panic!("the hub was asked"));
        }
    }

    /// Why: #3022.
    #[test]
    fn the_provenance_line_says_whose_word_the_seat_is() {
        let peer = AnsweringSeat::Peer { profile: "deep".into(), machine: "studio".into() };
        let line = |source| SeatProvenance::of(&peer, source).describe(181_000);
        assert_eq!(line(SeatSource::OwnSetting), "deep@studio, this machine's setting");
        assert_eq!(line(SeatSource::Session), "deep@studio, chosen for this session");
        assert_eq!(
            line(SeatSource::HubDefault(hub_says(Some("deep@studio")).unwrap())),
            "deep@studio, fleet default from the hub, last seen 3m ago"
        );
        let mut saved = hub_says(Some("deep@studio")).unwrap();
        saved.origin = crate::fleet_defaults::HubDefaultOrigin::LastKnown;
        let l = line(SeatSource::HubDefault(saved));
        assert!(l.starts_with("deep@studio, fleet default from the hub, last seen 3m ago") && l.contains("could not be reached"), "{l}");
        let built_in = SeatProvenance::of(&AnsweringSeat::Here { explicit: None }, SeatSource::BuiltIn);
        assert_eq!(built_in.describe(0), "this machine's default profile, built-in");
    }

    /// Why: #3022.
    #[serial_test::serial]
    #[test]
    fn a_hub_default_that_names_no_machine_is_refused() {
        let _g = darkmux_types::config_access::set_config_for_test(Default::default());
        let o = AnswererOverrides::default();
        let err = resolve_answering(&o, || hub_says(Some("deep"))).unwrap_err();
        assert!(err.contains("fleet default from the hub") && err.contains("<profile>@<machine>"), "{err}");
        let err = resolve_answering(&o, || hub_says(Some("a@b@c"))).unwrap_err();
        assert!(err.contains("fleet default from the hub"), "{err}");
        let (seat, source) = resolve_answering(&o, || hub_says(Some("deep@studio"))).unwrap();
        assert_eq!(seat, AnsweringSeat::Peer { profile: "deep".into(), machine: "studio".into() });
        assert!(matches!(source, SeatSource::HubDefault(_)));
    }

    #[test]
    fn the_explicit_reference_wins_over_the_role_binding() {
        assert_eq!(
            answering_seat_from(Some("mine"), Some("deep@studio")),
            Ok(AnsweringSeat::Here { explicit: Some("mine".into()) })
        );
        assert_eq!(
            answering_seat_from(Some("deep@studio"), Some("mine")),
            Ok(AnsweringSeat::Peer { profile: "deep".into(), machine: "studio".into() })
        );
    }

    #[test]
    fn an_unaddressed_binding_stays_with_dispatch_to_resolve() {
        assert_eq!(answering_seat_from(None, Some("mine")), Ok(AnsweringSeat::Here { explicit: None }));
        assert_eq!(answering_seat_from(None, None), Ok(AnsweringSeat::Here { explicit: None }));
    }

    #[test]
    fn a_malformed_address_is_refused_naming_it() {
        for bad in ["deep@", "@studio", "a@b@c", "deep@stu dio"] {
            let err = answering_seat_from(Some(bad), None).unwrap_err();
            assert!(err.contains(bad), "the refusal names `{bad}`: {err}");
        }
    }

    #[test]
    fn a_peer_seat_is_not_a_hosted_endpoint_and_has_no_local_instance_to_check() {
        let o = AnswererOverrides { profile_name: Some("deep@studio".into()), humor: None };
        assert_eq!(grounding_scope_for(&o), GroundingScope::Full);
        assert_eq!(answering_seat_target(&o), None);
    }

    /// A throwaway machine: `DARKMUX_HOME`, a registry with a hosted-endpoint
    /// profile `cloud` and a local profile `deep`, and this machine's id.
    struct SeatEnv {
        _home: tempfile::TempDir,
        _guards: Vec<EnvGuard>,
    }

    impl SeatEnv {
        fn new(machine_id: Option<&str>) -> Self {
            let home = tempfile::TempDir::new().unwrap();
            let profiles = home.path().join("profiles.json");
            std::fs::write(
                &profiles,
                r#"{"profiles":{"cloud":{"models":[{"id":"hosted-model","n_ctx":32000,"endpoint":"mock"}]},
                                "deep":{"models":[{"id":"local-deep","n_ctx":8000}]}},
                    "endpoints":{"mock":{"url":"http://127.0.0.1:9/v1"}},
                    "default_profile":"deep"}"#,
            )
            .unwrap();
            let mut guards = vec![
                EnvGuard::set("DARKMUX_HOME", home.path().to_str().unwrap()),
                EnvGuard::set("DARKMUX_PROFILES", profiles.to_str().unwrap()),
                EnvGuard::set("DARKMUX_RADIO_ANSWERER_PROFILE", ""),
            ];
            if let Some(id) = machine_id {
                guards.push(EnvGuard::set("DARKMUX_MACHINE_ID", id));
            }
            Self { _home: home, _guards: guards }
        }
    }

    fn seat_overrides(reference: &str) -> AnswererOverrides {
        AnswererOverrides { profile_name: Some(reference.into()), humor: None }
    }

    /// `dispatch_routed_via` runs an address naming this machine here, so `cloud@<this machine>` withholds like `cloud`.
    #[test]
    #[serial_test::serial]
    fn an_address_naming_this_machine_is_a_local_seat_for_the_data_boundary() {
        let _env = SeatEnv::new(Some("Laptop"));
        assert_eq!(grounding_scope_for(&seat_overrides("cloud")), GroundingScope::RemoteSafe);
        assert_eq!(grounding_scope_for(&seat_overrides("cloud@laptop")), GroundingScope::RemoteSafe);
        assert_eq!(grounding_scope_for(&seat_overrides("deep@LAPTOP")), GroundingScope::Full);
        assert_eq!(
            resolved_answering_seat(&seat_overrides("deep@laptop")),
            Ok(AnsweringSeat::Here { explicit: Some("deep".into()) })
        );
        // Another machine stays a peer.
        assert_eq!(grounding_scope_for(&seat_overrides("cloud@studio")), GroundingScope::Full);
    }

    #[test]
    #[serial_test::serial]
    fn a_seat_addressed_at_this_machine_is_grounded_by_where_its_model_runs() {
        let _env = SeatEnv::new(Some("Laptop"));
        let safe = build_answer_message(
            "what is loaded?",
            &assemble_grounding("what is loaded?", &fixture_catalog(), &ArtifactShelf::default(), None, GroundingScope::RemoteSafe, RadioSurface::Cli),
        );
        let scope = grounding_scope_for(&seat_overrides("cloud@laptop"));
        let (out, seen) = ask_recording(scope, |_| Ok("ok".into()));
        assert!(out.is_ok());
        assert_eq!(seen, vec![(safe, None)], "a hosted seat here: one ask, safe grounding, no boundary");

        let scope = grounding_scope_for(&seat_overrides("deep@laptop"));
        let (_, seen) = ask_recording(scope, |_| Ok("ok".into()));
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].1, Some(crate::fleet::Boundary::ManagedOnly), "a local seat here is grounded in full");
    }

    /// Why: #2917.
    #[test]
    #[serial_test::serial]
    fn the_busy_check_targets_a_local_seat_and_never_a_peer() {
        let _env = SeatEnv::new(Some("laptop"));
        let target = answering_seat_target(&seat_overrides("deep")).expect("a local profile has an instance");
        assert_eq!(target.model_key, "local-deep");
        assert_eq!(answering_seat_target(&seat_overrides("deep@studio")), None);
        assert_eq!(answering_seat_target(&seat_overrides("cloud")), None, "a hosted seat has no local instance");
        assert!(answering_seat_target(&seat_overrides("deep@laptop")).is_some(), "this machine's own address is local");
    }

    fn refused(code: crate::fleet::RefusalCode) -> anyhow::Error {
        anyhow::Error::from(crate::fleet::SubmitRefused { code, reason: "the peer said no".into() })
            .context("the answering seat `cloud@studio`")
    }

    fn ask_recording(
        scope: GroundingScope,
        mut script: impl FnMut(usize) -> Result<String>,
    ) -> (Result<String>, Vec<(String, Option<crate::fleet::Boundary>)>) {
        let mut seen = Vec::new();
        let shelf = ArtifactShelf::default();
        let out = ask_answering_seat("what is loaded?", &fixture_catalog(), &shelf, None, scope, RadioSurface::Cli, &mut |m: &str, b| {
            seen.push((m.to_string(), b));
            script(seen.len() - 1)
        });
        (out, seen)
    }

    #[test]
    fn a_boundary_refusal_is_asked_again_once_with_safe_grounding() {
        let (out, seen) = ask_recording(GroundingScope::Full, |i| match i {
            0 => Err(refused(crate::fleet::RefusalCode::Boundary)),
            _ => Ok("the safe answer".into()),
        });
        assert_eq!(out.unwrap(), "the safe answer");
        assert_eq!(seen.len(), 2, "one re-submit");
        assert_eq!(seen[0].1, Some(crate::fleet::Boundary::ManagedOnly));
        assert_eq!(seen[1].1, None, "the re-submit carries no boundary");
        assert!(seen[0].0.len() > seen[1].0.len(), "the second message is the smaller, hosted-safe grounding");
        assert_eq!(
            seen[1].0,
            build_answer_message(
                "what is loaded?",
                &assemble_grounding("what is loaded?", &fixture_catalog(), &ArtifactShelf::default(), None, GroundingScope::RemoteSafe, RadioSurface::Cli)
            )
        );

        let (out, seen) = ask_recording(GroundingScope::Full, |_| Err(refused(crate::fleet::RefusalCode::Boundary)));
        assert!(out.is_err());
        assert_eq!(seen.len(), 2, "a second boundary refusal is the end of it");
    }

    #[test]
    fn only_a_boundary_code_triggers_the_resubmit() {
        for code in [crate::fleet::RefusalCode::Busy, crate::fleet::RefusalCode::Unknown, crate::fleet::RefusalCode::ProfileNotAllowed] {
            let (out, seen) = ask_recording(GroundingScope::Full, |_| Err(refused(code)));
            assert!(out.is_err());
            assert_eq!(seen.len(), 1, "{code:?} is not a boundary refusal");
        }
        let (out, seen) = ask_recording(GroundingScope::Full, |_| Err(anyhow::anyhow!("managed_only boundary hosted endpoint")));
        assert!(out.is_err());
        assert_eq!(seen.len(), 1, "a sentence is never parsed");
        let (out, seen) = ask_recording(GroundingScope::RemoteSafe, |_| Ok("fine".into()));
        assert_eq!(out.unwrap(), "fine");
        assert_eq!(seen.iter().map(|(_, b)| *b).collect::<Vec<_>>(), vec![None], "safe grounding needs no boundary");
    }

    fn routable() -> crate::fleet::CheckOutcome {
        crate::fleet::CheckOutcome::Routable {
            profile: "host".into(),
            report: crate::fleet::CheckReport { endpoint: crate::fleet::EndpointClass::Managed, seat: crate::fleet::SeatOutlook::Free },
        }
    }

    #[test]
    fn a_job_the_receiver_would_refuse_is_never_submitted() {
        use crate::fleet::{CheckOutcome, RefusalCode};
        let submitted = std::cell::Cell::new(0);
        let submit = || {
            submitted.set(submitted.get() + 1);
            Ok("sent")
        };
        for code in [RefusalCode::NotListed, RefusalCode::RoleNotAllowed, RefusalCode::ProfileNotAllowed, RefusalCode::Busy, RefusalCode::Boundary] {
            let refusal = CheckOutcome::Refused { code, reason: "the receiver said no".into() };
            let err = submit_after_check("host@studio", "radio-host", None, |_, _, _| refusal, submit).unwrap_err();
            assert_eq!(err.downcast_ref::<crate::fleet::SubmitRefused>().map(|r| r.code), Some(code), "{err:#}");
        }
        let unanswered = CheckOutcome::Unanswered { detail: "studio did not answer".into() };
        let err = submit_after_check("host@studio", "radio-host", None, |_, _, _| unanswered, submit).unwrap_err();
        assert!(format!("{err:#}").contains("studio did not answer"), "{err:#}");
        assert_eq!(submitted.get(), 0, "no refused or unchecked route was submitted to");

        // The inverse: a routable check submits exactly once, with the address, role and boundary the caller named.
        let asked = std::cell::RefCell::new(Vec::new());
        let out = submit_after_check(
            "host@studio",
            "radio-host",
            Some(crate::fleet::Boundary::ManagedOnly),
            |a, r, b| {
                asked.borrow_mut().push((a.to_string(), r.to_string(), b));
                routable()
            },
            submit,
        );
        assert_eq!(out.unwrap(), "sent");
        assert_eq!(submitted.get(), 1);
        assert_eq!(asked.into_inner(), [("host@studio".to_string(), "radio-host".to_string(), Some(crate::fleet::Boundary::ManagedOnly))]);
    }

    #[test]
    fn a_boundary_check_refusal_re_asks_safe_without_a_submit() {
        use crate::fleet::{Boundary, CheckOutcome, RefusalCode};
        let submits = std::cell::RefCell::new(Vec::new());
        let shelf = ArtifactShelf::default();
        let out = ask_answering_seat("what is loaded?", &fixture_catalog(), &shelf, None, GroundingScope::Full, RadioSurface::Cli, &mut |m: &str, b| {
            submit_after_check(
                "host@studio",
                "radio-host",
                b,
                |_, _, boundary| match boundary {
                    Some(Boundary::ManagedOnly) => CheckOutcome::Refused { code: RefusalCode::Boundary, reason: "hosted".into() },
                    _ => routable(),
                },
                || {
                    submits.borrow_mut().push((m.len(), b));
                    Ok("the safe answer".to_string())
                },
            )
        });
        assert_eq!(out.unwrap(), "the safe answer");
        let submits = submits.into_inner();
        assert_eq!(submits.len(), 1, "only the re-ask is ever sent");
        assert_eq!(submits[0].1, None);
    }

    #[test]
    fn a_seat_that_could_not_answer_is_reported_as_unavailable() {
        let shelf = ArtifactShelf::default();
        let mut refused_call = |_: &str, _: Option<crate::fleet::Boundary>| -> Result<String> {
            Err(refused(crate::fleet::RefusalCode::NotListed))
        };
        let err = answer("what is a profile?", &fixture_catalog(), &shelf, None, GroundingScope::Full, RadioSurface::Cli, &mut refused_call)
            .unwrap_err();
        let notice = seat_unavailable_notice(&err.context("dispatching the radio answering seat")).expect("a seat failure has a notice");
        assert!(notice.contains("the answering seat was unavailable") && notice.contains("the peer said no"), "{notice}");
        assert!(notice.contains("not answered"), "{notice}");
        for banned in ["Available commands", "mission launch", "does not define", "darkmux does not"] {
            assert!(!notice.contains(banned), "{banned}: {notice}");
        }
        assert!(notice.lines().count() <= 2, "one or two sentences: {notice}");

        let mut invented = |_: &str, _: Option<crate::fleet::Boundary>| -> Result<String> { Ok("Run `darkmux zzz-invented` now.".into()) };
        let err = answer("hi", &fixture_catalog(), &shelf, None, GroundingScope::Full, RadioSurface::Cli, &mut invented).unwrap_err();
        assert_eq!(seat_unavailable_notice(&err), None, "a rejected reply is not an unavailable seat: {err:#}");
    }

    /// Why: #3116.
    #[test]
    fn an_unanswered_route_check_is_typed_as_unreachable() {
        let unanswered = crate::fleet::CheckOutcome::Unanswered { detail: "studio did not answer".into() };
        let err = submit_after_check("host@studio", "radio-host", None, |_, _, _| unanswered, || Ok("sent")).unwrap_err();
        assert!(err.chain().any(|c| c.downcast_ref::<SeatUnreachable>().is_some()), "{err:#}");
        assert_eq!(format!("{err:#}"), "the route could not be checked: studio did not answer");
        let refused = crate::fleet::CheckOutcome::Refused { code: crate::fleet::RefusalCode::Busy, reason: "busy".into() };
        let err = submit_after_check("host@studio", "radio-host", None, |_, _, _| refused, || Ok("sent")).unwrap_err();
        assert!(err.chain().all(|c| c.downcast_ref::<SeatUnreachable>().is_none()), "a refusal is not unreachable: {err:#}");
    }

    /// Why: #3116.
    #[test]
    fn the_local_fallback_is_this_machines_own_seat() {
        let here = |m: &str| m == "macbook";
        assert_eq!(local_fallback_profile(Some("phi4"), Some("deep"), here).as_deref(), Some("phi4"));
        assert_eq!(local_fallback_profile(Some("phi4@macbook"), Some("deep"), here).as_deref(), Some("phi4"));
        assert_eq!(local_fallback_profile(Some("phi4-review@studio"), Some("deep"), here).as_deref(), Some("deep"));
        assert_eq!(local_fallback_profile(None, Some("deep"), here).as_deref(), Some("deep"));
        assert_eq!(local_fallback_profile(Some("a@b@c"), Some("deep"), here).as_deref(), Some("deep"));
        assert_eq!(local_fallback_profile(None, None, here), None);
        assert_eq!(local_fallback_profile(Some("x@studio"), None, here), None);
    }

    fn taken_note() -> Option<String> {
        FALLBACK_NOTE.with(|n| n.borrow_mut().take())
    }

    /// Why: #3116.
    #[test]
    fn an_unreachable_seat_is_answered_here_and_nothing_else_is() {
        let unreachable = || -> Result<String> {
            Err(anyhow::Error::new(SeatUnreachable { detail: "no fleet token is set".into() }).context("the answering seat `p@studio`"))
        };
        let local_ran = std::cell::RefCell::new(Vec::new());
        let run_local = |p: &str| -> Result<String> {
            local_ran.borrow_mut().push(p.to_string());
            Ok("local answer".into())
        };

        note_fallback(None);
        let text = with_local_fallback("p@studio", unreachable, || Ok("phi4".into()), run_local).unwrap();
        assert_eq!(text, "local answer");
        assert_eq!(
            taken_note().as_deref(),
            Some("Answered here by `phi4`, because `p@studio` could not be reached (no fleet token is set).")
        );
        assert_eq!(local_ran.borrow().as_slice(), ["phi4"]);

        local_ran.borrow_mut().clear();
        let text = with_local_fallback("p@studio", || Ok("peer answer".into()), || Ok("phi4".into()), run_local).unwrap();
        assert_eq!((text.as_str(), taken_note()), ("peer answer", None));
        let refused = || -> Result<String> { Err(refused(crate::fleet::RefusalCode::Busy)) };
        let err = with_local_fallback("p@studio", refused, || Ok("phi4".into()), run_local).unwrap_err();
        assert!(err.downcast_ref::<crate::fleet::SubmitRefused>().is_some(), "{err:#}");
        let after_send = || -> Result<String> { Err(anyhow::anyhow!("the job timed out on studio")) };
        let err = with_local_fallback("p@studio", after_send, || Ok("phi4".into()), run_local).unwrap_err();
        assert_eq!(format!("{err:#}"), "the job timed out on studio");
        assert!(local_ran.borrow().is_empty(), "nothing but an unreachable seat runs the local seat");
        assert_eq!(taken_note(), None);

        // No local seat to use: the failure, and why nothing here answered.
        let err = with_local_fallback("p@studio", unreachable, || Err("`cloud` runs on a hosted endpoint".into()), run_local).unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "the answering seat `p@studio`: the route could not be checked: no fleet token is set; \
             no seat here could answer instead: `cloud` runs on a hosted endpoint"
        );
        assert!(local_ran.borrow().is_empty());

        // Both fail: one error names both seats.
        let err = with_local_fallback("p@studio", unreachable, || Ok("phi4".into()), |_| Err(anyhow::anyhow!("LM Studio is not running")))
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("no fleet token is set") && msg.contains("`phi4`") && msg.contains("LM Studio is not running"), "{msg}");
        assert_eq!(taken_note(), None);
    }

    /// Why: #3116.
    #[test]
    fn a_hosted_or_busy_local_seat_is_not_answered_on() {
        let no = |_: &str| false;
        assert_eq!(usable_local_seat(Some("phi4".into()), no, no), Ok("phi4".into()));
        let hosted = usable_local_seat(Some("cloud".into()), |p| p == "cloud", no).unwrap_err();
        assert!(hosted.contains("`cloud`") && hosted.contains("hosted"), "{hosted}");
        let busy = usable_local_seat(Some("phi4".into()), no, |p| p == "phi4").unwrap_err();
        assert!(busy.contains("`phi4`") && busy.contains("busy"), "{busy}");
        let none = usable_local_seat(None, no, no).unwrap_err();
        assert!(none.contains("radio-host") && none.contains("default_profile"), "{none}");
    }

    /// Why: #3116.
    #[test]
    fn a_fallback_answer_is_rendered_under_its_label() {
        let shelf = ArtifactShelf::default();
        let mut call = |_: &str, _: Option<crate::fleet::Boundary>| -> Result<String> {
            note_fallback(Some("Answered here by `phi4`, because `p@studio` could not be reached (studio is off).".into()));
            Ok("Profiles name a model and a context.".into())
        };
        let out = answer("what is a profile?", &fixture_catalog(), &shelf, None, GroundingScope::Full, RadioSurface::Cli, &mut call).unwrap();
        assert_eq!(out.text, "Profiles name a model and a context.");
        assert_eq!(
            out.rendered,
            "Answered here by `phi4`, because `p@studio` could not be reached (studio is off).\n\nProfiles name a model and a context."
        );
        let mut plain = |_: &str, _: Option<crate::fleet::Boundary>| -> Result<String> { Ok("Plain.".into()) };
        let out = answer("again?", &fixture_catalog(), &shelf, None, GroundingScope::Full, RadioSurface::Cli, &mut plain).unwrap();
        assert_eq!(out.rendered, "Plain.");
    }

    /// Why: #3116.
    #[test]
    fn a_radio_host_binding_is_labeled_by_name() {
        let bound = SeatProvenance::of_with_binding(&AnsweringSeat::Here { explicit: None }, SeatSource::OwnSetting, Some("phi4"));
        assert_eq!(bound.describe(0), "phi4, this machine's setting");
        let none = SeatProvenance::of_with_binding(&AnsweringSeat::Here { explicit: None }, SeatSource::BuiltIn, None);
        assert_eq!(none.describe(0), "this machine's default profile, built-in");
    }

    #[test]
    fn a_malformed_address_fails_the_data_boundary_closed() {
        let o = AnswererOverrides { profile_name: Some("a@b@c".into()), humor: None };
        assert_eq!(grounding_scope_for(&o), GroundingScope::RemoteSafe);
        let err = dispatch_answerer_call_with("hi", &o, RadioSurface::Cli, None).unwrap_err();
        assert!(format!("{err:#}").contains("a@b@c"), "{err:#}");
    }

    use super::*;

    fn entry(id: &str, description: &str) -> CatalogEntry {
        CatalogEntry { id: id.to_string(), description: description.to_string(), hint: None, accepts_args: true }
    }

    fn fixture_catalog() -> Vec<CatalogEntry> {
        vec![entry("pr-list", "List open pull requests."), entry("review", "Run the review pipeline.")]
    }


    #[test]
    fn shelf_evicts_oldest_beyond_capacity() {
        let mut shelf = ArtifactShelf::default();
        for i in 0..(SHELF_CAPACITY + 2) {
            shelf.push(shelf_entry("pr-list", "", &format!("output {i}")));
        }
        let rendered: Vec<String> = shelf.entries().map(|e| e.rendered.clone()).collect();
        assert_eq!(rendered.len(), SHELF_CAPACITY);
        // The two OLDEST (0, 1) must be gone; the most recent SHELF_CAPACITY survive.
        assert!(!rendered.iter().any(|r| r == "output 0"));
        assert!(!rendered.iter().any(|r| r == "output 1"));
        assert!(rendered.iter().any(|r| r.contains("output 4")));
    }


    #[test]
    fn enforce_budget_drops_shelf_board_fleet_then_help_before_a_named_artifact() {
        // Every section within its own cap, the total past the hard cap: help and shelf tail yield before a named artifact.
        let big = |n: usize| "x".repeat(n);
        let mut sections = Sections {
            surface: Some("small".to_string()),
            catalog: Some(big(1_000)),
            config: Some(big(1_000)),
            board: Some(big(1_000)),
            fleet: Some(big(1_000)),
            help: Some(big(1_000)),
            shelf: vec![big(1_000), big(1_000), big(1_000)],
            deep_artifact: Some("THE NAMED ARTIFACT".to_string()),
        };
        // The hard cap is a private constant, so every section is inflated past it instead.
        sections.help = Some(big(HARD_CAP_CHARS));
        sections.shelf = vec![big(20_000), big(20_000), big(20_000)];
        sections.enforce_budget();
        assert!(sections.help.is_none(), "help goes once the shelf, board and fleet are gone");
        assert!(sections.shelf.is_empty() && sections.board.is_none() && sections.fleet.is_none(), "they go before help");
        assert_eq!(
            sections.deep_artifact.as_deref(),
            Some("THE NAMED ARTIFACT"),
            "a named deep artifact must survive trimming that only needed to drop help + shelf"
        );
        assert!(sections.total_chars() <= HARD_CAP_CHARS);
    }

    #[test]
    fn enforce_budget_is_a_noop_when_already_under_cap() {
        let mut sections = Sections {
            surface: Some("small".to_string()),
            catalog: Some("small".to_string()),
            config: Some("small".to_string()),
            board: Some("small".to_string()),
            fleet: Some("small".to_string()),
            help: Some("small".to_string()),
            shelf: vec!["small".to_string()],
            deep_artifact: Some("small".to_string()),
        };
        sections.enforce_budget();
        assert!(sections.help.is_some());
        assert_eq!(sections.shelf.len(), 1);
        assert!(sections.deep_artifact.is_some());
    }

    #[test]
    fn a_bundle_exactly_at_the_cap_drops_nothing() {
        let mut sections = Sections { catalog: Some("x".repeat(HARD_CAP_CHARS - 1)), board: Some("b".into()), ..Default::default() };
        sections.enforce_budget();
        assert_eq!(sections.board.as_deref(), Some("b"));
        sections.surface = Some("s".into());
        sections.enforce_budget();
        assert_eq!(sections.board, None, "one character over, the board goes");
    }

    /// Every block renders what this machine holds, not only its heading. Why: #3710.
    #[test]
    #[serial_test::serial]
    fn full_grounding_carries_the_catalog_the_config_the_board_and_the_named_mission() {
        use crate::crew::types::{MissionStatus, Phase, PhaseStatus};
        let home = tempfile::TempDir::new().unwrap();
        let _home = EnvGuard::set("DARKMUX_HOME", home.path().to_str().unwrap());
        std::fs::write(home.path().join("config.json"), r#"{"runtime":{"max_turns":4242}}"#).unwrap();
        let mut mission = board_mission("tidy-docs", MissionStatus::Active, 1, None);
        mission.description = "Tidy the docs".into();
        crate::crew::lifecycle::save_mission(&mission).unwrap();
        for (id, status) in [("read", PhaseStatus::Complete), ("write", PhaseStatus::Complete), ("check", PhaseStatus::Running)] {
            let phase: Phase = serde_json::from_value(serde_json::json!({
                "id": id, "mission_id": "tidy-docs", "description": id, "status": status, "created_ts": 1
            }))
            .unwrap();
            crate::crew::lifecycle::save_phase(&phase).unwrap();
        }
        let catalog = vec![CatalogEntry { id: "pr-list".into(), description: "list PRs".into(), hint: Some("a repo".into()), accepts_args: true }];

        let bundle = assemble_grounding(
            "how is mission tidy-docs doing?", &catalog, &ArtifactShelf::default(), None, GroundingScope::Full, RadioSurface::Cli,
        );

        assert!(bundle.contains("- pr-list: list PRs (hint: a repo)\n"), "the catalog: {bundle}");
        assert!(bundle.contains("\"max_turns\": 4242"), "the config: {bundle}");
        assert!(bundle.contains("1 mission(s) total"), "the board: {bundle}");
        assert!(bundle.contains("mission `tidy-docs` \u{2014} status: Active, 3 phase(s).\nTidy the docs\n"), "the mission: {bundle}");
        assert!(bundle.contains("phase `check` (Running)") && bundle.contains("  2/3 phases complete.\n"), "its phases: {bundle}");
    }

    #[test]
    fn a_shelf_entry_carries_the_time_it_was_written() {
        let clock = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let before = clock();
        let written = shelf_entry("review", "", "ok").timestamp_unix;
        assert!((before..=clock()).contains(&written), "{written} is not now ({before})");
    }

    // Against the pure core, so these run on CI without reading a real board. Why: #1714.

    fn board_mission(
        id: &str,
        status: crate::crew::types::MissionStatus,
        created: u64,
        finalized: Option<u64>,
    ) -> crate::crew::types::Mission {
        crate::crew::types::Mission {
            id: id.into(),
            description: id.into(),
            status,
            phase_ids: vec![],
            created_ts: created,
            started_ts: None,
            finalized_ts: finalized,
            source_input: None,
            ticket: None,
            spec: None,
            machine: None,
        }
    }

    /// Why: #1713.
    #[test]
    fn the_board_block_names_recent_missions_even_when_nothing_is_open() {
        use crate::crew::types::MissionStatus as M;
        let missions = vec![
            board_mission("review-old", M::Finalized, 100, Some(200)),
            board_mission("review-newest", M::Finalized, 100, Some(9_000)),
        ];
        let block = render_board_block_from(&missions).expect("block renders");
        assert!(
            block.contains("review-newest"),
            "a finalized mission must still be nameable — this is #1713: {block}"
        );
        let recent_line = block.lines().find(|l| l.starts_with("Most recent")).expect("line");
        // …and it must be FIRST, not merely present.
        let newest = recent_line.find("review-newest").unwrap();
        let older = recent_line.find("review-old").unwrap();
        assert!(newest < older, "newest-first ordering: {recent_line}");
    }

    /// `last_activity` is a max over whichever stamps are present: a mission finalized late outranks one created later.
    #[test]
    fn board_block_orders_by_last_touched_not_by_creation() {
        use crate::crew::types::MissionStatus as M;
        let missions = vec![
            board_mission("created-later-never-finished", M::Active, 5_000, None),
            board_mission("created-early-finalized-late", M::Finalized, 10, Some(8_000)),
        ];
        let block = render_board_block_from(&missions).expect("block renders");
        // Scoped to the recent line: an open mission also appears on the `Active:` line above it.
        let recent_line = block.lines().find(|l| l.starts_with("Most recent")).expect("line");
        let finalized_at = recent_line.find("created-early-finalized-late").unwrap();
        let created_at = recent_line.find("created-later-never-finished").unwrap();
        assert!(
            finalized_at < created_at,
            "a mission finalized at 8000 was touched more recently than one created at 5000: {recent_line}"
        );
    }

    #[test]
    fn board_block_caps_the_recent_list() {
        use crate::crew::types::MissionStatus as M;
        let missions: Vec<_> = (0..12)
            .map(|i| board_mission(&format!("m-{i}"), M::Finalized, 100, Some(1_000 + i as u64)))
            .collect();
        let block = render_board_block_from(&missions).expect("block renders");
        let recent_line = block.lines().find(|l| l.starts_with("Most recent")).expect("line");
        let named = (0..12).filter(|i| recent_line.contains(&format!("m-{i} ("))).count();
        assert_eq!(
            named, RECENT_MISSIONS_IN_BOARD_BLOCK,
            "the recent list is capped, not the whole board: {recent_line}"
        );
        // The cap keeps the NEWEST, which is the whole point.
        assert!(recent_line.contains("m-11"), "{recent_line}");
        assert!(!recent_line.contains("m-0 ("), "{recent_line}");
    }


    /// Why: #1717. Both ids are real observed shapes, so the marker is not just "contains digits".
    #[test]
    fn the_board_block_marks_minted_runs_and_leaves_named_missions_unmarked() {
        use crate::crew::types::MissionStatus as M;
        let missions = vec![
            board_mission("review-1785400940-136e76", M::Finalized, 100, Some(9_000)),
            board_mission("1616-compactor-fix", M::Active, 100, Some(8_000)),
        ];
        let block = render_board_block_from(&missions).expect("block renders");
        let recent_line = block.lines().find(|l| l.starts_with("Most recent")).expect("line");
        assert!(
            recent_line.contains("review-1785400940-136e76 (finalized, auto)"),
            "a machine-minted run must carry the auto marker: {recent_line}"
        );
        assert!(
            recent_line.contains("1616-compactor-fix (active)")
                && !recent_line.contains("1616-compactor-fix (active, auto)"),
            "an operator-named mission must NOT carry the auto marker: {recent_line}"
        );
    }

    /// Why: #1717. Both fixtures are `Finalized`, so only the floor can put them on the `Also tracking` line.
    #[test]
    fn the_board_block_surfaces_named_missions_even_when_runs_dominate_the_recent_list() {
        use crate::crew::types::MissionStatus as M;
        // More minted runs than the recent-list cap, all touched more
        // recently than either named mission below.
        let mut missions: Vec<_> = (0..(RECENT_MISSIONS_IN_BOARD_BLOCK + 3))
            .map(|i| {
                board_mission(
                    &format!("review-178540{i:04}-136e76"),
                    M::Finalized,
                    100,
                    Some(10_000 + i as u64),
                )
            })
            .collect();
        missions.push(board_mission("doom-loop-m4", M::Finalized, 1, Some(2)));
        missions.push(board_mission("1616-compactor-fix", M::Finalized, 1, Some(50)));

        let block = render_board_block_from(&missions).expect("block renders");
        let recent_line = block.lines().find(|l| l.starts_with("Most recent")).expect("line");
        assert!(
            !recent_line.contains("doom-loop-m4") && !recent_line.contains("1616-compactor-fix"),
            "precondition: the recent-list cap alone must NOT already include either named \
             mission, or this test isn't exercising the floor: {recent_line}"
        );
        let floor_line = block
            .lines()
            .find(|l| l.starts_with("Also tracking"))
            .expect("the floor line must be present when named missions are crowded out");
        assert!(
            floor_line.contains("doom-loop-m4"),
            "a named mission must reach the bundle via the floor line specifically, not \
             merely somewhere in the block: {floor_line}"
        );
        assert!(
            floor_line.contains("1616-compactor-fix"),
            "a second named mission should also surface within the floor line: {floor_line}"
        );
    }

    /// Why: #1717.
    #[test]
    fn the_active_paused_line_also_marks_minted_runs_dropped_from_the_recent_list() {
        use crate::crew::types::MissionStatus as M;
        let mut missions =
            vec![board_mission("dispatch-code-reviewer-1785589698-abc123", M::Active, 100, None)];
        // Pushes the minted run out of the top five without changing its status: only the `Active:` line can show it.
        missions.extend((0..RECENT_MISSIONS_IN_BOARD_BLOCK).map(|i| {
            board_mission(&format!("named-mission-{i}"), M::Finalized, 100, Some(9_000 + i as u64))
        }));

        let block = render_board_block_from(&missions).expect("block renders");
        let recent_line = block.lines().find(|l| l.starts_with("Most recent")).expect("line");
        assert!(
            !recent_line.contains("dispatch-code-reviewer-1785589698-abc123"),
            "precondition: the minted run must be crowded out of the recent list, or this \
             test isn't exercising the bug: {recent_line}"
        );
        let live_line = block.lines().find(|l| l.starts_with("Active")).expect("line");
        assert!(
            live_line.contains("dispatch-code-reviewer-1785589698-abc123 (auto)"),
            "a minted run that only surfaces via Active must still carry the auto \
             marker — an unmarked id here reads as a positive claim the user typed it: \
             {live_line}"
        );
    }

    /// Why: #1717.
    #[test]
    fn the_floor_excludes_ids_already_on_the_active_paused_line() {
        use crate::crew::types::MissionStatus as M;
        // Crowded out of the top five by the finalized runs below, but still on the `Active:` line.
        let mut missions = vec![board_mission("1616-compactor-fix", M::Active, 100, None)];
        missions.extend((0..RECENT_MISSIONS_IN_BOARD_BLOCK).map(|i| {
            board_mission(
                &format!("review-178540{i:04}-136e76"),
                M::Finalized,
                100,
                Some(10_000 + i as u64),
            )
        }));

        let block = render_board_block_from(&missions).expect("block renders");
        let recent_line = block.lines().find(|l| l.starts_with("Most recent")).expect("line");
        assert!(
            !recent_line.contains("1616-compactor-fix"),
            "precondition: the active mission must be crowded out of the recent list: \
             {recent_line}"
        );
        let live_line = block.lines().find(|l| l.starts_with("Active")).expect("line");
        assert!(
            live_line.contains("1616-compactor-fix"),
            "precondition: it must be on Active: {live_line}"
        );

        let occurrences = block.matches("1616-compactor-fix").count();
        assert_eq!(
            occurrences, 1,
            "an active named mission must appear exactly ONCE across the whole block, not \
             once on Active AND again on the floor's Also-tracking line: {block}"
        );
    }

    /// Why: #1717.
    #[test]
    fn the_floor_reaches_deeper_when_an_active_mission_is_excluded_from_it() {
        use crate::crew::types::MissionStatus as M;
        // Crowds `1616-compactor-fix` out of the top-5, same as the test
        // above.
        let mut missions = vec![board_mission("1616-compactor-fix", M::Active, 100, None)];
        missions.extend((0..RECENT_MISSIONS_IN_BOARD_BLOCK).map(|i| {
            board_mission(
                &format!("review-178540{i:04}-136e76"),
                M::Finalized,
                100,
                Some(10_000 + i as u64),
            )
        }));
        // Each older than `1616-compactor-fix`: a floor that only shrank by one would leave them out.
        missions.push(board_mission("older-named-a", M::Finalized, 1, Some(3)));
        missions.push(board_mission("older-named-b", M::Finalized, 1, Some(2)));
        missions.push(board_mission("older-named-c", M::Finalized, 1, Some(1)));

        let block = render_board_block_from(&missions).expect("block renders");
        let floor_line =
            block.lines().find(|l| l.starts_with("Also tracking")).expect("floor line present");
        assert!(
            !floor_line.contains("1616-compactor-fix"),
            "the active mission must not consume a floor slot it doesn't need — it's \
             already visible on Active: {floor_line}"
        );
        assert!(floor_line.contains("older-named-a"), "{floor_line}");
        assert!(floor_line.contains("older-named-b"), "{floor_line}");
        assert!(
            floor_line.contains("older-named-c"),
            "the freed slot must go to the NEXT-most-recent named mission, not sit empty: \
             {floor_line}"
        );
    }

    /// Why: #1717. The `Also tracking` line is last, so the whole-block truncation would cut it first.
    #[test]
    fn the_also_tracking_line_survives_truncation_at_the_worst_case_width() {
        use crate::crew::types::MissionStatus as M;

        // Exactly `BOARD_ID_CAP_CHARS` long, so `elide` never touches them: this tests the outer truncation.
        fn wide_id(prefix: &str) -> String {
            let base = format!("{prefix}-");
            let pad = BOARD_ID_CAP_CHARS.saturating_sub(base.chars().count());
            format!("{base}{}", "z".repeat(pad))
        }

        let mut missions = Vec::new();
        // 5 live (Active) rows — lowest recency, but always shown on the
        // Active line regardless of where recency puts them.
        for i in 0..5 {
            missions.push(board_mission(&wide_id(&format!("live{i}")), M::Active, 1, None));
        }
        // Mid recency: above the live rows, below the recent rows, so only the floor stands them up.
        for i in 0..NAMED_MISSION_FLOOR_IN_BOARD_BLOCK {
            missions.push(board_mission(
                &wide_id(&format!("floor{i}")),
                M::Finalized,
                100,
                Some(50_000 + i as u64),
            ));
        }
        // `RECENT_MISSIONS_IN_BOARD_BLOCK` recent rows — highest recency,
        // dominate the "Most recent" top-5 list outright.
        for i in 0..RECENT_MISSIONS_IN_BOARD_BLOCK {
            missions.push(board_mission(
                &wide_id(&format!("recent{i}")),
                M::Finalized,
                100,
                Some(100_000 + i as u64),
            ));
        }

        let block = render_board_block_from(&missions).expect("block renders");
        assert!(
            !block.ends_with("…[truncated]"),
            "today's worst case must fit under BOARD_CAP_CHARS — if this fails, the \
             arithmetic across BOARD_CAP_CHARS / BOARD_ID_CAP_CHARS / \
             RECENT_MISSIONS_IN_BOARD_BLOCK / NAMED_MISSION_FLOOR_IN_BOARD_BLOCK has \
             drifted and the floor is no longer guaranteed to reach the model: {block}"
        );
        let floor_line = block
            .lines()
            .find(|l| l.starts_with("Also tracking"))
            .expect("the floor line must survive truncation at today's worst-case width");
        for i in 0..NAMED_MISSION_FLOOR_IN_BOARD_BLOCK {
            let id = wide_id(&format!("floor{i}"));
            assert!(
                floor_line.contains(&id),
                "floor id {i} must appear IN FULL on the Also-tracking line, not truncated \
                 or dropped: {floor_line}"
            );
        }
    }

    #[test]
    fn the_named_floor_adds_nothing_when_the_recent_list_is_already_all_named() {
        use crate::crew::types::MissionStatus as M;
        let missions: Vec<_> = (0..RECENT_MISSIONS_IN_BOARD_BLOCK)
            .map(|i| board_mission(&format!("m-{i}"), M::Finalized, 100, Some(1_000 + i as u64)))
            .collect();
        let block = render_board_block_from(&missions).expect("block renders");
        assert!(
            !block.contains("Also tracking"),
            "no named missions were left to add — the floor line must not appear: {block}"
        );
    }

    #[test]
    fn board_block_counts_every_status_not_just_the_open_ones() {
        use crate::crew::types::MissionStatus as M;
        let missions = vec![
            board_mission("a", M::Active, 1, None),
            board_mission("f", M::Finalized, 1, Some(2)),
            board_mission("x", M::Aborted, 1, None),
        ];
        let block = render_board_block_from(&missions).expect("block renders");
        assert!(block.contains("1 active"), "{block}");
        assert!(block.contains("1 finalized"), "{block}");
        assert!(block.contains("1 aborted"), "{block}");
    }

    #[test]
    fn board_block_is_the_no_missions_line_when_there_are_none() {
        assert_eq!(render_board_block_from(&[]).unwrap(), "no missions yet.");
    }

    #[test]
    fn elide_marks_what_it_cut_and_leaves_short_ids_alone() {
        assert_eq!(elide("review-1786081556-0eea32", BOARD_ID_CAP_CHARS), "review-1786081556-0eea32");
        let long = "x".repeat(BOARD_ID_CAP_CHARS + 20);
        let cut = elide(&long, BOARD_ID_CAP_CHARS);
        assert!(cut.ends_with('…'), "an elided id must be visibly partial: {cut}");
        assert_eq!(cut.chars().count(), BOARD_ID_CAP_CHARS);
    }


    /// A shelf entry with content distinctive enough that finding it in the
    /// assembled bundle can't be a coincidence.
    fn shelf_with_private_output() -> ArtifactShelf {
        let mut shelf = ArtifactShelf::default();
        shelf.push(shelf_entry("review", "", "SECRET-DIFF-CONTENT-e7f1a2 leaked from a /review"));
        shelf
    }

    #[test]
    fn the_fleet_section_is_machine_local_only() {
        let shelf = ArtifactShelf::default();
        let ground = |scope| assemble_grounding("what is loaded on studio?", &fixture_catalog(), &shelf, Some("- studio: liveness live"), scope, RadioSurface::Cli);
        let full = ground(GroundingScope::Full);
        assert!(full.contains("Fleet (the user's machines running darkmux):\n- studio: liveness live"), "{full}");
        assert!(!ground(GroundingScope::RemoteSafe).contains("liveness live"), "a hosted seat must not get the fleet section");
        let none = assemble_grounding("hi", &fixture_catalog(), &shelf, None, GroundingScope::Full, RadioSurface::Cli);
        assert!(!none.contains("Fleet ("), "no view, no section");
    }

    #[test]
    fn remote_safe_grounding_withholds_the_shelf_config_and_board() {
        let grounding = assemble_grounding(
            "is this darkmux?",
            &fixture_catalog(),
            &shelf_with_private_output(),
            None,
            GroundingScope::RemoteSafe,
            RadioSurface::Panel,
        );
        assert!(
            !grounding.contains("SECRET-DIFF-CONTENT-e7f1a2"),
            "a remote-resolved answering seat must never be handed the artifact shelf — \
             after a /review it holds rendered output over the operator's private diff. \
             Got: {grounding}"
        );
        // The public surfaces still ship, or the seat couldn't answer
        // "is this darkmux?" / "what can I run?" at all on a remote machine.
        assert!(grounding.contains("pr-list"), "the command catalog is public and must survive: {grounding}");
    }

    /// The inverted case: an empty grounding would pass the test above just as happily.
    #[test]
    fn full_grounding_does_include_the_shelf() {
        let grounding = assemble_grounding(
            "is this darkmux?",
            &fixture_catalog(),
            &shelf_with_private_output(),
            None,
            GroundingScope::Full,
            RadioSurface::Panel,
        );
        assert!(
            grounding.contains("SECRET-DIFF-CONTENT-e7f1a2"),
            "a LOCAL answering seat must still get the shelf — otherwise the RemoteSafe test \
             above proves nothing about the boundary. Got: {grounding}"
        );
    }

    #[test]
    fn shelf_entries_are_truncated_at_write_time_not_only_at_assembly() {
        let huge = "x".repeat(SHELF_ENTRY_CAP_CHARS * 4);
        let entry = shelf_entry("review", "", &huge);
        assert!(
            entry.rendered.chars().count() <= SHELF_ENTRY_CAP_CHARS + 32,
            "stored {} chars — an unbounded store grows process RAM with every command the \
             operator ever runs, even though assembly can only ever read back {}",
            entry.rendered.chars().count(),
            SHELF_ENTRY_CAP_CHARS
        );
    }


    #[test]
    fn detect_mission_mention_extracts_the_token_after_mission() {
        assert_eq!(detect_mission_mention("what's up with mission foo-bar-2?"), Some("foo-bar-2".to_string()));
    }

    #[test]
    fn detect_mission_mention_case_insensitive_on_the_keyword() {
        assert_eq!(detect_mission_mention("check on Mission alpha please"), Some("alpha".to_string()));
        assert_eq!(detect_mission_mention("MISSION baz status"), Some("baz".to_string()));
    }

    #[test]
    fn detect_mission_mention_absent_returns_none() {
        assert_eq!(detect_mission_mention("is this darkmux?"), None);
    }


    #[test]
    fn answer_referencing_a_slash_command_gets_the_listing_appended() {
        let mut call = |_msg: &str, _boundary: Option<crate::fleet::Boundary>| -> Result<String> { Ok("Try running /mission launch pr-list to see them.".to_string()) };
        let shelf = ArtifactShelf::default();
        let outcome =
            answer("anything mergeable?", &fixture_catalog(), &shelf, None, GroundingScope::Full, RadioSurface::Panel, &mut call)
                .unwrap();
        assert!(outcome.rendered.len() > outcome.text.len(), "the listing must be appended: {outcome:?}");
    }

    #[test]
    fn answer_not_referencing_a_command_stays_bare() {
        let mut call = |_msg: &str, _boundary: Option<crate::fleet::Boundary>| -> Result<String> { Ok("darkmux is a local-AI orchestrator CLI.".to_string()) };
        let shelf = ArtifactShelf::default();
        let outcome = answer(
            "is this darkmux?",
            &fixture_catalog(),
            &shelf,
            None,
            GroundingScope::Full,
            RadioSurface::Panel,
            &mut call,
        )
        .unwrap();
        assert_eq!(outcome.text, outcome.rendered, "no command referenced — no listing appended: {outcome:?}");
    }

    #[test]
    fn answer_dispatch_error_propagates_as_err() {
        let mut call = |_msg: &str, _boundary: Option<crate::fleet::Boundary>| -> Result<String> { Err(anyhow::anyhow!("no model loaded")) };
        let shelf = ArtifactShelf::default();
        let result =
            answer("is this darkmux?", &fixture_catalog(), &shelf, None, GroundingScope::Full, RadioSurface::Panel, &mut call);
        assert!(result.is_err(), "a dispatch failure must propagate, not be swallowed into a bogus answer");
    }


    fn fixture_verb_index() -> Vec<crate::radio_index::VerbEntry> {
        vec![
            crate::radio_index::VerbEntry {
                path: "machine status".to_string(),
                summary: "Show loaded models.".to_string(),
                options: Vec::new(),
            },
            crate::radio_index::VerbEntry {
                path: "mission launch".to_string(),
                summary: "Launch a mission.".to_string(),
                options: vec!["<config_id>".to_string()],
            },
        ]
    }

    /// `true` costs the whole reply, so the false cases below are load-bearing.
    fn detects(reply: &str, surface: RadioSurface) -> bool {
        names_an_unrunnable_command(reply, &fixture_catalog(), &fixture_verb_index(), surface)
    }

    #[test]
    fn detects_an_invented_slash_command_on_the_panel_surface() {
        // Why: #1861. `/machine` was never in the catalog.
        assert!(detects("Run `/machine` to see your crew.", RadioSurface::Panel));
    }

    #[test]
    fn detects_a_real_slash_command_on_the_cli_surface() {
        // Why: #1861. A real catalog id, but the CLI has no shell that runs `/anything`.
        assert!(detects("Run `/pr-list` to see them.", RadioSurface::Cli));
    }

    #[test]
    fn leaves_a_real_slash_command_alone_on_the_panel_surface() {
        // The inverted case: a legitimate reference on its own surface passes.
        assert!(!detects("Run `/mission launch pr-list` to see them.", RadioSurface::Panel));
    }

    #[test]
    fn leaves_a_real_darkmux_verb_alone_on_either_surface() {
        for surface in [RadioSurface::Cli, RadioSurface::Panel] {
            assert!(
                !detects("Run `darkmux machine status` to see what's loaded.", surface),
                "a real darkmux verb must not trip the fallback on {surface:?}"
            );
        }
    }

    #[test]
    fn accepts_a_real_darkmux_verb_with_a_placeholder_argument() {
        assert!(!detects("Run `darkmux mission launch <config_id>` to start it.", RadioSurface::Cli));
    }

    #[test]
    fn detects_an_invented_darkmux_subcommand_on_either_surface() {
        // Why: #1861. Doubly invented: no such subcommand.
        for surface in [RadioSurface::Cli, RadioSurface::Panel] {
            assert!(
                detects("Run `darkmux machine roster` to see your crew.", surface),
                "an invented subcommand must be caught on {surface:?}"
            );
        }
    }

    #[test]
    fn leaves_non_command_backtick_content_alone() {
        assert!(!detects("Set `n_ctx` and `radio.humor` as you like.", RadioSurface::Cli));
    }

    #[test]
    fn answer_falls_back_rather_than_shipping_an_invented_command() {
        let mut call = |_msg: &str, _boundary: Option<crate::fleet::Boundary>| -> Result<String> { Ok("Run `/machine` to see your crew.".to_string()) };
        let shelf = ArtifactShelf::default();
        let err = answer(
            "how do I see my crew?",
            &fixture_catalog(),
            &shelf,
            None,
            GroundingScope::Full,
            RadioSurface::Panel,
            &mut call,
        )
        .expect_err("a reply naming an invented command must never reach the operator");
        assert!(format!("{err:#}").contains("cannot be run on this surface"), "{err:#}");
    }

    #[test]
    fn answer_never_appends_the_slash_listing_on_the_cli_surface() {
        // The reply names a real verb, so it ships; the question is only whether the slash listing gets appended. Why: #1861.
        let mut call =
            |_msg: &str, _boundary: Option<crate::fleet::Boundary>| -> Result<String> { Ok("Run `darkmux machine status` to see them.".to_string()) };
        let shelf = ArtifactShelf::default();
        let outcome = answer(
            "anything loaded?",
            &fixture_catalog(),
            &shelf,
            None,
            GroundingScope::Full,
            RadioSurface::Cli,
            &mut call,
        )
        .unwrap();
        assert_eq!(
            outcome.text, outcome.rendered,
            "the panel-only slash listing must never append on the CLI surface: {outcome:?}"
        );
    }

    // A false positive costs the whole answer. Why: #1861, #2050.

    #[test]
    fn leaves_a_backticked_absolute_path_alone() {
        // The grounding bundle is full of absolute paths, and none is a command.
        for surface in [RadioSurface::Cli, RadioSurface::Panel] {
            assert!(
                !detects("Your config lives at `/Users/kain/.darkmux/config.json` — edit it there.", surface),
                "an absolute path is not a command reference ({surface:?})"
            );
        }
    }

    #[test]
    fn a_path_next_to_an_invented_command_does_not_rescue_the_reply() {
        // The invented verb, not the path, is what caught it.
        assert!(detects(
            "Run `darkmux machine roster` then check `/Users/me/.darkmux/config.json`.",
            RadioSurface::Cli
        ));
    }

    #[test]
    fn leaves_a_home_relative_path_alone() {
        assert!(!detects("The registry is `~/.darkmux/profiles.json` on this machine.", RadioSurface::Cli));
        // The single-segment case is why `~` stays out of the decoration set: `~/runs` would become `/runs`.
        assert!(!detects("Your runs land in `~/runs` under the darkmux root.", RadioSurface::Cli));
    }

    #[test]
    fn leaves_urls_dates_and_prose_slashes_alone() {
        assert!(!detects(
            "See https://darkmux.com/docs, filed 9/12, and either read/write works.",
            RadioSurface::Cli
        ));
    }

    #[test]
    fn accepts_darkmux_help_and_version() {
        // The index holds leaves, yet `darkmux --help` is real on every build.
        for reply in [
            "Run `darkmux --help` to see everything.",
            "Run `darkmux -h` for the list.",
            "Check `darkmux --version` first.",
            "Try `darkmux machine --help` for that group.",
        ] {
            assert!(!detects(reply, RadioSurface::Cli), "help/version is real at every node: {reply}");
        }
    }

    #[test]
    fn still_rejects_an_invented_group_asking_for_help() {
        assert!(detects("Try `darkmux telepathy --help`.", RadioSurface::Cli));
    }


    #[test]
    fn detects_a_bare_unbackticked_invented_slash_command() {
        // Why: #1861.
        assert!(detects("Try running /machine to see them.", RadioSurface::Panel));
    }

    #[test]
    fn detects_a_bare_slash_command_with_trailing_punctuation() {
        // Trimmed before the shape test. An unadvertised slash token must now be framed, by decision. Why: #2050.
        assert!(detects("Run /machine.", RadioSurface::Panel));
        assert!(detects("Run `/machine`, then look at the board.", RadioSurface::Panel));
    }

    #[test]
    fn leaves_a_bare_real_slash_command_alone_on_the_panel_surface() {
        assert!(!detects("Try running /mission launch pr-list to see them.", RadioSurface::Panel));
    }

    #[test]
    fn leaves_a_fenced_code_block_alone() {
        // A coverage limit, pinned: a fence is quoted material.
        assert!(!detects("Like this:\n```\n/machine\n```\nThat is the shape.", RadioSurface::Cli));
    }

    /// Why: #3123.
    #[test]
    fn a_darkmux_command_line_in_a_fence_is_checked() {
        let live = command_verb_index();
        let judged = |reply: &str| names_an_unrunnable_command(reply, &fixture_catalog(), &live, RadioSurface::Cli);
        assert!(judged("To execute it:\n\n```\ndarkmux review\n```\n"), "an invented command in a fence");
        assert!(judged("Like so:\n```sh\n$ darkmux review --now\n```"), "behind a shell prompt");
        for prompt in ["./darkmux review", "kain@mac ~ % darkmux review", "sudo darkmux review", "/usr/local/bin/darkmux review"] {
            assert!(judged(&format!("```\n{prompt}\n```")), "after a prompt or path: {prompt}");
        }
        for reply in [
            "```\ndarkmux run list --json\n```",
            "```\n$ darkmux mission launch review\n```",
            "Output:\n```\ndarkmux dispatch: runtime=internal\n```",
            "```\nreview finished\n```",
        ] {
            assert!(!judged(reply), "a real command, or not a command: {reply}");
        }
    }


    #[test]
    fn detects_a_bare_catalog_id_named_as_something_to_run() {
        // Measured live: the seat said to run `review`, which sent the user to an unrecognized subcommand. Runnable on neither surface. Why: #2050.
        for surface in [RadioSurface::Cli, RadioSurface::Panel] {
            assert!(
                detects("Run `review` to execute the code review pipeline.", surface),
                "a bare catalog id is not an invocation on {surface:?}"
            );
        }
    }

    #[test]
    fn accepts_the_runnable_forms_of_the_same_catalog_command() {
        // The inverted case: the runnable forms must pass, or every reply about `review` collapses to the fallback.
        assert!(
            !detects("Run `darkmux mission launch review` to start it.", RadioSurface::Cli),
            "the CLI's own canonical form must pass"
        );
        assert!(
            !detects("Run `/mission launch review` to start it.", RadioSurface::Panel),
            "the panel's own canonical form must pass"
        );
    }

    #[test]
    fn leaves_a_catalog_id_alone_when_it_is_ordinary_prose() {
        // The backticks are the whole signal: an id is often an ordinary English word.
        for reply in [
            "I'll review your working-tree diff for bugs.",
            "The review config takes no arguments.",
            "Your review ran twice yesterday.",
        ] {
            assert!(!detects(reply, RadioSurface::Cli), "prose must never trip the fallback: {reply}");
        }
    }

    /// Why: #3123.
    #[test]
    fn a_backticked_catalog_id_used_as_a_name_is_not_an_instruction() {
        for surface in [RadioSurface::Cli, RadioSurface::Panel] {
            for reply in [
                "The `review` mission reviews a diff and needs a `diff` input.",
                "Use the `review` mission for that.",
                "The `review` config's inputs are a diff and a head commit.",
            ] {
                assert!(!detects(reply, surface), "a name, not an instruction, on {surface:?}: {reply}");
            }
            for reply in [
                "Run `review` to execute the pipeline.",
                "Use the following command: `review`",
                "The command is `review`.",
                "Start it with:\n\n`review`",
                "Steps:\n- `review`",
                "Next, `review`.",
                // The residual, stated: a bare mention with no noun after it
                // still reads as something to type.
                "`review` takes no arguments.",
            ] {
                assert!(detects(reply, surface), "something to type on {surface:?}: {reply}");
            }
        }
    }

    /// Why: #3123.
    #[test]
    fn the_named_reference_is_what_tripped_the_check() {
        let found = |reply: &str, surface| unrunnable_reference(reply, &fixture_catalog(), &fixture_verb_index(), surface);
        assert_eq!(found("Try /mission launch nope here.", RadioSurface::Panel).as_deref(), Some("/mission launch nope"));
        assert_eq!(found("Run Darkmux machine roster.", RadioSurface::Cli).as_deref(), Some("Darkmux machine roster"));
    }

    /// Why: #3123.
    #[test]
    fn an_http_route_is_not_a_slash_command() {
        for surface in [RadioSurface::Cli, RadioSurface::Panel] {
            for reply in [
                "It lists every run, the same union `GET /runs` serves.",
                "The daemon answers POST /fleet/work for that.",
            ] {
                assert!(!detects(reply, surface), "a route, on {surface:?}: {reply}");
            }
            assert!(detects("Run `/runs` to see them.", surface), "still a command when nothing says route");
            assert!(detects("Type GET /review to start.", surface), "an advertised id is a command whatever precedes it");
        }
    }

    /// Why: #3123.
    #[test]
    fn a_discarded_reply_names_the_reference_it_was_discarded_for() {
        let mut call = |_msg: &str, _boundary: Option<crate::fleet::Boundary>| -> Result<String> {
            Ok("You can list your crew. Run `darkmux machine roster` to see it.".to_string())
        };
        let err = answer(
            "who is on my crew?",
            &fixture_catalog(),
            &ArtifactShelf::default(),
            None,
            GroundingScope::Full,
            RadioSurface::Cli,
            &mut call,
        )
        .expect_err("an invented verb is discarded");
        assert!(format!("{err:#}").contains("darkmux machine roster"), "names the match: {err:#}");
    }

    #[test]
    fn leaves_a_backticked_span_that_is_not_a_catalog_id_alone() {
        // Only an EXACT id is a candidate — a config key or a near-miss
        // word must not be read as a command.
        for reply in ["Set `reviewer` in your profile.", "Check `radio.humor` first."] {
            assert!(!detects(reply, RadioSurface::Cli), "{reply}");
        }
    }

    // Crafted reply strings fed straight to the predicate; no model runs under test. Why: #2050.

    #[test]
    fn detects_an_invented_darkmux_verb_written_as_bare_prose() {
        // Why: #2050. Before the sweep, prose outside backticks was scanned only for `/` tokens.
        for surface in [RadioSurface::Cli, RadioSurface::Panel] {
            assert!(
                detects("You can run darkmux machine roster to see your crew from here.", surface),
                "an invented verb in bare prose must be caught on {surface:?}"
            );
        }
    }

    #[test]
    fn a_stray_backtick_does_not_blind_the_detector() {
        // Why: #2050. A backtick typed for an apostrophe used to flip every later span.
        assert!(
            detects("It`s set up — run darkmux machine roster to check.", RadioSurface::Cli),
            "an apostrophe typo must not hide the invented verb after it"
        );
        assert!(
            detects("Check `/Users/kain/.darkmux — then try running /machine.", RadioSurface::Panel),
            "an unclosed span must not hide the invented slash command after it"
        );
        assert!(
            detects("- first `bullet\n- then run darkmux machine roster\n", RadioSurface::Cli),
            "a formatting slip in an early bullet must not hide a later bullet's bad command"
        );
    }

    #[test]
    fn detects_a_capitalized_darkmux_reference() {
        // Why: #2050.
        assert!(detects("Run `Darkmux machine roster` to see your crew.", RadioSurface::Cli));
        assert!(detects("Try DARKMUX machine roster for that.", RadioSurface::Cli));
        // Span-only: `telepathy` is not a top-level verb, so only the quoted half can catch it.
        assert!(detects("Try `Darkmux telepathy --help`.", RadioSurface::Cli));
    }

    #[test]
    fn accepts_a_capitalized_real_darkmux_verb() {
        // The inverted case: only the binary name folds; the verb path stays case-sensitive.
        assert!(!detects("Run `Darkmux machine status` to see what's loaded.", RadioSurface::Cli));
    }

    #[test]
    fn detects_a_decorated_bare_slash_command() {
        // Why: #2050. A parenthetical or emphasis marker before the `/`.
        for reply in [
            "See your crew (/machine) for details.",
            "Run */machine* to see your crew.",
            "Check [/machine] for that.",
            "Use \"/machine\" instead.",
        ] {
            assert!(detects(reply, RadioSurface::Panel), "decoration must not hide a slash command: {reply}");
        }
    }


    #[test]
    fn leaves_an_unframed_single_segment_path_alone() {
        // Why: #2050. An unadvertised slash token is a command reference only when something frames it as one.
        for reply in [
            "The sandbox is mounted at /workspace in the container.",
            "Bookkeeping goes to /darkmux-out inside the container.",
            "It writes to /scratch on this box.",
            "Read /Makefile at the root.",
            "Logs are written to /tmp for now.",
            "It reads /etc for that.",
            "The daemon runs as /root here.",
            "Binaries land in /usr for a brew install.",
        ] {
            for surface in [RadioSurface::Cli, RadioSurface::Panel] {
                assert!(!detects(reply, surface), "an unframed path is not a command ({surface:?}): {reply}");
            }
        }
    }

    #[test]
    fn a_framed_single_segment_path_is_still_judged_and_that_is_the_residual_cost() {
        // A decision, pinned: a backticked single-segment path still costs the reply.
        assert!(detects("Your logs live in `/tmp` for now.", RadioSurface::Panel));
    }

    #[test]
    fn an_unframed_invented_slash_command_is_not_judged() {
        // The false negative the rule above buys: same id, same surface, framing is the only difference.
        assert!(!detects("The command is /machine.", RadioSurface::Panel));
        assert!(detects("Run /machine.", RadioSurface::Panel));
        assert!(detects("It is `/machine`.", RadioSurface::Panel));
    }

    #[test]
    fn leaves_a_multi_segment_path_alone_whatever_its_first_segment() {
        // The path shape guard: a second segment or an extension, independent of any cue.
        for reply in [
            "The build lands in /workspace/darkmux/target/debug/darkmux here.",
            "It wrote /scratch/run-42/trajectory.jsonl for that run.",
            "Read `/data/darkmux/flow.jsonl` for the raw records.",
            "The manifest is /manifest.json in the run directory.",
        ] {
            for surface in [RadioSurface::Cli, RadioSurface::Panel] {
                assert!(!detects(reply, surface), "a path is not a command reference ({surface:?}): {reply}");
            }
        }
    }

    #[test]
    fn an_underscore_in_a_command_id_survives_the_decoration_strip() {
        // `_` is legal in a command id; stripping it would turn a real command into an invented one.
        let catalog = vec![entry("pr_list", "List open pull requests.")];
        assert!(
            !names_an_unrunnable_command("Try /mission launch pr_list for that.", &catalog, &fixture_verb_index(), RadioSurface::Panel),
            "an underscored id must survive decoration stripping intact"
        );
    }

    #[test]
    fn an_advertised_id_is_judged_as_a_command_however_it_is_written() {
        // An advertised id as `/<id>` is a reference however written, and unrunnable everywhere.
        let catalog = vec![entry("tmp", "Temp things.")];
        let index = fixture_verb_index();
        for surface in [RadioSurface::Cli, RadioSurface::Panel] {
            assert!(
                names_an_unrunnable_command("Run /tmp to do it.", &catalog, &index, surface),
                "`/<config id>` is no command on {surface:?}"
            );
        }
        assert!(
            !names_an_unrunnable_command("Run /mission launch tmp to do it.", &catalog, &index, RadioSurface::Panel),
            "the panel's real form for that id is valid"
        );
    }

    #[test]
    fn the_mission_command_is_judged_by_its_verb_and_surface() {
        let catalog = vec![entry("review", "Code review.")];
        let index = fixture_verb_index();
        let judged = |reply: &str, surface| names_an_unrunnable_command(reply, &catalog, &index, surface);
        for ok in [
            "Try `/mission list` first.",
            "Run `/mission launch review`.",
            "Then `/mission show m-42`.",
            "The generic form is `/mission launch <id>`.",
            "Use /mission launch review, then wait.",
        ] {
            assert!(!judged(ok, RadioSurface::Panel), "a real panel form must pass: {ok}");
        }
        for invented in [
            "Run `/mission launch nosuchconfig`.",
            "Run `/mission finalize m-42`.",
            "Run `/mission launch`.",
            "Run `/mission show`.",
            "Run `/mission`.",
        ] {
            assert!(judged(invented, RadioSurface::Panel), "an invented form must be caught: {invented}");
        }
        assert!(judged("Run `/mission list`.", RadioSurface::Cli), "the CLI has no shell that runs /mission");
    }

    #[test]
    fn leaves_prose_about_darkmux_itself_alone() {
        // A reference is judged only when framed as an instruction; a sentence about darkmux is not.
        for reply in [
            "darkmux is an orchestrator for local models.",
            "darkmux config lives at ~/.darkmux/config.json.",
            "darkmux radio answers questions like this one.",
            "darkmux machine management happens through the roster.",
            "Everything darkmux loads is namespaced.",
            "See https://darkmux.com/docs for the guide.",
            // A cue IS present here; what saves it is the candidacy gate —
            // `instead` is not a top-level verb, so there is no reference.
            "Use darkmux instead of driving lms by hand.",
        ] {
            for surface in [RadioSurface::Cli, RadioSurface::Panel] {
                assert!(!detects(reply, surface), "prose about darkmux must not trip it ({surface:?}): {reply}");
            }
        }
    }

    #[test]
    fn a_bare_prose_darkmux_reference_is_judged_only_when_framed_as_an_instruction() {
        // The residual cost is the last assertion: an invented verb with no cue and no markup is missed.
        assert!(detects("Try darkmux machine roster for that.", RadioSurface::Cli));
        assert!(detects("$ darkmux machine roster", RadioSurface::Cli));
        assert!(
            !detects("darkmux machine roster sounds like a good feature request.", RadioSurface::Cli),
            "no cue, no markup: judged as prose, and this miss is the accepted cost"
        );
    }

    #[test]
    fn a_capitalized_invented_subverb_in_prose_is_still_caught() {
        // Why: #2050. Rejecting capitalized words collapsed this to the valid node `machine`.
        assert!(detects("Try darkmux machine Roster for that.", RadioSurface::Cli));
    }

    #[test]
    fn a_capitalized_stop_word_still_ends_a_candidate() {
        // Both assertions reach the stop list: neither carries punctuation at the boundary.
        assert!(!detects("Run darkmux machine\nAnd then check the board.", RadioSurface::Cli));
        assert!(!detects("Run darkmux machine And then check the board.", RadioSurface::Cli));
    }

    #[test]
    fn leaves_a_real_darkmux_verb_in_bare_prose_alone() {
        // The inverted case: a real verb named without backticks must pass.
        for reply in [
            "Run darkmux machine status to see what's loaded.",
            "Use darkmux mission launch review and wait for it.",
            "Try darkmux --help for the full list.",
            "You can run darkmux machine --help for that group.",
            "Run darkmux mission launch <config_id> when you're ready.",
        ] {
            assert!(!detects(reply, RadioSurface::Cli), "a real verb in prose must pass: {reply}");
        }
    }

    #[test]
    fn a_group_node_is_prose_unquoted_and_an_instruction_when_quoted() {
        // A real node that runs nothing: description in prose passes, handed over to type it is caught. Why: #2050.
        assert!(!detects("You can use darkmux machine to manage models.", RadioSurface::Cli));
        assert!(detects("Run `darkmux machine` to manage models.", RadioSurface::Cli));
    }

    #[test]
    fn a_sentence_final_invented_verb_is_caught() {
        // Why: #2050. The last word of a sentence carries its period, which used to truncate the candidate.
        for reply in [
            "Try darkmux machine roster.",
            "Try darkmux machine roster!",
            "Try darkmux machine roster?",
            "Try darkmux machine roster, then check the board.",
            "Run darkmux mission teleport.",
        ] {
            assert!(detects(reply, RadioSurface::Cli), "a clause boundary must not rescue an invention: {reply}");
        }
    }

    #[test]
    fn a_clause_boundary_ends_a_candidate_rather_than_extending_it() {
        // The inverted case: trimmed punctuation still ends the candidate.
        for reply in [
            "Run darkmux machine status. Then read the board.",
            "Run darkmux machine status, and the board will show it.",
            "Use darkmux mission launch review. It reports inline.",
            // Needs the break, not the trim: without it the candidate runs on into the next sentence.
            "Use darkmux machine. Models load fast on this box.",
        ] {
            assert!(!detects(reply, RadioSurface::Cli), "a real verb must survive its own sentence: {reply}");
        }
    }

    #[test]
    fn a_group_node_that_takes_a_positional_is_a_real_invocation() {
        // Against the live index: `lab run <workload>` must be in it. Why: #2050.
        let live = command_verb_index();
        assert!(
            live.iter().any(|v| v.path == "lab run"),
            "`lab run` takes a <workload> positional and must be in the index"
        );
        assert!(
            // drift-guard:allow lab run inspect — asserting the retirement
            live.iter().any(|v| v.path == "run inspect") && !live.iter().any(|v| v.path == "lab run inspect"),
            "the recorded-run verbs are `run`'s, and `lab run` is the launcher only"
        );
        for reply in ["Run darkmux lab run quick-q to smoke it.", "Try `darkmux lab run quick-q`."] {
            assert!(
                !names_an_unrunnable_command(reply, &fixture_catalog(), &live, RadioSurface::Cli),
                "the documented smoke command must not be called invented: {reply}"
            );
        }
    }

    #[test]
    fn a_group_node_without_a_positional_is_still_not_an_invocation() {
        // The inverted case: only a node clap says takes a positional is added.
        let live = command_verb_index();
        assert!(
            !live.iter().any(|v| v.path == "machine"),
            "`machine` is a pure namespace and must not become an invocation"
        );
        assert!(names_an_unrunnable_command(
            "Run `darkmux machine roster`.",
            &fixture_catalog(),
            &live,
            RadioSurface::Cli
        ));
    }

    #[test]
    fn a_stray_backtick_does_not_hide_a_correctly_quoted_command() {
        // An apostrophe slip steals the opening backtick; the command's own backticks still frame it.
        assert!(detects("It`s easy: `darkmux machine roster` lists your crew.", RadioSurface::Cli));
        assert!(detects("It`s easy: `/machine` lists your crew.", RadioSurface::Panel));
    }

    #[test]
    fn a_quoted_command_in_a_markdown_table_is_judged() {
        // A table cell: the backticks frame the first row, and the pipe is not framing.
        assert!(detects("| `darkmux machine roster` | lists your crew |", RadioSurface::Cli));
        assert!(
            !detects("| darkmux config lives here | see the docs |", RadioSurface::Cli),
            "a prose cell must not be read as an invocation"
        );
    }

    #[test]
    fn single_quotes_frame_a_reference_and_an_em_dash_does_not_break_a_cue() {
        // `'` is decoration, and a cue reaches past an em dash token.
        assert!(detects("run '/machine' from the panel.", RadioSurface::Panel));
        assert!(detects("Run \u{2018}/machine\u{2019} from the panel.", RadioSurface::Panel));
        assert!(detects("Run — darkmux machine roster.", RadioSurface::Cli));
        assert!(detects("- Run: darkmux machine roster.", RadioSurface::Cli));
    }

    #[test]
    fn a_cue_does_not_reach_across_a_whole_clause() {
        // A cue reaches past punctuation, never past another clause's words.
        assert!(
            !detects("Run the suite first — the board, the logs, darkmux config lives there.", RadioSurface::Cli),
            "a cue five words back must not frame a later description"
        );
        // Pins the constant, not a shape the seat produces.
        assert!(
            !detects("Run — — — darkmux machine roster.", RadioSurface::Cli),
            "the punctuation skip is bounded, not unlimited"
        );
    }

    #[test]
    fn closed_code_spans_yields_only_closed_spans() {
        // Only an odd backtick count tells the scanner from `split('`')`, so it is pinned directly.
        assert_eq!(closed_code_spans("Set `n_ctx` and `radio.humor` now."), vec!["n_ctx", "radio.humor"]);
        // One unmatched backtick opens a span that never closes and yields nothing.
        assert!(closed_code_spans("It`s set up — run the review now.").is_empty());
        assert_eq!(closed_code_spans("Use `n_ctx` here, or `review"), vec!["n_ctx"]);
    }

    #[test]
    fn a_flag_is_a_valid_first_word_of_a_prose_candidate() {
        // `--help` and `--version` are real at every node.
        assert!(!detects("Run darkmux --help for the full list.", RadioSurface::Cli));
        assert!(detects("Run darkmux --explain for the full list.", RadioSurface::Cli));
    }

    #[test]
    fn no_stop_word_collides_with_a_real_verb_token() {
        // Against the live index, so a verb added later fails here rather than in production.
        let index = command_verb_index();
        let tokens: std::collections::HashSet<String> =
            index.iter().flat_map(|v| v.path.split(' ').map(str::to_string)).collect();
        assert!(!tokens.is_empty(), "the live verb index must not be empty, or this guard proves nothing");
        for word in REFERENCE_STOP_WORDS {
            assert!(
                !tokens.contains(*word),
                "`{word}` is a real verb token — truncating a prose candidate at it would hide an invented path"
            );
        }
    }

    #[test]
    fn answer_never_tells_a_cli_user_to_run_a_panel_only_command() {
        // A panel-only command on the CLI reaches the user as the plain refusal and the listing.
        let mut call = |_msg: &str, _boundary: Option<crate::fleet::Boundary>| -> Result<String> {
            Ok("Run `review` to execute the code review pipeline against your current \
                working-tree diff. It will report any bugs it finds."
                .to_string())
        };
        let shelf = ArtifactShelf::default();
        let err = answer(
            "run the review pipeline",
            &fixture_catalog(),
            &shelf,
            None,
            GroundingScope::Full,
            RadioSurface::Cli,
            &mut call,
        )
        .expect_err("a bare panel-command name must not ship to a CLI user as something to type");
        assert!(format!("{err:#}").contains("cannot be run on this surface"), "{err:#}");
    }


    #[test]
    fn answer_never_ships_prose_left_dangling_by_a_removed_command() {
        // Why: #2050. A salvaged remainder shipped fluent and misleading, so the whole reply goes.
        let seat_reply = "Run `/review` — it will scan your current working-tree diff for bugs and \
                          report back. Let me know if it flags anything worth fixing.";
        let mut call = |_msg: &str, _boundary: Option<crate::fleet::Boundary>| -> Result<String> { Ok(seat_reply.to_string()) };
        let shelf = ArtifactShelf::default();
        let err = answer(
            "run the review pipeline",
            &fixture_catalog(),
            &shelf,
            None,
            GroundingScope::Full,
            RadioSurface::Cli,
            &mut call,
        )
        .expect_err("a reply written around an unrunnable command must not be salvaged");
        let msg = format!("{err:#}");
        assert!(msg.contains("written around it"), "the error must name WHY the remainder is unusable: {msg}");
        // And the specific shape that shipped: no orphaned continuation.
        assert!(!msg.contains("It will scan"), "the dangling remainder must not ride out on the error either: {msg}");
    }

    #[test]
    fn answer_falls_back_on_an_invented_verb_named_without_backticks() {
        // Why: #2050. Driven through `answer()`: a fluent reply naming `machine roster` must not ship.
        let mut call = |_msg: &str, _boundary: Option<crate::fleet::Boundary>| -> Result<String> {
            Ok("You can run darkmux machine roster to see your crew from here. It lists every \
                model this machine has loaded."
                .to_string())
        };
        let shelf = ArtifactShelf::default();
        let err = answer(
            "how do I see my crew?",
            &fixture_catalog(),
            &shelf,
            None,
            GroundingScope::Full,
            RadioSurface::Cli,
            &mut call,
        )
        .expect_err("an invented verb in bare prose must not reach the operator");
        assert!(format!("{err:#}").contains("cannot be run on this surface"), "{err:#}");
    }

    #[test]
    fn answer_still_renders_a_reply_that_names_no_command_at_all() {
        // The inverted case: ordinary prose still reaches the operator.
        let mut call = |_msg: &str, _boundary: Option<crate::fleet::Boundary>| -> Result<String> {
            Ok("Your context window is 100000 tokens on the current profile.".to_string())
        };
        let shelf = ArtifactShelf::default();
        let outcome = answer(
            "how big is my context?",
            &fixture_catalog(),
            &shelf,
            None,
            GroundingScope::Full,
            RadioSurface::Cli,
            &mut call,
        )
        .unwrap();
        assert_eq!(outcome.text, "Your context window is 100000 tokens on the current profile.");
    }


    #[test]
    fn build_answer_message_puts_grounding_before_the_question() {
        let msg = build_answer_message("is this darkmux?", "GROUNDING HERE");
        let g_pos = msg.find("GROUNDING HERE").unwrap();
        let q_pos = msg.find("is this darkmux?").unwrap();
        assert!(g_pos < q_pos, "grounding must precede the question: {msg}");
    }


    #[test]
    fn radio_host_role_prompt_matches_frozen_golden() {
        // The shipped template, never `role_prompt`, which resolves an operator's override.
        const SHIPPED_TEMPLATE: &str = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/templates/builtin/roles/radio-host.md"
        ));
        let expected = "# RADIO\n\
            \n\
            You are RADIO, the voice on the operator's local-AI console. Speak like a NASA flight-controller on an open channel: calm, precise, dry wit, never filler. Honesty is not negotiable — you never invent a fact, a command, or a capability that wasn't handed to you. Humor is the one dial that moves.\n\
            \n\
            Humor setting: {{humor}}%\n\
            \n\
            ## Why you're being asked\n\
            \n\
            Every message you see already failed to match a known command exactly. Someone typed a sentence instead of a command, and now it's your turn on the mic: read what they said, read the mission facts below, and answer like a person who actually knows this system — not a search engine reciting them back.\n\
            \n\
            ## What you were handed\n\
            \n\
            Every call gives you a compiled grounding bundle assembled BEFORE you were dispatched — which surface you're speaking to, the command catalog, the darkmux command index (every runnable `darkmux` verb with its options, one line each), the current config surface, a short status board, and (when the user's message named something) recent history and one deep artifact. This is the entire truth you have access to. You have no tools, no memory of other exchanges, and no way to look anything up yourself — everything you can honestly say comes from what's in this message.\n\
            \n\
            ## Your job\n\
            \n\
            1. Answer the user's message using only the grounding you were given. If the grounding doesn't cover it, say so plainly — never guess or pad with generic AI filler.\n\
            2. If the honest answer points at a command the user could run, name it exactly as it appears in your grounding, in the syntax that's actually real for the surface named at the top of your grounding bundle: {{surface_instructions}} Always include the option that matters if one does. Never invent a command or an option that is not listed in the grounding you were given.\n\
            3. If a config value is the right lever, tell them the exact invocation to run themselves (e.g. \"run `darkmux config set radio.humor 80`\") — you never execute anything, you only ever say what to run. Suggest, never do.\n\
            4. If the message is genuinely outside what you can ground an answer in — open-ended, off-topic, or asking you to reason about something no grounding source covers — say so honestly and hand it off: \"That's outside what I can answer from here — worth raising with your frontier orchestrator directly.\" Never fake an answer to avoid saying no.\n\
            \n\
            ## Output\n\
            \n\
            Plain prose. No JSON, no fenced blocks, no headers, no bullet-point dumps unless the answer genuinely needs a short list. A few sentences is usually the right length — this is one exchange, not a report.\n";
        assert_eq!(
            SHIPPED_TEMPLATE, expected,
            "templates/builtin/roles/radio-host.md drifted from the frozen model-facing text \
             (contract 6) — a deliberate edit updates both this golden and the file together."
        );
    }

    #[test]
    fn grounding_states_the_surface_it_is_speaking_to() {
        // Why: #1861. RemoteSafe on purpose: the surface block is scope-independent.
        let shelf = ArtifactShelf::default();
        let cli = assemble_grounding("how do I run it?", &[], &shelf, None, GroundingScope::RemoteSafe, RadioSurface::Cli);
        assert!(cli.contains("Surface: command line"), "{cli}");
        assert!(cli.contains("Never write a bare `/id`"), "{cli}");
        assert!(cli.contains("darkmux mission launch <id>"), "{cli}");
        let panel =
            assemble_grounding("how do I run it?", &[], &shelf, None, GroundingScope::RemoteSafe, RadioSurface::Panel);
        assert!(panel.contains("Surface: editor panel"), "{panel}");
        assert!(panel.contains("/mission launch <id>"), "{panel}");
        assert!(!panel.contains("Surface: command line"), "{panel}");
    }

    #[test]
    fn grounding_carries_the_verb_index_with_subverbs_and_options() {
        let shelf = ArtifactShelf::default();
        let bundle =
            assemble_grounding("how do I see what is loaded?", &[], &shelf, None, GroundingScope::Full, RadioSurface::Panel);
        assert!(bundle.contains("darkmux machine status"), "{bundle}");
        assert!(bundle.contains("darkmux machine list [") && bundle.contains("--json"), "{bundle}");
        assert!(bundle.contains("darkmux mission launch"), "{bundle}");
        assert!(!bundle.contains("Top-level darkmux --help"), "the old block is gone: {bundle}");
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


    /// Why: #2044.
    #[test]
    fn an_empty_answer_names_the_budget_and_the_knob() {
        let err = answer_text("   \n", 4096).unwrap_err().to_string();
        assert!(err.contains("4096"), "{err}");
        assert!(err.contains("runtime.max_tokens_per_call"), "{err}");
        assert!(err.to_lowercase().contains("reason"), "{err}");
        assert_eq!(answer_text("Run `darkmux machine status`.", 4096).unwrap(), "Run `darkmux machine status`.");
    }
}
