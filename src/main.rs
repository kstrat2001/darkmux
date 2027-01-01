//! darkmux: a lab and multiplexer for local LLM configurations.

use anyhow::{Context, Result};
use darkmux_profiles::engine;
use clap::Parser;

// Glob-imported so handlers keep naming each `FooCmd` by its bare name.
mod cli;
mod cli_json;
use cli::*;

mod acp;
mod acp_panel;

pub use darkmux_crew as crew;
pub use darkmux_doctor as doctor;
pub use darkmux_eureka as eureka;
pub use darkmux_fleet as fleet;
mod finding_cli;
// A mod is a kit: instructions plus data, opaque to darkmux. Why: #2265.
mod mod_cli;
mod fleet_cli;
mod machine_list;
mod profile_remote;
mod fleet_defaults;
pub use darkmux_flow as flow;
mod flow_cli;
pub use darkmux_hardware as hardware;
pub use darkmux_heuristics as heuristics;
mod init;
mod init_engine;
mod init_registry_text;
mod init_detect;
pub use darkmux_lab::lab;
mod lab_cli;
mod config_cmd;
mod conventions;
mod mission_show;
mod mission_status;
mod run_list;
mod run_records;
mod mission_config_cli;
mod coder_phase;
mod phase_teardown;
mod preflight;
mod mission_launch;
mod launch_guard;
pub use darkmux_lab::providers;
mod radio;
mod radio_cli;
mod radio_answer;
mod radio_busy;
mod radio_index;
mod card_status;
mod machine_servers;
mod role_cli;
mod client_cli;
pub use darkmux_serve as serve;
mod skills;
mod phase_review;
// Hidden helper subcommands, routed first. Why: #3112.
mod multicall;
pub use darkmux_profiles::profiles;
pub use darkmux_profiles::ownership;
pub use darkmux_types as types;
pub use darkmux_types::workdir;
pub use darkmux_lab::workloads;

/// A test's session: an ad-hoc `coder` dispatch `nonce` in mission `m-test`.
#[cfg(test)]
pub(crate) fn test_session(nonce: &str) -> darkmux_types::session_id::SessionId {
    darkmux_types::session_id::SessionId::adhoc(test_run(), "coder", nonce)
}

#[cfg(test)]
pub(crate) fn test_run() -> darkmux_types::session_id::RunId {
    darkmux_types::session_id::RunId::mission("m-test").expect("a literal run id is never empty")
}

fn main() -> multicall::Exit {
    // Handed over before anything else runs. Why: #3112.
    match multicall::hand_over() {
        Some(code) => multicall::Exit::Helper(code),
        None => {
            // Before anything can replace it: a Seatbelt dispatch runs only that file. Why: #3112.
            darkmux_crew::dispatch_internal::note_executable_at_start();
            multicall::Exit::Darkmux(darkmux_main())
        }
    }
}

fn darkmux_main() -> Result<()> {
    providers::register_builtins()?;
    let argv: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let cli = Cli::parse_from(argv);
    darkmux_types::diagnostics::set_verbose_flag(cli.verbose);
    refuse_retired_env(&cli.command)?;
    let code = run(cli.command)?;
    std::process::exit(code);
}

/// The one check of a retired setting's env var; `doctor` reports it and `config` fixes it, so both start.
fn refuse_retired_env(cmd: &Cmd) -> Result<()> {
    // A relative `DARKMUX_HOME` puts every read and write under the working directory. Why: #2664.
    if !matches!(cmd, Cmd::Doctor { .. }) {
        if let Some(problem) = darkmux_types::paths::relative_home_problem() {
            anyhow::bail!(problem);
        }
    }
    if matches!(cmd, Cmd::Doctor { .. } | Cmd::Config { .. }) {
        return Ok(());
    }
    for leftover in darkmux_types::config_access::check_retired_env()? {
        eprintln!("warning: {}", leftover.line);
    }
    // A command with no preflight is never refused over the file, so it warns instead. Why: #3057.
    for leftover in darkmux_types::user_files::config_json_warnings() {
        eprintln!("warning: {leftover}");
    }
    if let Some(notice) = darkmux_types::user_files::config_json_notice() {
        eprintln!("warning: {notice}");
    }
    // A numeric env var that does not read, the same way.
    for notice in darkmux_types::numeric_env::notices() {
        eprintln!("warning: {notice}");
    }
    Ok(())
}

fn run(cmd: Cmd) -> Result<i32> {
    match cmd {
        Cmd::Lab { sub } => lab_cli::cmd_lab(sub),
        Cmd::Dispatch {
            role,
            message,
            message_from_file,
            finding,
            mod_key,
            profile,
            name,
            timeout,
            workdir,
            workspace_read_only,
            workdir_git_writable,
            project_role,
            skip_preflight,
            json,
            no_wait,
            image,
            max_completion_tokens,
            resume_from,
        } => cmd_dispatch(DispatchInvocation {
            project_role,
            role,
            message,
            message_from_file,
            finding,
            mod_key,
            profile,
            name,
            timeout,
            workdir,
            workspace_read_only,
            workdir_git_writable,
            skip_preflight,
            json,
            no_wait,
            image,
            max_completion_tokens,
            resume_from,
        }),
        Cmd::Doctor { probe } => cmd_doctor(darkmux_types::diagnostics::verbose_flag(), probe),
        Cmd::Profile { sub } => cmd_profile(sub),
        Cmd::Machine { sub } => cmd_machine(sub),
        Cmd::Memory { sub } => match sub {
            cli::MemoryCmd::Lesson { sub } => cmd_lessons(sub),
            cli::MemoryCmd::Correction { sub } => cmd_correction(sub),
        },
        Cmd::Role { sub } => cmd_role(sub),
        Cmd::Finding { sub } => cmd_finding(sub),
        Cmd::Mod { sub } => cmd_mod(sub),
        Cmd::Mission { sub } => cmd_mission(sub),
        Cmd::Run { sub } => run_records::cmd_run(sub),
        Cmd::Flow { sub } => {
            flow_cli::run(sub)?;
            Ok(0)
        }
        Cmd::Config { sub } => config_cmd::run(sub),
        Cmd::Init {
            with_hook,
            with_claude_md,
            with_agents_md,
            force,
            dry_run,
            engine_url,
            add_engine,
            engine_model,
            n_ctx,
        } => cmd_init(init::InitOptions {
            with_hook,
            with_claude_md,
            with_agents_md,
            force,
            dry_run,
            engine_url,
            add_engine,
            engine_model,
            n_ctx,
        }),
        Cmd::Serve {
            port,
            bind,
            flows_dir,
            lab_dir,
        } => cmd_serve(port, bind, flows_dir, lab_dir),
        Cmd::Acp => acp::run(),
        Cmd::Radio { text, dry_run } => radio_cli::run(&text, dry_run),
        Cmd::Client { sub } => client_cli::run(sub),
    }
}

fn cmd_serve(
    port: Option<u16>,
    bind: Option<String>,
    flows_dir: Option<std::path::PathBuf>,
    lab_dir: Option<std::path::PathBuf>,
) -> Result<i32> {
    // The same resolution every client-side daemon probe reads, so the two halves agree. Why: #2765.
    let (port, bind) = serve::resolve_listen_addr(port, bind);
    let flows_dir = flows_dir.unwrap_or_else(crate::flow::flows_dir);
    // Unset would silently drop a source of the primary run view, so lab always has a dir.
    // Why: #1585, #1508.
    let lab_dir = Some(lab_dir.unwrap_or_else(darkmux_types::config_access::lab_dir));
    serve::run(port, bind, flows_dir, lab_dir)?;
    Ok(0)
}

fn cmd_lessons(sub: LessonCmd) -> Result<i32> {
    match sub {
        LessonCmd::Add { title, body, file, global } => lessons_add(&title, &body, file.as_deref(), global),
        LessonCmd::List { json: cli::JsonFlagPlain { json } } => lessons_list(json),
        LessonCmd::Edit { id, title, body, file, clear_file, global } => {
            lessons_edit(id, title.as_deref(), body.as_deref(), file.as_deref(), clear_file, global)
        }
        LessonCmd::Remove { id, global } => lessons_remove(id, global),
        LessonCmd::Export { global } => lessons_export(global),
        LessonCmd::Import { file, as_new, global } => lessons_import(file, as_new, global),
        LessonCmd::Recall { term, file, json: cli::JsonFlagPlain { json } } => {
            lessons_recall(term.as_deref(), file.as_deref(), json)
        }
    }
}

fn lessons_add(title: &str, body: &str, file: Option<&str>, global: bool) -> Result<i32> {
    use darkmux_crew::lessons;
        let (path, tier) = lessons_tier_to_add_to(global)?;
        let conn = lessons::open_at(&path)?;
        lessons::add(&conn, title, body, file, None)?;
        println!(
            "{}",
            darkmux_types::style::success(&format!("recorded lesson ({tier}): {title}"))
        );
        println!("{}", darkmux_types::style::dim(&format!("  {}", path.display())));
        Ok(0)
}

fn lessons_list(json: bool) -> Result<i32> {
    use darkmux_crew::lessons;
        // Strict: a store this build cannot read (one a newer darkmux wrote)
        // is an error here, never "no lessons recorded yet".
        let (repo, global) = lessons_by_tier(lessons::load_entries)?;
        warn_stranded_lessons()?;

        if json {
            cli_json::emit(&cli_json::LessonTiers { repo, global })?;
            return Ok(0);
        }
        if repo.is_empty() && global.is_empty() {
            println!(
                "{}",
                darkmux_types::style::dim(
                    "no lessons recorded yet: darkmux memory lesson add --title <t> --body <b>"
                )
            );
            return Ok(0);
        }
        print_lessons_tier("repo (this engagement)", &repo);
        print_lessons_tier("global (all engagements)", &global);
        Ok(0)
}

/// The repo's lessons, then the global ones; at `$HOME` only those. When `$DARKMUX_HOME` collapses both tiers to one root the paths are
/// identical: read once, don't double-display the same entries.
fn lessons_by_tier(
    read: impl Fn(&std::path::Path) -> Result<Vec<darkmux_crew::lessons::Lesson>>,
) -> Result<(Vec<darkmux_crew::lessons::Lesson>, Vec<darkmux_crew::lessons::Lesson>)> {
    let (repo, global) = (darkmux_crew::lessons::RepoStore::here()?, darkmux_crew::lessons::global_db_path());
    Ok((
        if repo.is_global() { Vec::new() } else { read(&repo.path)? },
        if global == repo.path && !repo.is_global() { Vec::new() } else { read(&global)? },
    ))
}

/// On stderr, so `--json` stays JSON. Why: #3800.
fn warn_stranded_lessons() -> Result<()> {
    for store in darkmux_crew::lessons_stranded::stranded_stores()? {
        eprintln!("{}", darkmux_types::style::warn(&store.describe()));
        if let Some(caution) = store.caution() {
            eprintln!("  {caution}");
        }
        if let Some((purpose, copy)) = store.copy_purpose().zip(store.copy_command()) {
            eprintln!("  {purpose}: {copy}");
        }
        eprintln!("  {}", store.otherwise());
    }
    Ok(())
}

fn lessons_edit(
    id: i64,
    title: Option<&str>,
    body: Option<&str>,
    file: Option<&str>,
    clear_file: bool,
    global: bool,
) -> Result<i32> {
    use darkmux_crew::lessons;
        let (path, tier) = lessons_tier(global)?;
        let file_update = lesson_file_update(file, clear_file);
        if title.is_none() && body.is_none() && file_update.is_none() {
            eprintln!(
                "{}",
                darkmux_types::style::error(
                    "nothing to edit: pass at least one of --title / --body / --file / --clear-file"
                )
            );
            return Ok(2);
        }
        let conn = lessons::open_at(&path)?;
        let changed = lessons::edit(
            &conn,
            id,
            title,
            body,
            file_update,
            None,
        )?;
        Ok(report_lesson_change(changed, "edited", id, tier))
}

/// Tri-state: `Some(None)` clears it, `--clear-file` winning over `--file`; `None` leaves it unchanged.
fn lesson_file_update(file: Option<&str>, clear_file: bool) -> Option<Option<&str>> {
    if clear_file { Some(None) } else { file.map(Some) }
}

/// The exit code: 1 when the store has no such lesson.
fn report_lesson_change(found: bool, done: &str, id: i64, tier: &str) -> i32 {
    use darkmux_types::style::{error, success};
    if found {
        println!("{}", success(&format!("{done} lesson #{id} ({tier})")));
        return 0;
    }
    eprintln!("{}", error(&format!("no lesson #{id} in the {tier} store (ids are per-tier: try --global?)")));
    1
}

fn lessons_remove(id: i64, global: bool) -> Result<i32> {
    use darkmux_crew::lessons;
        let (path, tier) = lessons_tier(global)?;
        let conn = lessons::open_at(&path)?;
        Ok(report_lesson_change(lessons::remove(&conn, id)?, "removed", id, tier))
}

fn lessons_export(global: bool) -> Result<i32> {
    use darkmux_crew::lessons;
        let (path, _) = lessons_tier(global)?;
        // A read must not create the db; built through `LessonsExport` so the shape matches `import_json`.
        let env = lessons::LessonsExport {
            schema_version: lessons::LESSONS_SCHEMA_VERSION,
            lessons: lessons::load_entries(&path)?,
        };
        cli_json::emit(&env)?;
        Ok(0)
}

fn lessons_import(file: Option<std::path::PathBuf>, as_new: bool, global: bool) -> Result<i32> {
    use darkmux_crew::lessons;
        let (path, tier) = lessons_tier_to_add_to(global)?;
        let data = match file {
            Some(p) => std::fs::read_to_string(&p)
                .with_context(|| format!("reading {}", p.display()))?,
            None => {
                use std::io::Read;
                let mut buf = String::new();
                std::io::stdin()
                    .read_to_string(&mut buf)
                    .context("reading lessons import from stdin")?;
                buf
            }
        };
        let mut conn = lessons::open_at(&path)?;
        let done = if as_new {
            added_as_new(&lessons::import_as_new(&mut conn, &data)?)
        } else {
            let stats = lessons::import_json(&mut conn, &data)?;
            format!("{} inserted, {} updated", stats.inserted, stats.updated)
        };
        println!("{}", darkmux_types::style::success(&format!("imported into {tier}: {done}")));
        Ok(0)
}

fn added_as_new(added: &darkmux_crew::lessons::AddedAsNew) -> String {
    let mut said = format!(
        "{} inserted, {} already there, {} left out because they were edited or removed here",
        added.inserted, added.already_here, added.settled_here
    );
    if !added.differs.is_empty() {
        let verb = if added.differs.len() == 1 { "differs" } else { "differ" };
        let titles = darkmux_crew::lessons_stranded::quoted_titles(&added.differs);
        said.push_str(&format!(", {} left out that {verb} from yours: {titles}", added.differs.len()));
    }
    said
}

fn lessons_recall(term: Option<&str>, file: Option<&str>, json: bool) -> Result<i32> {
    use darkmux_crew::lessons;
        let (repo, global) = lessons_by_tier(|path| lessons::read_store(path, |conn| lessons::recall(conn, term, file)))?;
        if json {
            cli_json::emit(&cli_json::LessonTiers { repo, global })?;
            return Ok(0);
        }
        if repo.is_empty() && global.is_empty() {
            println!("{}", darkmux_types::style::dim("no lessons match"));
            return Ok(0);
        }
        print_lessons_tier("repo (this engagement)", &repo);
        print_lessons_tier("global (all engagements)", &global);
        Ok(0)
}

fn lessons_tier(global: bool) -> Result<(std::path::PathBuf, &'static str)> {
    if global {
        return Ok((darkmux_crew::lessons::global_db_path(), "global"));
    }
    Ok(tier_of(darkmux_crew::lessons::RepoStore::here()?))
}

fn tier_of(store: darkmux_crew::lessons::RepoStore) -> (std::path::PathBuf, &'static str) {
    let tier = if store.is_global() { "global" } else { "repo" };
    (store.path, tier)
}

fn lessons_tier_to_add_to(global: bool) -> Result<(std::path::PathBuf, &'static str)> {
    if global {
        return lessons_tier(global);
    }
    let store = darkmux_crew::lessons::RepoStore::here()?;
    store.refuse_if_shared()?;
    Ok(tier_of(store))
}

fn correction_phase_sessions(mid: &str) -> Result<crew::corrections::PhaseSessions> {
    fleet::validate_identifier("mission", mid)?;
    let missions = crew::loader::load_missions()?;
    let m = missions
        .iter()
        .find(|m| m.id == mid)
        .ok_or_else(|| anyhow::anyhow!("mission `{mid}` not found (check `darkmux mission status`)"))?;
    Ok(crew::corrections::PhaseSessions::new(mid, m.phase_ids.iter().cloned()))
}

/// Reads through `crew::corrections::scan`, the same definition the coder brief reads. Why: #1426.
fn cmd_correction(sub: CorrectionCmd) -> Result<i32> {
    match sub {
        CorrectionCmd::List {
            mission,
            execution,
            days,
            json: cli::JsonFlagPlain { json },
        } => {
            // An exact phase match, never a prefix, which would bleed a hyphen-extended sibling mission. Why: #849.
            let phases = mission.as_deref().map(correction_phase_sessions).transpose()?;
            let scope = match (&phases, &execution) {
                (Some(p), _) => crew::corrections::Scope::Phases(p),
                (None, Some(id)) => crew::corrections::Scope::Execution(id),
                (None, None) => crew::corrections::Scope::All,
            };

            let found = crew::corrections::scan(days, scope);

            if json {
                cli_json::emit(&cli_json::CorrectionList { corrections: found })?;
                return Ok(0);
            }
            if found.is_empty() {
                let scoped = match (&mission, &execution) {
                    (Some(m), _) => format!(" for mission `{m}`"),
                    (None, Some(s)) => format!(" for role execution `{s}`"),
                    (None, None) => String::new(),
                };
                println!(
                    "{}",
                    darkmux_types::style::dim(&format!(
                        "no adjudication corrections recorded{scoped} in the last {days} day(s) \
                        : your reviewer records them with darkmux flow note --execution <id> \
                         --text \"<verdict · what you overrode · why>\" --source adjudication"
                    ))
                );
                return Ok(0);
            }
            println!(
                "{}",
                darkmux_types::style::header(&format!(
                    "adjudication corrections (last {days} day(s))"
                ))
            );
            for c in &found {
                println!(
                    "  {} {}",
                    darkmux_types::style::accent(&c.ts),
                    darkmux_types::style::dim(&format!("[{}]", correction_origin(c)))
                );
                println!("    {}", c.text);
            }
            Ok(0)
        }
    }
}

/// What `memory correction list` names a correction as being about: its role
/// execution, or, for an old record that names none, that plainly.
fn correction_origin(correction: &crew::corrections::Correction) -> String {
    correction
        .execution_id
        .as_ref()
        .map_or_else(|| "no execution recorded".to_string(), |id| id.to_string())
}

fn print_lessons_tier(label: &str, entries: &[darkmux_crew::lessons::Lesson]) {
    if entries.is_empty() {
        return;
    }
    println!("{}", darkmux_types::style::header(label));
    for e in entries {
        let scope = e
            .file
            .as_deref()
            .map(|f| format!(" [{f}]"))
            .unwrap_or_default();
        println!(
            "  {}{}",
            darkmux_types::style::accent(&e.title),
            darkmux_types::style::dim(&scope)
        );
        println!("    {}", e.body);
    }
}

fn cmd_doctor(verbose: bool, probe: bool) -> Result<i32> {
    let mut report = doctor::run();

    // The doctor crate cannot depend on this binary's `include_str!` skill embed, so it is supplied here.
    // Why: #1426.
    let embedded_skills: Vec<doctor::EmbeddedSkill> = skills::embedded_skills()
        .iter()
        .map(|(name, content)| doctor::EmbeddedSkill {
            name: (*name).to_string(),
            content: (*content).to_string(),
        })
        .collect();
    let skill_targets = skills::install_target_dirs().unwrap_or_default();
    report.checks.push(doctor::check_installed_skills_freshness(&skill_targets, &embedded_skills));

    // Only the root crate can assemble the kinds' declared ports. Why: #2312, #2430.
    match mission_launch::kind_catalog() {
        Ok(catalog) => report.checks.push(doctor::check_mission_config_registry(&catalog)),
        Err(e) => report.checks.push(doctor::Check {
            name: "mission config registry".into(),
            status: doctor::Status::Fail,
            message: format!("could not build the step-kind registry: {e:#}"),
            hint: None,
        }),
    }

    // Gathered here: the doctor crate does not depend on darkmux-fleet. Why: #2924.
    report.checks.extend(fleet_cli::roster_doctor_checks());
    report.checks.extend(fleet_cli::fleet_submission_doctor_checks());
    report.checks.extend(fleet_defaults::doctor_checks());
    report.checks.extend(client_cli::doctor_checks());

    // Same verdict and exit-code path as every check. Why: #1177.
    let probe_checks = if probe {
        doctor::probe_unmanaged_endpoints()
    } else {
        Vec::new()
    };
    report.checks.extend(probe_checks);
    // Only what is printed is shaped for a remote viewer; the exit code reads the full report.
    let mut shown = report.clone();
    if darkmux_types::panel_audience::remote() {
        doctor::shape_for_remote(&mut shown, &darkmux_serve::panel_withheld());
    }
    escape_doctor_text(&mut shown);
    doctor::print_report(&shown, verbose)?;

    Ok(match report.worst_status() {
        doctor::Status::Fail => 1,
        _ => 0,
    })
}

/// A row can quote what another system said, so an escape sequence is shown as text, never acted on.
fn escape_doctor_text(report: &mut doctor::DoctorReport) {
    use darkmux_types::user_files::{escape_text, escape_text_keeping_lines};
    for c in &mut report.checks {
        c.name = escape_text(&c.name);
        c.message = escape_text_keeping_lines(&c.message);
        c.hint = c.hint.as_deref().map(escape_text_keeping_lines);
    }
}

fn cmd_scan(config: Option<&str>) -> Result<i32> {
    // No registry is a silent fresh start; a broken one warns, or every model would read as uncovered.
    let registry_loaded = match profiles::load_registry(config) {
        Ok(r) => Some(r),
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("no profile registry") {
                None
            } else {
                eprintln!("warning: profile registry could not be loaded — {msg}");
                eprintln!("         continuing as if no profiles are defined.");
                None
            }
        }
    };
    let covered: std::collections::HashSet<String> = match registry_loaded.as_ref() {
        Some(r) => r
            .registry
            .profiles
            .values()
            .flat_map(|p| p.models.iter().map(|m| m.id.clone()))
            .collect(),
        None => std::collections::HashSet::new(),
    };

    let available = engine::local().catalog()?;
    let llms: Vec<&engine::ModelMeta> = available.iter().filter(|m| m.model_type == "llm").collect();

    let uncovered: Vec<&engine::ModelMeta> = llms
        .iter()
        .filter(|m| !covered.contains(&m.model_key))
        .copied()
        .collect();

    println!(
        "{}",
        darkmux_types::style::header(&format!(
            "darkmux profile scan — {} model(s) in LMStudio, {} not yet in any profile",
            llms.len(),
            uncovered.len()
        ))
    );
    if uncovered.is_empty() {
        if !llms.is_empty() {
            println!();
            println!("All loaded LLMs are already covered. Nothing to suggest.");
        }
        return Ok(0);
    }

    // Two publishers' same base name would draft one profile name and clobber each other.
    let mut name_collisions: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for m in &uncovered {
        let bucket = heuristics::classify_size_from_meta(m);
        let suggested_class = match bucket {
            heuristics::SizeBucket::Unknown | heuristics::SizeBucket::Tiny => heuristics::TaskClass::Fast,
            heuristics::SizeBucket::Small => heuristics::TaskClass::Mid,
            heuristics::SizeBucket::Medium => heuristics::TaskClass::Long,
            heuristics::SizeBucket::Large => heuristics::TaskClass::Mid,
            heuristics::SizeBucket::Xl => heuristics::TaskClass::Fast,
        };
        let name = derive_profile_name(&m.model_key, suggested_class);
        *name_collisions.entry(name).or_insert(0) += 1;
    }

    println!();
    for m in &uncovered {
        let bucket = heuristics::classify_size_from_meta(m);
        let arch = heuristics::classify_architecture(m);
        let suggested_class = match bucket {
            heuristics::SizeBucket::Unknown | heuristics::SizeBucket::Tiny => heuristics::TaskClass::Fast,
            heuristics::SizeBucket::Small => heuristics::TaskClass::Mid,
            heuristics::SizeBucket::Medium => heuristics::TaskClass::Long,
            heuristics::SizeBucket::Large => heuristics::TaskClass::Mid,
            heuristics::SizeBucket::Xl => heuristics::TaskClass::Fast,
        };
        let suggestion = heuristics::suggest_profile(m, suggested_class);
        let size_gb = (m.size_bytes as f64) / (1024.0 * 1024.0 * 1024.0);
        let display = if m.display_name.is_empty() {
            m.model_key.clone()
        } else {
            m.display_name.clone()
        };

        let icon = if m.trained_for_tool_use {
            darkmux_types::style::success("✓")
        } else {
            darkmux_types::style::warn("⚠")
        };
        println!("{} {}", icon, darkmux_types::style::accent(&display));
        println!("    {}",
            darkmux_types::style::dim(&format!(
                "id={}  params={}  arch={:?}  size={:.1}GB  maxCtx={}",
                m.model_key,
                m.params_string.as_deref().unwrap_or("?"),
                arch,
                size_gb,
                m.max_context_length.unwrap_or(0)
            ))
        );
        println!(
            "    suggested task class: `{}` (n_ctx={}, compactor={})",
            darkmux_types::style::accent(suggested_class.as_str()),
            suggestion.primary_n_ctx,
            suggestion
                .compactor
                .as_ref()
                .map(|c| format!("{} @ {}", c.model_id, c.n_ctx))
                .unwrap_or_else(|| "none".into())
        );
        if !m.trained_for_tool_use {
            println!("    {}", darkmux_types::style::warn(
                "⚠ NOT marked trainedForToolUse — agentic dispatch may be unreliable"
            ));
        }
        let safe_name = derive_profile_name(&m.model_key, suggested_class);
        if name_collisions.get(&safe_name).copied().unwrap_or(0) > 1 {
            println!(
                "    {}",
                darkmux_types::style::warn(&format!(
                    "⚠ derived name `{safe_name}` collides with another uncovered model — \
                     customize the name when drafting (publisher prefix gets stripped)"
                ))
            );
        }
        println!(
            "    draft: `darkmux profile draft {safe_name} --model {} --task-class {}`",
            m.model_key,
            suggested_class.as_str()
        );
        println!();
    }
    Ok(0)
}

fn derive_profile_name(model_id: &str, task: heuristics::TaskClass) -> String {
    let last_segment = model_id.rsplit('/').next().unwrap_or(model_id);
    let cleaned: String = last_segment
        .chars()
        .map(|c| {
            if c == '_' || c == ' ' {
                '-'
            } else {
                c.to_ascii_lowercase()
            }
        })
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '.')
        .collect();
    let trimmed = cleaned.trim_matches('-').to_string();
    let safe_base = if trimmed.is_empty()
        || !trimmed
            .chars()
            .next()
            .map(|c| c.is_ascii_alphanumeric())
            .unwrap_or(false)
    {
        format!("model-{}", trimmed.trim_start_matches('-'))
    } else {
        trimmed
    };
    format!("{}-{}", safe_base, task.as_str())
}

fn cmd_role(sub: RoleCmd) -> Result<i32> {
    match sub {
        RoleCmd::List {
            json: cli::JsonFlag { json },
        } => role_cli::role_list(json),
        RoleCmd::Show {
            id,
            json: cli::JsonFlag { json },
        } => role_cli::role_show(&id, json),
    }
}

/// The kit is stored and printed verbatim; darkmux never opens one. Why: #2265.
fn cmd_mod(sub: cli::ModCmd) -> Result<i32> {
    match sub {
        cli::ModCmd::Create {
            by,
            r#for,
            kit,
            kit_kind,
            attach,
            allow_missing_finding,
            json: cli::JsonFlag { json },
        } => mod_cli::create(
            &by,
            &r#for,
            kit.as_deref(),
            &attach,
            kit_kind.as_deref(),
            allow_missing_finding,
            json,
        ),
        cli::ModCmd::List { r#for, mission, json: cli::JsonFlag { json } } => {
            mod_cli::list(r#for.as_deref(), mission.as_deref(), json)
        }
        cli::ModCmd::Show { key, json: cli::JsonFlag { json } } => mod_cli::show(&key, json),
    }
}

/// `sync` writes only missing records and never overwrites one. Why: #2265.
fn cmd_finding(sub: cli::FindingCmd) -> Result<i32> {
    match sub {
        cli::FindingCmd::List { mission, execution, rule, json: cli::JsonFlag { json } } => {
            finding_cli::list(mission.as_deref(), execution.as_ref(), rule.as_deref(), json)
        }
        cli::FindingCmd::Show { key, json: cli::JsonFlag { json } } => {
            finding_cli::show(&key, json)
        }
        cli::FindingCmd::Sync { since, json: cli::JsonFlag { json } } => {
            finding_cli::sync(since.as_deref(), json)
        }
    }
}

fn cmd_mission(sub: MissionCmd) -> Result<i32> {
    match sub {
        MissionCmd::Status { json, limit, all, named } => mission_status::run(json, limit, all, named),
        MissionCmd::Show { id, json } => mission_show::run(&id, json),
        MissionCmd::Debrief { id, json } => coder_phase::debrief(&id, json),
        MissionCmd::Finalize { id, reasoning } => {
            coder_phase::finalize(&id, reasoning.as_deref())
        }
        MissionCmd::Launch { config_id, input, params, timeout, dry_run, force } => {
            // `--dry-run` and `--force` reach every launch path as a synthetic `--param`. Why: #1959, #2112.
            let mut params = params;
            if dry_run {
                params.push("dry_run=true".to_string());
            }
            if force {
                params.push("force=true".to_string());
            }
            mission_launch::launch(&config_id, input.as_deref(), &params, timeout)
        }
        MissionCmd::Abort {
            mission_id,
            phase,
        } => coder_phase::abort(&mission_id, phase.as_deref()),
        MissionCmd::Config { sub } => mission_config_cli::run(sub),
    }
}

/// One argument for the handler (clippy `too_many_arguments`).
struct DispatchInvocation {
    role: String,
    message: Option<String>,
    message_from_file: Option<std::path::PathBuf>,
    finding: Vec<String>,
    mod_key: Vec<String>,
    profile: Option<String>,
    name: Option<String>,
    timeout: Option<u32>,
    workdir: Option<std::path::PathBuf>,
    workspace_read_only: bool,
    workdir_git_writable: bool,
    project_role: Option<String>,
    skip_preflight: bool,
    json: bool,
    no_wait: bool,
    image: Option<String>,
    max_completion_tokens: Option<u32>,
    resume_from: Option<std::path::PathBuf>,
}

/// The runtime replaces `messages` with the checkpoint history, so this only fills the prompt file and
/// keeps the dispatch from reading stdin. Why: #3923.
const RESUME_DEFAULT_MESSAGE: &str = "Continue the interrupted dispatch from its checkpoint.";

fn resume_message_note(resuming: bool, message_given: bool) -> Option<&'static str> {
    (resuming && message_given).then_some(
        "darkmux dispatch: the message is ignored on --resume-from; the dispatch continues from the checkpoint.",
    )
}

/// clap makes `message` and `message_from_file` mutually exclusive; `role` is only for usage guidance.
fn resolve_dispatch_message(
    role: &str,
    message: Option<String>,
    message_from_file: Option<std::path::PathBuf>,
    resuming: bool,
) -> Result<String> {
    // stdin is read byte-faithfully for pipes; a terminal stdin is refused rather than hung on, and a blank
    // source refused rather than dispatched. Why: #1426.
    Ok(match (message, message_from_file) {
        (Some(m), _) => m,
        (None, Some(path)) => {
            let m = std::fs::read_to_string(&path)
                .with_context(|| format!("reading --message-from-file {}", path.display()))?;
            if m.trim().is_empty() {
                anyhow::bail!(
                    "--message-from-file {} is empty (or whitespace-only) — refusing to \
                     dispatch a blank brief. Write the message into the file, or pass it \
                     as the positional MESSAGE argument.",
                    path.display()
                );
            }
            m
        }
        (None, None) if resuming => RESUME_DEFAULT_MESSAGE.to_string(),
        (None, None) => {
            use std::io::{IsTerminal, Read};
            if std::io::stdin().is_terminal() {
                anyhow::bail!(
                    "no message given. Pass it as the positional MESSAGE argument \
                     (`darkmux dispatch {role} \"<message>\"`), pipe it on stdin \
                     (`git diff | darkmux dispatch {role}`), or use \
                     `--message-from-file <path>`. For a message that begins with \
                     `-`, use the `--` separator: `darkmux dispatch {role} -- <message>`."
                );
            }
            let mut buf = String::new();
            std::io::stdin()
                .read_to_string(&mut buf)
                .context("reading the dispatch message from stdin")?;
            if buf.trim().is_empty() {
                anyhow::bail!(
                    "stdin was empty — the pipe produced no message (empty git diff?). \
                     Pass a positional MESSAGE, pipe non-empty content, or use \
                     --message-from-file."
                );
            }
            buf
        }
    })
}

fn checked_brief_refs(
    finding: &[String],
    mod_key: &[String],
    machine: Option<&str>,
) -> Result<Vec<darkmux_crew::brief_refs::BriefRef>> {
    // A key naming no stored record is refused before any setup. Findings then mods: clap loses the
    // interleaving. Why: #2295.
    let brief_refs: Vec<darkmux_crew::brief_refs::BriefRef> = finding
        .iter()
        .map(darkmux_crew::brief_refs::BriefRef::finding)
        .chain(mod_key.iter().map(darkmux_crew::brief_refs::BriefRef::mod_))
        .collect();
    // Checked here, rendered once in `DispatchInternalStepKind`: a typo is refused before routing. Why: #2295.
    let brief_refs = darkmux_crew::brief_refs::check_all(
        &brief_refs,
        &darkmux_crew::brief_refs::StoreDirs::resolved(),
    )?;
    // A `WorkJob` has no field for these refs, so a cross-machine dispatch refuses them. Why: #2295.
    if !brief_refs.is_empty() {
        if let Some(target) = machine {
            let local = darkmux_flow::resolve_machine_id();
            if matches!(
                crew::dispatch::routing_decision(Some(target), local.as_deref()),
                crew::dispatch::RoutingDecision::Remote { .. }
            ) {
                anyhow::bail!(
                    "--finding / --mod cannot be routed to another machine yet: a submitted \
                     job carries no record refs, and {target}'s own finding / \
                     mod stores are its own. Run it on this machine (a profile without \
                     `@{target}`), or paste the record's content into the message."
                );
            }
        }
    }
    Ok(brief_refs)
}

/// Read once up front, so a bad project role is refused before the message is; an omitted `--profile` is its
/// base role's binding. Why: #4056.
fn project_role_profile(
    commit: Option<&str>,
    role: &str,
    workdir: Option<&std::path::Path>,
    machine: Option<&str>,
    profile: Option<String>,
) -> Result<Option<String>> {
    let (Some(commit), Some(workdir)) = (commit, workdir) else { return Ok(profile) };
    if let Some(machine) = machine.or(profile.as_deref().and_then(|p| p.split_once('@').map(|(_, m)| m))) {
        anyhow::bail!("darkmux dispatch: a project role runs on the machine that holds its project, never on {machine}");
    }
    let project = darkmux_crew::project_roles::load(workdir, commit, role)?;
    // Why: #4056. Never the binding of a machine role that shares the project role's id.
    profile.or_else(|| darkmux_types::config_access::role_profile(&project.base)).map(Some).ok_or_else(|| {
        anyhow::anyhow!("darkmux dispatch: {} has no profile bound to its base `{}`; pass --profile", project.display_name(), project.base)
    })
}

fn cmd_dispatch(inv: DispatchInvocation) -> Result<i32> {
    // Refused before anything else; `--skip-preflight` skips only the probe. Why: #2947.
    darkmux_crew::user_files::preflight(darkmux_types::config_enum::Scope::Dispatch)?;
    let DispatchInvocation {
        role,
        message,
        message_from_file,
        finding,
        mod_key,
        profile,
        name,
        timeout,
        workdir,
        workspace_read_only,
        workdir_git_writable,
        project_role,
        skip_preflight,
        json,
        no_wait,
        image,
        max_completion_tokens,
        resume_from,
    } = inv;
    // Parsed before the message is read, so a malformed address is refused first. Why: #2916.
    let machine = profile
        .as_deref()
        .map(darkmux_types::profile_address::ProfileAddress::parse)
        .transpose()
        .map_err(|e| anyhow::anyhow!("darkmux dispatch: {e}"))?
        .and_then(|a| a.machine);
    if let Some(note) = resume_message_note(resume_from.is_some(), message.is_some() || message_from_file.is_some()) {
        eprintln!("{note}");
    }
    let (profile, message) = project_role_profile(project_role.as_deref(), &role, workdir.as_deref(), machine.as_deref(), profile)
        .and_then(|p| resolve_dispatch_message(&role, message, message_from_file, resume_from.is_some()).map(|m| (p, m)))?;
    let brief_refs = checked_brief_refs(&finding, &mod_key, machine.as_deref())?;
    let opts = crew::dispatch::DispatchOpts {
        declared_runtimes: Default::default(),
        model_endpoint_only: false,
        workdir_git_writable,
        finding_sites: None,
        // Work never runs on the utility model. Why: #2914.
        allow_utility_model: false,
        remote_origin: None,
        live_channel: true,
        // Settable so a checkpoint written under a read-only mount can be resumed. Why: #2774.
        workspace_read_only,
        record_context: None,
        // Minted here so the route record, a fleet submission and the local run all carry it; `--name` names the dispatch.
        session: crew::dispatch_as_crew_of_one::dispatch_session(&role, name),
        role_id: role,
        message,
        brief_refs,
        // Bounds only the tool-less single-call paths; `timeout_override_seconds` is the agentic one. Why: #2480.
        timeout_seconds: timeout.unwrap_or(600),
        skip_preflight,
        json,
        workdir,
        // A CLI dispatch is its own crew-of-one run: it names no phase of
        // another mission.
        phase_id: None,
        // Set from the `profile@machine` address, never from a flag. Why: #2916.
        machine: None,
        wait: !no_wait,
        // Safe: the internal dispatch fills the context window from `default_profile`. Why: #632.
        compaction: crew::dispatch::CompactionDispatchArgs::default(),
        // Falls back to the registry's `default_profile` when omitted or undefined here. Why: #1054.
        profile_name: profile,
        // No --profiles-file: dispatch resolves env > default. Why: #984.
        config_path: None,
        // `force_container` stays programmatic (bench-only). Why: #1199.
        force_container: false,
        max_completion_tokens,
        // darkmux injects its runtime binary into a non-default image. Why: #703.
        image,
        sandbox: None,
        // Mock-model harness: no CLI surface yet, on purpose; `None` on every operator-facing dispatch. Why: #1337.
        model_base_url_override: None,
        step_id: None, // (#1483) set on the graph-step path only
        project_role_commit: project_role,
        system_prompt_override: None,
        lab_inputs: None,
        resume_from,
        // No CLI surface: a bare `dispatch` always gets a fresh tempdir. Why: #2153.
        host_out: None,
        max_turns_override: None,
        timeout_override_seconds: timeout,
    };
    // Signals become a flag instead of a kill; the crew-of-one machinery already finalizes, so no new guard.
    // Why: #2262.
    crate::launch_guard::arm();
    let _reap_watchdog = crate::launch_guard::spawn_reap_watchdog();
    let session = opts.session.clone();
    let _abort_watcher = crate::launch_guard::spawn_abort_watcher(session.mission_id());

    // The local half runs as a crew of one through the mission scheduler, closing a residency-lease bypass.
    // Why: #1509, #1487.
    let result = match fleet::dispatch_routed_via(opts, crew::dispatch_as_crew_of_one::dispatch_as_crew_of_one) {
        Ok(r) => r,
        Err(e) => {
            print_refusal_envelope(json, &e);
            crate::launch_guard::note_mission_abort(session.mission_id());
            // A signal-ended dispatch exits 130, as `mission launch` does; `report_*` so the message prints first.
            // Why: #2462.
            crate::launch_guard::report_reap_and_exit_on_signal(&e);
            return Err(e);
        }
    };
    // Quiet stderr under `--json` only on success: a failing dispatch's stderr is the diagnosis. Why: #1955.
    let quiet = json && result.exit_code == 0;
    if !quiet {
        // On stderr, so the `--json` envelope on stdout stays parseable.
        if let Some(line) = execution_id_line(&result) {
            eprintln!("{line}");
        }
    }
    print!("{}", dispatch_stdout_shown(json, &result.stdout));
    if !quiet && !result.stderr.is_empty() {
        eprint!("{}", dispatch_stderr_shown(&result.stderr));
    }
    Ok(result.exit_code)
}

/// Escaped with lines kept: it can quote what the model or an endpoint said.
fn dispatch_stderr_shown(stderr: &str) -> String {
    darkmux_types::user_files::escape_text_keeping_lines(stderr)
}

/// Without `--json` the model wrote it, so escapes print as text; a `--json` envelope prints byte for byte.
fn dispatch_stdout_shown(json: bool, stdout: &str) -> String {
    if json {
        stdout.to_string()
    } else {
        darkmux_types::user_files::escape_text_keeping_lines(stdout)
    }
}

/// A failure to print the envelope is said, not raised: the dispatch's own error is what returns. Why: #3505.
fn print_refusal_envelope(json: bool, e: &anyhow::Error) {
    let Some(code) = refused_dispatch_code(e).filter(|_| json) else { return };
    if let Err(printing) = cli_json::emit(&crew::dispatch_envelope::DispatchRefusedEnvelope::new(code, format!("{e:#}"))) {
        eprintln!("darkmux dispatch: could not print the refusal envelope: {printing:#}");
    }
}

/// From the one reading `dispatch.error` takes (`engine_dispatch::refusal_code`). Why: #3505.
fn refused_dispatch_code(e: &anyhow::Error) -> Option<String> {
    if let Some(code) = crew::engine_dispatch::refusal_code(e) {
        return Some(code.to_string());
    }
    e.chain().find_map(|c| {
        if let Some(failed) = c.downcast_ref::<fleet::DispatchFailed>() {
            return failed.code.clone();
        }
        c.downcast_ref::<fleet::SubmitRefused>().filter(|r| r.code == fleet::RefusalCode::Busy).map(|_| "busy".to_string())
    })
}

/// A job routed to another machine names none.
fn execution_id_line(result: &crew::dispatch::DispatchResult) -> Option<String> {
    result.execution.as_ref().map(|execution| format!("darkmux dispatch: execution id `{execution}`"))
}

/// Reads may target a roster peer; mutations (`machine eject`) stay local by construction. Why: #1426.
fn cmd_machine(sub: Option<MachineCmd>) -> Result<i32> {
    match sub {
        None => cmd_machine_status(None, None, false),
        Some(MachineCmd::Status {
            id,
            profiles: cli::ProfilesFileArg { profiles },
            json: cli::JsonFlag { json },
        }) => cmd_machine_status(id.as_deref(), profiles.as_deref(), json),
        Some(MachineCmd::Resources { id, json }) => cmd_machine_resources(id.as_deref(), json),
        Some(MachineCmd::Eject { dry_run }) => cmd_model_eject(dry_run),
        Some(MachineCmd::List { json }) => fleet_cli::cmd_machine_list(json),
        Some(MachineCmd::Add {
            id,
            address,
            description,
            allow_loopback,
        }) => fleet_cli::cmd_machine_add(&id, &address, description.as_deref(), allow_loopback),
        Some(MachineCmd::Remove { id }) => fleet_cli::cmd_machine_remove(&id),
        Some(MachineCmd::Trust { name, node, profiles, roles, images, workspace }) => {
            fleet_cli::cmd_machine_trust(&name, node.as_deref(), &profiles, &roles, images.as_deref(), workspace)
        }
        Some(MachineCmd::Untrust { name }) => fleet_cli::cmd_machine_untrust(&name),
    }
}

/// One bounded gather, zero model dispatches; with a roster `id`, the peer daemon's own response. Why: #1286.
fn cmd_machine_resources(id: Option<&str>, json: bool) -> Result<i32> {
    if let Some(id) = id {
        let value = fleet_cli::fetch_peer_json(id, "/machine/resources")?;
        print!("{}", fleet_cli::peer_resources_view(id, value, json)?);
        return Ok(0);
    }
    let ledger = darkmux_profiles::engine::local().ledger();
    if json {
        cli_json::emit(&ledger)?;
    } else {
        print!("{}", darkmux_profiles::model_ledger::render_human(&ledger));
    }
    Ok(0)
}

/// A peer's resident list, rendered like a local one; no profile match, which reads this host's registry.
fn machine_status_remote(id: &str, json: bool) -> Result<i32> {
    let value = fleet_cli::fetch_peer_json(id, "/machine/status")?;
    let (lms_unreachable, models) = peer_resident_list(id, &value)?;
    let engine = peer_engine(id, &value)?;
    let servers = peer_engine_servers(&value);
    if let Some(e) = engine.as_ref().filter(|e| e.usable && !e.reports_residency) {
        return residents_not_reported(e, &servers, json, Some(id));
    }
    if lms_unreachable {
        return peer_residents_unknown(id, engine, &servers, json);
    }
    render_peer_residents(id, &models, &servers, engine.as_ref(), json)
}

/// None from a peer before 5.10, which did not list them. Why: #3450.
fn peer_engine_servers(value: &serde_json::Value) -> Vec<darkmux_serve::wire::EngineServer> {
    value.get("engine_servers").and_then(|v| serde_json::from_value(v.clone()).ok()).unwrap_or_default()
}

fn render_peer_residents(
    id: &str,
    models: &[types::LoadedModel],
    servers: &[darkmux_serve::wire::EngineServer],
    engine: Option<&darkmux_serve::wire::MachineEngine>,
    json: bool,
) -> Result<i32> {
    let code = render_residents(Residents { loaded: models, servers }, None, None, json, Some(id), engine)?;
    if !json {
        println!();
        println!("{}", peer_utility_line(id));
    }
    Ok(code)
}

fn peer_resident_list(id: &str, value: &serde_json::Value) -> Result<(bool, Vec<types::LoadedModel>)> {
    // `lms_unreachable` means the residents are unknown, not zero: exit 2, never an all-clear. Why: #1426.
    let lms_unreachable = value
        .get("lms_unreachable")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    // A payload that does not parse is refused, never rendered as empty.
    let models: Vec<types::LoadedModel> = match value
        .get("models")
        .map(|m| serde_json::from_value(m.clone()))
    {
        Some(Ok(models)) => models,
        _ => anyhow::bail!(
            "machine `{id}` answered with a resident list this darkmux does not read ({})",
            fleet_cli::peer_reports(value)
        ),
    };
    Ok((lms_unreachable, models))
}

/// Unreadable or unstated is "not reported", never "none bound" and never "resident".
fn peer_utility_line(id: &str) -> String {
    let stated = fleet_cli::fetch_peer_json(id, "/machine/specs").ok().and_then(|specs| specs.get("utility_model").cloned());
    // Printed only after a known resident list, so the residency here is a reading.
    match stated {
        Some(v) => card_status::utility_line(serde_json::from_value::<darkmux_serve::wire::UtilityModel>(v).ok().as_ref(), true),
        None => format!("utility model: not reported by `{id}`; job: not shown here"),
    }
}

fn peer_residents_unknown(
    id: &str,
    engine: Option<darkmux_serve::wire::MachineEngine>,
    servers: &[darkmux_serve::wire::EngineServer],
    json: bool,
) -> Result<i32> {
    if json {
        cli_json::emit(&cli_json::MachineStatusOutput::lms_unreachable(Some(id.to_string()), engine, servers))?;
    } else {
        eprintln!("{}", peer_unreachable_line(id, engine.as_ref()));
        print!("{}", machine_servers::status_section(servers, darkmux_flow::presence::now_ms()));
    }
    Ok(2)
}

/// `None` from a peer older than 4.5; present but unreadable is refused, never read as LM Studio. Why: #316.
fn peer_engine(id: &str, value: &serde_json::Value) -> Result<Option<darkmux_serve::wire::MachineEngine>> {
    let Some(e) = value.get("engine").filter(|e| !e.is_null()) else {
        return Ok(None);
    };
    serde_json::from_value(e.clone())
        .map(Some)
        .map_err(|err| anyhow::anyhow!("machine `{id}` answered with an engine this darkmux does not read ({err})"))
}

fn peer_unreachable_line(id: &str, engine: Option<&darkmux_serve::wire::MachineEngine>) -> String {
    match engine.filter(|e| !e.usable) {
        Some(e) => format!(
            "machine `{id}`: its default engine `{}` cannot be used there: residents UNKNOWN, not empty. \
             `darkmux doctor` on `{id}` names why.",
            e.name
        ),
        None => format!(
            "machine `{id}`: the peer's daemon could not reach LMStudio (`lms ps` \
             failed there): residents UNKNOWN, not empty. Check LMStudio + the \
             `lms` CLI on `{id}`."
        ),
    }
}

fn residents_unknown_line(engine: &darkmux_serve::wire::MachineEngine, why: &str) -> String {
    if engine.usable {
        return format!(
            "this machine: could not query LMStudio (`lms ps` failed here) — residents \
             UNKNOWN, not empty. Check LMStudio + the `lms` CLI. ({why})"
        );
    }
    format!("this machine: {why}; residents UNKNOWN, not empty.")
}

fn local_residents_unknown(
    engine: darkmux_serve::wire::MachineEngine,
    why: &str,
    servers: &[darkmux_serve::wire::EngineServer],
    json: bool,
) -> Result<i32> {
    if json {
        cli_json::emit(&cli_json::MachineStatusOutput::lms_unreachable(
            darkmux_types::config_access::machine_id(),
            Some(engine),
            servers,
        ))?;
    } else {
        eprintln!("{}", residents_unknown_line(&engine, why));
        print!("{}", machine_servers::status_section(servers, darkmux_flow::presence::now_ms()));
    }
    Ok(2)
}

/// Not a failure: exit 0, said plainly. Why: #316.
fn residents_not_reported(
    engine: &darkmux_serve::wire::MachineEngine,
    servers: &[darkmux_serve::wire::EngineServer],
    json: bool,
    remote_id: Option<&str>,
) -> Result<i32> {
    if json {
        let machine_id = remote_id.map(str::to_string).or_else(darkmux_types::config_access::machine_id);
        cli_json::emit(&cli_json::MachineStatusOutput::lms_unreachable(machine_id, Some(engine.clone()), servers))?;
        return Ok(0);
    }
    let who = remote_id.map_or("this machine".to_string(), |id| format!("machine `{id}`"));
    println!(
        "{who}: its engine `{}` does not report which models it has loaded; residents not reported. \
         It loads whichever model a request names.",
        engine.name
    );
    print!("{}", machine_servers::status_section(servers, darkmux_flow::presence::now_ms()));
    Ok(0)
}

fn cmd_machine_status(id: Option<&str>, config: Option<&str>, json: bool) -> Result<i32> {
    if let Some(id) = id {
        return machine_status_remote(id, json);
    }
    // Same shape and exit code as the peer branch: the answer must not depend on who asks. Why: #2774.
    let darkmux_serve::EngineResidents { engine: engine_view, models: loaded, unknown, servers } =
        darkmux_serve::local_engine_residents();
    if engine_view.usable && !engine_view.reports_residency {
        return residents_not_reported(&engine_view, &servers, json, None);
    }
    if let Some(why) = unknown {
        return local_residents_unknown(engine_view, &why, &servers, json);
    }
    let (matches, registry_path): (Option<Vec<String>>, Option<String>) =
        match profiles::load_registry(config) {
            Ok(loaded_reg) => (
                Some(
                    loaded_reg
                        .registry
                        .profiles
                        .iter()
                        .filter(|(_, p)| profile_matches(p, &loaded, &servers))
                        .map(|(k, _)| k.clone())
                        .collect(),
                ),
                Some(loaded_reg.path.display().to_string()),
            ),
            // An explicit --profiles-file that does not load errors; only the default degrades. Why: #1426.
            Err(e) if config.is_some() => {
                return Err(e.context("reading --profiles-file for the profile-match column"))
            }
            Err(_) => (None, None),
        };
    let residents = Residents { loaded: &loaded, servers: &servers };
    let code = render_residents(residents, matches.as_deref(), registry_path.as_deref(), json, None, Some(&engine_view))?;
    if !json {
        println!();
        println!("{}", card_status::utility_line(darkmux_serve::local_utility_model(&loaded).as_ref(), true));
    }
    Ok(code)
}

#[derive(Clone, Copy)]
struct Residents<'a> {
    loaded: &'a [types::LoadedModel],
    servers: &'a [darkmux_serve::wire::EngineServer],
}

fn render_residents(
    residents: Residents<'_>,
    matches: Option<&[String]>,
    registry_path: Option<&str>,
    json: bool,
    remote_id: Option<&str>,
    engine: Option<&darkmux_serve::wire::MachineEngine>,
) -> Result<i32> {
    let Residents { loaded, servers } = residents;
    let (managed, user): (Vec<_>, Vec<_>) = loaded
        .iter()
        .partition(|m| ownership::is_darkmux_owned(&m.identifier));
    if json {
        cli_json::emit(&cli_json::MachineStatusOutput {
            machine_id: remote_id.map(str::to_string).or_else(darkmux_types::config_access::machine_id),
            lms_unreachable: false,
            engine: engine.cloned(),
            managed,
            user_state: user,
            engine_servers: servers,
            matching_profiles: matches,
            registry: registry_path,
        })?;
        return Ok(0);
    }
    if let Some(id) = remote_id {
        println!("{}", darkmux_types::style::header(&format!("machine `{id}` (remote):")));
        println!();
    }
    // The operator never has to wonder which registry the match line read.
    if let Some(p) = registry_path {
        println!("registry: {p}");
        println!();
    }
    println!("{}", darkmux_types::style::header(&format!("darkmux-managed ({}):", managed.len())));
    if managed.is_empty() {
        println!("  (none — a dispatch loads what its staffing needs)");
    } else {
        for m in &managed {
            println!(
                "  {} ctx={:<8} {:<10} {}",
                darkmux_types::style::accent(&format!("{:<46}", m.identifier)),
                m.context,
                m.size,
                darkmux_types::style::dim(&m.status)
            );
        }
    }
    print!("{}", machine_servers::status_section(servers, darkmux_flow::presence::now_ms()));
    println!();
    println!("{}", darkmux_types::style::header(&format!("user state ({}):", user.len())));
    if user.is_empty() {
        println!("  (none — LMStudio is exclusively darkmux's right now)");
    } else {
        for m in &user {
            println!(
                "  {} ctx={:<8} {:<10} {}",
                darkmux_types::style::dim(&format!("{:<46}", m.identifier)),
                m.context,
                m.size,
                darkmux_types::style::dim(&m.status)
            );
        }
        println!();
        println!("note: darkmux will never unload entries under `user state` — they're");
        println!("      yours. Use `lms unload <identifier>` to remove them manually.");
    }
    // Local reads only: a peer's residents cannot be matched against this host's registry.
    if let Some(matches) = matches {
        println!();
        if matches.is_empty() {
            println!("matches no registered profile");
        } else {
            let listed: Vec<&str> = matches.iter().map(|s| s.as_str()).collect();
            println!("matches profile(s): {}", listed.join(", "));
        }
    }
    Ok(0)
}

fn cmd_model_eject(dry_run: bool) -> Result<i32> {
    // The one unloader, shared with the thermal tier-5 stop; servers first, so they stop even when
    // LM Studio cannot be asked. Why: #2774, #3450.
    let (out, err, servers_failed) = machine_servers::eject_lines(&ownership::eject_servers(dry_run), dry_run);
    print!("{out}");
    eprint!("{err}");
    let summary = ownership::eject_all_managed(dry_run)?;
    // A stuck resident does not abort the sweep: report what stayed and exit non-zero. Why: #2774.
    let had_failures = !summary.failed.is_empty();
    for f in &summary.failed {
        eprintln!("darkmux: ⚠ could not eject {} — {}", f.identifier, f.error);
    }
    if summary.ejected.is_empty() && !had_failures {
        println!("no darkmux-managed loads to eject");
        if summary.user_loaded_count > 0 {
            println!(
                "({} user-loaded model(s) untouched — use `lms unload <identifier>` for those)",
                summary.user_loaded_count
            );
        }
        return Ok(i32::from(servers_failed));
    }
    let (each, verb) = if dry_run { ("would eject", "would eject") } else { ("eject", "ejected") };
    for m in &summary.ejected {
        println!("{each} {} (ctx={})", m.identifier, m.context);
    }
    let mut line = format!("{verb} {} model(s)", summary.ejected.len());
    if summary.user_loaded_count > 0 {
        line.push_str(&format!(", respected {} user-loaded model(s)", summary.user_loaded_count));
    }
    if had_failures {
        line.push_str(&format!(", {} FAILED to eject", summary.failed.len()));
    }
    if dry_run {
        line.push_str(" [DRY RUN]");
    }
    println!("{line}");
    Ok(i32::from(had_failures || servers_failed))
}

fn cmd_profile(sub: ProfileCmd) -> Result<i32> {
    match sub {
        ProfileCmd::List {
            profiles: cli::ProfilesFileArg { profiles },
            json: cli::JsonFlag { json },
            machine,
            remote,
        } => {
            // (None from `run`: the named machine is this one, so the plain
            // local list answers.)
            let target = profile_remote::Target::from_flags(machine.as_deref(), remote);
            match target.map(|t| profile_remote::run(t, json)).transpose()?.flatten() {
                Some(code) => Ok(code),
                None => cmd_profiles(profiles.as_deref(), json),
            }
        }
        ProfileCmd::Scan {
            profiles: cli::ProfilesFileArg { profiles },
        } => cmd_scan(profiles.as_deref()),
        ProfileCmd::Draft {
            name,
            model,
            task_class,
            params,
            max_ctx,
        } => {
            let task = heuristics::TaskClass::parse(&task_class).ok_or_else(|| {
                anyhow::anyhow!("unknown task-class '{task_class}'. Try: fast | mid | long")
            })?;
            // An unknown model needs --params, or it would silently bucket as Tiny.
            let available = engine::local().catalog().unwrap_or_default();
            let meta = match available.iter().find(|m| m.model_key == model).cloned() {
                Some(found) => {
                    if params.is_some() || max_ctx.is_some() {
                        eprintln!(
                            "note: model `{model}` is in `lms ls`; --params/--max-ctx overrides ignored."
                        );
                    }
                    found
                }
                None => {
                    let Some(params) = params.as_deref() else {
                        anyhow::bail!(
                            "model `{model}` not found in `lms ls` (not downloaded yet?). \
                             Re-run with `--params <NB>` (e.g. `--params 70B`) to draft a \
                             profile from explicit metadata, or download the model first \
                             so heuristics can read its size + max context length."
                        );
                    };
                    eprintln!(
                        "note: model `{model}` not found in `lms ls`; using --params={params}. \
                         Heuristics are tighter when the model is downloaded — re-run after \
                         download for the canonical draft."
                    );
                    engine::ModelMeta {
                        model_key: model.clone(),
                        display_name: model.clone(),
                        publisher: "".into(),
                        size_bytes: 0,
                        params_string: Some(params.to_string()),
                        architecture: None,
                        max_context_length: max_ctx,
                        trained_for_tool_use: true,
                        model_type: "llm".into(),
                        load_names: Vec::new(),
                    }
                }
            };

            let suggestion = heuristics::suggest_profile(&meta, task);
            cli_json::emit(&heuristics::draft_profile(&name, &model, &suggestion))?;
            eprintln!();
            eprintln!("// Copy the above into the `profiles` block of ~/.darkmux/profiles.json,");
            eprintln!("// then run `darkmux doctor` to verify the result.");
            Ok(0)
        }
    }
}

fn print_init_utility_model(report: &init::InitReport, p: &std::path::Path) {
    if let Some(id) = report.utility_model_filled.as_deref() {
        let (engine, kind) = report.models_engine.as_deref().map_or(("LM Studio".to_string(), "downloaded "), |n| (format!("`{n}`"), "listed "));
        println!("utility model: `{id}` (the registry named one {engine} does not have; this is the closest {kind}match, edit {} to change)", p.display());
    } else if let Some(reason) = report.utility_model_unfilled_reason.as_deref() {
        println!("utility model: not verified. {reason}");
    } else if let Some(reason) = report.utility_model_unregistered_reason.as_deref() {
        println!("utility model: not registered. {reason}");
    }
    if let Some(n) = report.utility_model_n_ctx {
        println!("utility model window: {n} tokens (sized from this machine's AI headroom; edit {} to change)", p.display());
    }
}

fn hook_line(settings: &std::path::Path, already_present: bool, repaired: bool) -> String {
    let at = settings.display();
    if already_present {
        format!("hook: already present in {at}")
    } else if repaired {
        format!("hook: repaired in {at}: Claude Code was skipping the entry an older darkmux wrote")
    } else {
        format!("hook: added to {at}")
    }
}

/// Printed first: the models below were planned from that engine. Why: #316.
fn print_init_engine(report: &init::InitReport, dry_run: bool) {
    if let Some(engine) = report.engine.as_ref() {
        for line in engine.lines(!dry_run && report.engine_unrecorded.is_none()) {
            println!("{line}");
        }
    }
    if let Some(reason) = report.engine_unrecorded.as_deref() {
        println!("  not recorded: {reason}");
    }
}

/// `true` when an add was refused. Why: #3569.
fn print_init_detected(report: &init::InitReport) -> bool {
    if let Some(found) = report.detected.as_ref() {
        init_detect::detected_lines(found).iter().for_each(|l| println!("{l}"));
    }
    let Some((outcome, path)) = report.engine_add.as_ref() else { return false };
    println!("{}", init_detect::add_line(outcome, path));
    matches!(outcome, init_detect::AddOutcome::Refused(_))
}

fn print_init_skills(report: &init::InitReport) {
    println!(
        "skills targets: {}",
        report
            .skills_targets
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    );
    if !report.skills_installed.is_empty() {
        println!(
            "  installed ({}): {}",
            report.skills_installed.len(),
            report.skills_installed.join(", ")
        );
    }
    if !report.skills_overwritten.is_empty() {
        println!(
            "  overwritten ({}): {}",
            report.skills_overwritten.len(),
            report.skills_overwritten.join(", ")
        );
    }
    if !report.skills_skipped.is_empty() {
        println!(
            "  skipped ({}): {}",
            report.skills_skipped.len(),
            report.skills_skipped.join(", ")
        );
    }
    if !report.skills_ignored.is_empty() {
        // Only darkmux-* names are ever installed. Why: #3795.
        println!(
            "  not installed, outside the darkmux-* namespace ({}): {}",
            report.skills_ignored.len(),
            report.skills_ignored.join(", ")
        );
    }
    if !report.skills_protected.is_empty() {
        // Refresh cannot tell an older bundled copy from an edit, so it declines; on the first run after an
        // upgrade that is every skill, so the line says so. Why: #1927.
        println!(
            "  kept as-is, not refreshed ({}): {}",
            report.skills_protected.len(),
            report.skills_protected.join(", ")
        );
        for line in [
            "    why: darkmux refreshes a skill only when it can prove it wrote the installed copy",
            "         itself, by matching a provenance stamp it records at install time. These",
            "         differ from the bundled copy and carry no stamp, or carry one that no longer",
            "         matches.",
            "    a skill installed by a darkmux older than this one has no stamp at all, so the",
            "         first run after an upgrade lists every skill here even if you never edited one.",
            "    to take this binary's version: `darkmux init --force` — overwrites ALL of the above",
            "         (any edit of yours included) and records provenance, so later runs refresh",
            "         silently.",
            "    to refresh just ONE of them, keeping the rest: delete that skill's directory under",
            "         the target above and re-run `darkmux init` — it reinstalls the missing one and",
            "         leaves the others exactly as they are. `--force` is all-or-nothing; this is not.",
            "    to keep an edit: do nothing. `darkmux doctor` keeps flagging these as differing",
            "         from the bundled copy; that is the reminder, not an error.",
        ] {
            println!("{line}");
        }
    }
    if !report.skills_force_overwrote_modified.is_empty() {
        // darkmux cannot prove an edit, only fail to prove none: the wording describes, never adjudicates.
        // Why: #1927, #1839.
        println!(
            "  --force overwrote without proof they were unmodified ({}): {}",
            report.skills_force_overwrote_modified.len(),
            report.skills_force_overwrote_modified.join(", ")
        );
        println!(
            "    any local edit in those is gone. darkmux had no provenance stamp for them (or a"
        );
        println!(
            "    stale one), so it could not tell an edit from a copy an older darkmux installed."
        );
    }
}

fn print_init_registry(report: &init::InitReport) {
    let Some(p) = report.profile_registry_path.as_ref() else { return };
    init::registry_lines(p, report).iter().for_each(|l| println!("{l}"));
    let has_it = report.models_engine.as_deref().map_or("LM Studio has it".to_string(), |n| format!("`{n}` lists it"));
    if let Some(id) = report.worker_model_filled.as_deref() {
        let profiles = init::named_profiles(&report.worker_profiles_filled);
        println!("worker model: `{id}` ({has_it}; now set in {profiles}, edit {} to change)", p.display());
    } else if let Some(reason) = report.worker_model_unfilled_reason.as_deref() {
        println!("worker model: not set. {reason}");
    }
    print_init_utility_model(report, p);
}

fn cmd_init(opts: init::InitOptions) -> Result<i32> {
    let dry_run = opts.dry_run;
    let report = init::init(&opts)?;
    print_init_engine(&report, dry_run);
    let add_refused = print_init_detected(&report);
    print_init_registry(&report);
    if let Some(line) = init::config_line(&report) {
        println!("{line}");
    }
    print_init_skills(&report);
    let first_fix = init::first_fix(&report);
    if let Some(p) = report.hook_added {
        println!("{}", hook_line(&p, report.hook_already_present, report.hook_repaired));
    }
    if let Some(p) = report.claude_md_path {
        if report.claude_md_already_present {
            println!("CLAUDE.md: already integrated at {}", p.display());
        } else if report.claude_md_appended {
            println!("CLAUDE.md: integration section appended to {}", p.display());
        }
    }
    if let Some(p) = report.agents_md_path {
        if report.agents_md_already_present {
            println!("AGENTS.md: already integrated at {}", p.display());
        } else if report.agents_md_appended {
            println!("AGENTS.md: integration section appended to {}", p.display());
        }
    }
    if dry_run {
        println!("[DRY RUN — nothing was written]");
    } else {
        println!();
        println!("Next steps:");
        // The runtime image is pulled on the first dispatch; no `docker build` step. Why: #2053.
        let mut n = 0;
        let mut step = |text: &str| {
            n += 1;
            println!("  {n}. {text}");
        };
        if let Some(fix) = first_fix.as_deref() {
            step(fix);
        }
        first_steps(
            darkmux_types::config_access::sandbox_with_source().ok().map(|(v, _)| v),
            darkmux_sandbox::selection().is_ok(),
        )
        .into_iter()
        .for_each(&mut step);
    }
    Ok(i32::from(add_refused))
}

/// Docker is named only when the sandbox is Docker; a sandbox that cannot run here gets no dispatch.
/// Why: #3112.
fn first_steps(sandbox: Option<darkmux_types::config::SandboxKind>, runs_here: bool) -> [&'static str; 3] {
    match sandbox.filter(|_| runs_here) {
        Some(darkmux_types::config::SandboxKind::Seatbelt) => [
            "First answer: `darkmux radio \"do you have a brain?\"`",
            "Check the setup: `darkmux doctor`",
            "A first dispatch, in macOS's own sandbox (no Docker needed): `darkmux dispatch code-reviewer \"What do you do?\"`",
        ],
        Some(darkmux_types::config::SandboxKind::Landlock) => [
            "First answer: `darkmux radio \"do you have a brain?\"`",
            "Check the setup: `darkmux doctor`",
            "A first dispatch, in the kernel's own sandbox (no Docker needed): `darkmux dispatch code-reviewer \"What do you do?\"`",
        ],
        None if sandbox.is_some_and(|k| k != darkmux_types::config::SandboxKind::Docker) => [
            "First answer, no Docker needed: `darkmux radio \"do you have a brain?\"`",
            "Check the setup: `darkmux doctor`",
            match sandbox {
                Some(darkmux_types::config::SandboxKind::Seatbelt) => {
                    "No first dispatch yet: `runtime.sandbox` `seatbelt` cannot run here (`darkmux doctor` says why); `darkmux config set runtime.sandbox docker` uses Docker"
                }
                _ => {
                    "No first dispatch yet: `runtime.sandbox` `landlock` cannot run here (`darkmux doctor` says why); `darkmux config set runtime.sandbox docker` uses Docker"
                }
            },
        ],
        _ => [
            "First answer, no Docker needed: `darkmux radio \"do you have a brain?\"`",
            "Check the setup: `darkmux doctor`",
            "With Docker running, a first dispatch: `darkmux dispatch code-reviewer \"What do you do?\"` (the runtime image is pulled on first use; `runtime.sandbox` is `docker`)",
        ],
    }
}

fn profile_matches(
    profile: &types::Profile,
    loaded: &[types::LoadedModel],
    servers: &[darkmux_serve::wire::EngineServer],
) -> bool {
    // Endpoint models never appear in `lms ps`: local models only, and a pure-endpoint profile matches
    // when nothing is loaded. Servers darkmux started count as loaded. Why: #1282, #3450.
    let (on_servers, on_lms): (Vec<&types::ProfileModel>, Vec<&types::ProfileModel>) =
        profile.models.iter().filter(|m| m.is_managed()).partition(|m| machine_servers::on_a_server(m));
    if on_lms.len() != loaded.len() || on_servers.len() != servers.len() {
        return false;
    }
    if !on_servers.iter().all(|m| machine_servers::serves(servers, m)) {
        return false;
    }
    for m in on_lms {
        // A bare copy of the same model is user state. Why: #1274.
        let ident = ownership::namespaced_identifier(m);
        let Some(cur) = loaded.iter().find(|x| x.identifier == ident) else {
            return false;
        };
        // A LOCAL model with no declared `n_ctx` (a resolution error surfaced
        // by swap/dispatch/doctor) can never assert a matching loaded context.
        if m.n_ctx != Some(cur.context as u32) {
            return false;
        }
    }
    true
}

fn profile_list(registry: &types::ProfileRegistry, path: &std::path::Path, config: Option<&str>) -> cli_json::ProfileList {
    cli_json::ProfileList {
        registry_path: path.display().to_string(),
        registry: registry.shown(),
        availability: cli_json::ModelAvailability::of(registry, config),
    }
}

fn cmd_profiles(config: Option<&str>, json: bool) -> Result<i32> {
    let loaded = profiles::load_registry(config)?;
    if json {
        cli_json::emit(&profile_list(&loaded.registry, &loaded.path, config))?;
        return Ok(0);
    }
    println!("{}", darkmux_types::style::header(&format!("registry: {}", loaded.path.display())));
    for (name, profile) in &loaded.registry.profiles {
        let default_marker = if loaded.registry.default_profile.as_deref() == Some(name) {
            &format!(" {}", darkmux_types::style::success("(default)"))
        } else {
            ""
        };
        println!("\n{}{}", darkmux_types::style::accent(name), default_marker);
        if let Some(desc) = profile.description.as_deref() {
            println!("  {}", darkmux_types::style::dim(desc));
        }
        // Models carry no role; mark the default model. Why: #590.
        let default_id = profile.default_model_id();
        for m in &profile.models {
            let marker = if Some(m.id.as_str()) == default_id {
                "default"
            } else {
                ""
            };
            // Endpoint models have no local context to declare. Why: #1282.
            let ctx = model_ctx_label(m, &loaded.registry);
            println!("  - {} {} @ {}", darkmux_types::style::dim(&format!("{:<10}", marker)), m.id, ctx);
        }
    }
    // Host only, never the path or a credential. Why: #2902.
    if !loaded.registry.endpoints.is_empty() {
        println!("\n{}", darkmux_types::style::accent("endpoints"));
        for (id, ep) in &loaded.registry.endpoints {
            println!("  - {id}: {}", endpoint_label(ep));
        }
    }
    Ok(0)
}

fn endpoint_label(ep: &darkmux_types::ModelEndpoint) -> String {
    if ep.unfilled_slot().is_some() {
        return "a sample, not filled in".to_string();
    }
    match ep.kind() {
        // The backend's own token, so a Tensorfold endpoint never reads as LM Studio. Why: #3448.
        Ok(darkmux_types::EndpointKind::Managed(backend)) => {
            format!("managed ({})", darkmux_types::config_enum::ConfigEnum::token(backend))
        }
        // A remote console viewer is not shown where requests go: the host is an address.
        Ok(darkmux_types::EndpointKind::Unmanaged) if darkmux_types::panel_audience::remote() => {
            format!("unmanaged @ {}", darkmux_types::panel_audience::WITHHELD)
        }
        Ok(darkmux_types::EndpointKind::Unmanaged) => {
            format!("unmanaged @ {}", ep.host().unwrap_or_else(|| "?".to_string()))
        }
        Err(e) => format!("unusable: {e}"),
    }
}

/// Says why an id cannot be used: quarantined, defined but unusable, or not defined. Why: #2902.
fn model_ctx_label(m: &types::ProfileModel, registry: &darkmux_types::ProfileRegistry) -> String {
    use darkmux_types::QuarantinedEntryKind;
    if let Some(n) = m.n_ctx {
        return format!("ctx {n}");
    }
    if m.is_managed() {
        return "ctx unset".to_string();
    }
    let Some(id) = m.endpoint.as_ref().and_then(|e| e.named_id()) else {
        return "endpoint".to_string();
    };
    if m.endpoint_kind().is_ok() {
        return format!("endpoint `{id}`");
    }
    let quarantined = registry
        .quarantined
        .iter()
        .any(|q| q.kind == QuarantinedEntryKind::Endpoint && (q.name == id || q.name == "endpoints"));
    if quarantined {
        format!("endpoint `{id}` (quarantined: its `endpoints` entry failed to parse; see `darkmux doctor`)")
    } else if registry.endpoints.contains_key(id) {
        format!("endpoint `{id}` (unusable; see `darkmux doctor`)")
    } else {
        format!("endpoint `{id}` (not defined in `endpoints`)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Why: #3112.
    #[test]
    fn clear_file_wins_over_a_file_and_neither_leaves_it_unchanged() {
        assert_eq!(lesson_file_update(Some("a.rs"), true), Some(None));
        assert_eq!(lesson_file_update(Some("a.rs"), false), Some(Some("a.rs")));
        assert_eq!(lesson_file_update(None, false), None);
    }

    #[test]
    fn a_lesson_that_is_not_in_the_store_exits_1() {
        assert_eq!(report_lesson_change(true, "edited", 3, "repo"), 0);
        assert_eq!(report_lesson_change(false, "edited", 3, "repo"), 1);
    }

    #[test]
    fn inits_first_steps_follow_the_sandbox_and_whether_it_runs_here() {
        use darkmux_types::config::SandboxKind::{Docker, Landlock, Seatbelt};
        let docker = "With Docker running, a first dispatch: `darkmux dispatch code-reviewer \"What do you do?\"` (the runtime image is pulled on first use; `runtime.sandbox` is `docker`)";
        let cases = [
            (Some(Seatbelt), true, "A first dispatch, in macOS's own sandbox (no Docker needed): `darkmux dispatch code-reviewer \"What do you do?\"`"),
            (Some(Landlock), true, "A first dispatch, in the kernel's own sandbox (no Docker needed): `darkmux dispatch code-reviewer \"What do you do?\"`"),
            (Some(Seatbelt), false, "No first dispatch yet: `runtime.sandbox` `seatbelt` cannot run here (`darkmux doctor` says why); `darkmux config set runtime.sandbox docker` uses Docker"),
            (Some(Landlock), false, "No first dispatch yet: `runtime.sandbox` `landlock` cannot run here (`darkmux doctor` says why); `darkmux config set runtime.sandbox docker` uses Docker"),
            (Some(Docker), true, docker),
            (Some(Docker), false, docker),
            (None, true, docker),
            (None, false, docker),
        ];
        for (sandbox, runs_here, third) in cases {
            let on_host = matches!(sandbox, Some(Seatbelt | Landlock)) && runs_here;
            let first = if on_host {
                "First answer: `darkmux radio \"do you have a brain?\"`"
            } else {
                "First answer, no Docker needed: `darkmux radio \"do you have a brain?\"`"
            };
            assert_eq!(first_steps(sandbox, runs_here), [first, "Check the setup: `darkmux doctor`", third], "{sandbox:?} runs_here={runs_here}");
        }
    }

    /// Why: #3505.
    #[test]
    fn a_refused_dispatchs_code_is_read_off_its_error() {
        let local = anyhow::Error::from(crew::engine_dispatch::EngineRefusal {
            code: "memory_in_use",
            message: "no".into(),
            waiting_on: None,
        })
        .context("making the model resident");
        assert_eq!(refused_dispatch_code(&local).as_deref(), Some("memory_in_use"));
        let run = anyhow::Error::from(crew::engine_dispatch::RefusedRun { code: "wont_fit", text: "step `s`: no".into() });
        assert_eq!(refused_dispatch_code(&run).as_deref(), Some("wont_fit"));
        let remote = anyhow::Error::from(fleet::DispatchFailed { code: Some("busy".into()), reason: "studio: no".into() });
        assert_eq!(refused_dispatch_code(&remote).as_deref(), Some("busy"));
        let seat = anyhow::Error::from(fleet::SubmitRefused { code: fleet::RefusalCode::Busy, reason: "busy".into() });
        assert_eq!(refused_dispatch_code(&seat).as_deref(), Some("busy"));
        let scope = anyhow::Error::from(fleet::SubmitRefused { code: fleet::RefusalCode::NotListed, reason: "no".into() });
        assert_eq!(refused_dispatch_code(&scope), None, "a fleet refusal of another kind is no dispatch code");
        assert_eq!(refused_dispatch_code(&anyhow::anyhow!("docker exited 125")), None);
        let printed = cli_json::render(&crew::dispatch_envelope::DispatchRefusedEnvelope::new("busy", "darkmux dispatch: no")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&printed).unwrap();
        assert_eq!(v, serde_json::json!({"result": "refused", "code": "busy", "error": "darkmux dispatch: no"}));
    }

    /// Why: #3287.
    #[test]
    fn a_peer_status_body_reads_as_reachability_and_residents_or_is_refused() {
        let ok = serde_json::json!({
            "models": [{ "identifier": "darkmux:m", "model": "m", "status": "idle", "size": "1 GB", "context": 4096 }]
        });
        let (unreachable, models) = peer_resident_list("studio", &ok).unwrap();
        assert!(!unreachable, "absent means reachable");
        assert_eq!(models.iter().map(|m| m.identifier.as_str()).collect::<Vec<_>>(), ["darkmux:m"]);
        let degraded = serde_json::json!({ "lms_unreachable": true, "models": [] });
        let (unreachable, models) = peer_resident_list("studio", &degraded).unwrap();
        assert!(unreachable && models.is_empty());
        for body in [serde_json::json!({}), serde_json::json!({ "models": "nope" })] {
            let err = peer_resident_list("studio", &body).unwrap_err().to_string();
            assert!(err.contains("machine `studio` answered with a resident list this darkmux does not read"), "{err}");
        }
    }

    #[test]
    fn a_correction_shows_its_execution_or_says_it_has_none() {
        let id = darkmux_types::execution_id::ExecutionId::mint();
        let correction = |execution_id| crew::corrections::Correction { ts: "t".into(), execution_id, text: "x".into() };
        assert_eq!(correction_origin(&correction(Some(id.clone()))), id.as_str());
        assert_eq!(correction_origin(&correction(None)), "no execution recorded");
    }

    #[test]
    fn a_message_given_with_a_resume_is_reported_as_ignored() {
        assert!(resume_message_note(true, true).is_some_and(|n| n.contains("ignored")));
        assert_eq!(resume_message_note(true, false), None);
        assert_eq!(resume_message_note(false, true), None);
    }

    #[test]
    fn a_resume_without_a_message_defaults_it_and_an_explicit_message_wins() {
        let defaulted = resolve_dispatch_message("coder", None, None, true).unwrap();
        assert_eq!(defaulted, RESUME_DEFAULT_MESSAGE);
        let given = resolve_dispatch_message("coder", Some("do x".into()), None, true).unwrap();
        assert_eq!(given, "do x");
    }

    #[test]
    fn dispatch_prints_the_execution_id_that_every_execution_flag_takes() {
        let execution = darkmux_types::execution_id::ExecutionId::mint();
        let mut result = crew::dispatch::DispatchResult {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
            session_id: test_session("s"),
            runtimes: Default::default(),
            execution: Some(execution.clone()),
            out_dir: None,
            trajectory: None,
            recorded: None,
        };
        let line = execution_id_line(&result).expect("a local dispatch names its execution");
        assert!(line.contains(execution.as_str()), "{line}");
        assert!(!line.contains(&result.session_id.wire()), "the session id is not the execution id: {line}");
        let printed = line.split('`').nth(1).unwrap();
        assert_eq!(flow_cli::parse_execution_arg(printed).unwrap(), execution);

        result.execution = None;
        assert_eq!(execution_id_line(&result), None, "a routed job has no local execution to name");
    }

    /// Why: #2902.
    #[test]
    fn profile_list_json_holds_no_credential_from_an_endpoint() {
        let registry: types::ProfileRegistry = serde_json::from_str(
            r#"{"profiles":{"p":{"models":[{"id":"a","endpoint":"e","api_key":"s3cret"}]}},"endpoints":{"e":{"url":"http://kain:s3cret@h:1/v1"}}}"#,
        )
        .unwrap();
        let shown = cli_json::render(&profile_list(&registry, std::path::Path::new("/r.json"), None)).unwrap();
        assert!(!shown.contains("s3cret") && shown.contains("@h:1/v1"), "{shown}");
        assert_eq!(registry.endpoints["e"].url.as_deref(), Some("http://kain:s3cret@h:1/v1"));
    }

    #[test]
    fn profile_list_says_why_an_endpoint_id_cannot_be_used() {
        let tmp = tempfile::TempDir::new().unwrap();
        let p = tmp.path().join("profiles.json");
        std::fs::write(
            &p,
            r#"{"profiles":{"p":{"models":[
                    {"id":"a","endpoint":"bad"},{"id":"b","endpoint":"ghost"},
                    {"id":"c","endpoint":"newer"},{"id":"d","endpoint":"ok"}]}},
                "endpoints":{"bad":{"url":5},"newer":{"managed":"machine"},"ok":{"url":"https://h.example/v1"}}}"#,
        )
        .unwrap();
        let reg = profiles::load_registry(p.to_str()).unwrap().registry;
        let label = |i: usize| model_ctx_label(&reg.profiles["p"].models[i], &reg);
        assert!(label(0).contains("quarantined"), "{}", label(0));
        assert!(label(1).contains("not defined"), "{}", label(1));
        assert!(label(2).contains("unusable"), "{}", label(2));
        assert_eq!(label(3), "endpoint `ok`");
    }

    // ─── profile_matches (#1282) ─────────────────────────────────────

    fn local_model(id: &str, n_ctx: u32) -> types::ProfileModel {
        types::ProfileModel {
            id: id.to_string(),
            n_ctx: Some(n_ctx),
            ..Default::default()
        }
    }

    fn remote_model(id: &str, n_ctx: Option<u32>) -> types::ProfileModel {
        types::ProfileModel {
            id: id.to_string(),
            n_ctx,
            endpoint: Some(types::ModelEndpoint {
                url: Some("https://example.azure.com/openai".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn profile_of(models: Vec<types::ProfileModel>) -> types::Profile {
        types::Profile {
            models,
            ..Default::default()
        }
    }

    fn loaded_model(identifier: &str, context: u64) -> types::LoadedModel {
        types::LoadedModel {
            identifier: identifier.to_string(),
            model: identifier.to_string(),
            status: "loaded".to_string(),
            size: "1 GB".to_string(),
            context,
            queued: None,
        }
    }

    #[test]
    fn profile_matches_skips_endpoint_models_in_hybrid_profile() {
        // Only the local half of a hybrid profile appears in `lms ps`. Why: #1282.
        let profile = profile_of(vec![
            local_model("worker", 32000),
            remote_model("gpt-remote", None),
        ]);
        let loaded = vec![loaded_model("darkmux:worker", 32000)];
        assert!(profile_matches(&profile, &loaded, &[]));
        // A remote model with a DECLARED n_ctx ceiling is still skipped —
        // it's never locally loaded regardless.
        let profile = profile_of(vec![
            local_model("worker", 32000),
            remote_model("gpt-remote", Some(100000)),
        ]);
        assert!(profile_matches(&profile, &loaded, &[]));
    }

    #[test]
    fn profile_matches_pure_endpoint_profile_matches_empty_loaded_state() {
        let profile = profile_of(vec![remote_model("gpt-remote", None)]);
        assert!(profile_matches(&profile, &[], &[]));
        assert!(!profile_matches(&profile, &[loaded_model("darkmux:worker", 32000)], &[]));
    }

    #[test]
    fn profile_matches_still_requires_local_models_present_at_declared_ctx() {
        let profile = profile_of(vec![
            local_model("worker", 32000),
            remote_model("gpt-remote", None),
        ]);
        assert!(!profile_matches(&profile, &[], &[]));
        assert!(!profile_matches(&profile, &[loaded_model("darkmux:worker", 4096)], &[]));
    }

    fn tensorfold_model(endpoint: &str, id: &str, n_ctx: u32) -> types::ProfileModel {
        types::ProfileModel {
            id: id.to_string(),
            n_ctx: Some(n_ctx),
            endpoint: Some(types::ModelEndpoint {
                managed: Some(types::ManagedBackend::Tensorfold.into()),
                port: Some(8091),
                source: types::EndpointSource::Named(endpoint.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn engine_server(endpoint: &str, model: &str, n_ctx: u32) -> darkmux_serve::wire::EngineServer {
        darkmux_serve::wire::EngineServer {
            endpoint: endpoint.into(),
            engine: "tensorfold".into(),
            model: model.into(),
            served_name: format!("darkmux:{model}"),
            n_ctx,
            port: 8091,
            pid: 4242,
            started_at_ms: 0,
            answering: true,
        }
    }

    /// Why: #1274.
    #[test]
    fn profile_matches_darkmuxs_namespaced_load_not_a_user_copy() {
        let profile = profile_of(vec![local_model("worker", 32000)]);
        assert!(profile_matches(&profile, &[loaded_model("darkmux:worker", 32000)], &[]));
        assert!(!profile_matches(&profile, &[loaded_model("worker", 32000)], &[]), "a user-loaded copy");
    }

    /// Why: #3450.
    #[test]
    fn profile_matches_counts_a_model_on_darkmuxs_engine_server() {
        let tf = tensorfold_model("tf", "TensorFold/q38", 262_144);
        let solo = profile_of(vec![tf.clone()]);
        assert!(profile_matches(&solo, &[], &[engine_server("tf", "TensorFold/q38", 262_144)]));
        assert!(!profile_matches(&solo, &[], &[]), "no server running");
        assert!(!profile_matches(&solo, &[], &[engine_server("tf", "TensorFold/q38", 8192)]), "another context");
        let hybrid = profile_of(vec![local_model("worker", 32000), tf]);
        let lms = [loaded_model("darkmux:worker", 32000)];
        assert!(profile_matches(&hybrid, &lms, &[engine_server("tf", "TensorFold/q38", 262_144)]));
        assert!(!profile_matches(&hybrid, &lms, &[]), "the server half is missing");
        // A server for another profile is part of what is loaded, as an
        // extra LM Studio load is.
        let lms_only = profile_of(vec![local_model("worker", 32000)]);
        assert!(!profile_matches(&lms_only, &lms, &[engine_server("tf", "TensorFold/q38", 262_144)]));
    }

    #[test]
    fn derive_profile_name_strips_publisher_and_lowercases() {
        let n = derive_profile_name("nousresearch/hermes-4-70b", heuristics::TaskClass::Mid);
        assert_eq!(n, "hermes-4-70b-mid");
    }

    #[test]
    fn derive_profile_name_preserves_dot_in_version() {
        let n = derive_profile_name(
            "mlx-community/Qwen3-1.7B-MLX-MXFP4",
            heuristics::TaskClass::Fast,
        );
        assert_eq!(n, "qwen3-1.7b-mlx-mxfp4-fast");
    }

    #[test]
    fn derive_profile_name_collision_when_publishers_differ() {
        let a = derive_profile_name("unsloth/Qwen-7B", heuristics::TaskClass::Fast);
        let b = derive_profile_name("lmstudio-community/Qwen-7B", heuristics::TaskClass::Fast);
        assert_eq!(a, b);
    }

    #[test]
    fn derive_profile_name_handles_empty_id() {
        let n = derive_profile_name("", heuristics::TaskClass::Fast);
        assert!(
            n.starts_with("model-")
                || n.chars()
                    .next()
                    .map(|c| c.is_ascii_alphanumeric())
                    .unwrap_or(false),
            "expected name to start with alphanumeric or 'model-', got: {n}"
        );
    }

    #[test]
    fn derive_profile_name_strips_garbage_chars() {
        let n = derive_profile_name("publisher/some@weird*name!", heuristics::TaskClass::Mid);
        assert_eq!(n, "someweirdname-mid");
    }

    #[test]
    fn dispatch_human_output_prints_a_hostile_reply_inert_and_json_unchanged() {
        let stdout = "--- final assistant message ---\nok\x1b]0;owned\x07\x1b[2J\x1b]52;c;aGk=\x07\u{9b}2J\u{202e}\n\tdone\n";
        let shown = dispatch_stdout_shown(false, stdout);
        assert!(!shown.chars().any(|c| (c.is_control() && c != '\n' && c != '\t') || c == '\u{202e}'), "{shown:?}");
        assert!(shown.starts_with("--- final assistant message ---\nok\\u{1b}]0;owned") && shown.ends_with("\n\tdone\n"), "{shown:?}");
        let plain = "--- final assistant message ---\ncafé 日本語 🇺🇸\n\tindented\n";
        assert_eq!(dispatch_stdout_shown(false, plain), plain);
        let envelope = r#"{"final_assistant":"\u001b]0;x"}"#;
        assert_eq!(dispatch_stdout_shown(true, envelope), envelope);
    }

    #[test]
    fn dispatch_stderr_prints_hostile_text_inert_and_plain_text_unchanged() {
        let inert = |t: &str| !t.chars().any(|c| (c.is_control() && c != '\n' && c != '\t') || c == '\u{202e}');
        let shown = dispatch_stderr_shown(&format!("engine: {}\nnext\n", "\x1b]0;owned\x07\x1b[2J\x1b]52;c;aGk=\x07\u{9b}2J\u{202e}"));
        assert!(inert(&shown), "{shown:?}");
        assert!(shown.ends_with("\nnext\n"), "{shown:?}");
        assert_eq!(dispatch_stderr_shown("warn: café\n\tdetail\n"), "warn: café\n\tdetail\n");
    }

    #[test]
    fn doctor_rows_print_hostile_text_inert_and_plain_text_unchanged() {
        let hostile = "\x1b]0;owned\x07\x1b[2J\x1b]52;c;aGk=\x07\u{9b}2J\u{202e}";
        let check = |text: &str| doctor::Check {
            name: format!("endpoint {text}"),
            status: doctor::Status::Warn,
            message: format!("replied {text}\nsecond line"),
            hint: Some(format!("try {text}")),
        };
        let mut report = doctor::DoctorReport { checks: vec![check(hostile)] };
        escape_doctor_text(&mut report);
        let c = &report.checks[0];
        for text in [&c.name, &c.message, c.hint.as_ref().unwrap()] {
            assert!(!text.chars().any(|ch| (ch.is_control() && ch != '\n') || ch == '\u{202e}'), "{text:?}");
        }
        let mut plain = doctor::DoctorReport { checks: vec![check("café 日本語 \\u{1b} already shown")] };
        escape_doctor_text(&mut plain);
        let c = &plain.checks[0];
        assert_eq!(c.message, "replied café 日本語 \\u{1b} already shown\nsecond line");
    }
}
