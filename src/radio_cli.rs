//! `darkmux radio`: execution wiring over `radio.rs`, through the two primitives `acp_panel` uses (an in-process ephemeral
//! run, or a `mission launch` child inheriting the tty so its sign-off gate applies). One routing call, at most one execution. Why: #1698.

use crate::radio::{self, CatalogEntry, RouteDecision};
use anyhow::{Context, Result};
use darkmux_types::user_files::escape_text_keeping_lines as shown;
use std::io::IsTerminal;

pub fn run(text: &str, dry_run: bool) -> Result<i32> {
    // Bad enum config refuses before the routing call. Why: #2947.
    darkmux_crew::user_files::preflight(darkmux_types::config_enum::Scope::Dispatch)
        .map_err(|e| anyhow::anyhow!("radio: {e}"))?;
    // Armed once, ahead of both possible dispatches, so a signal during either is caught. Why: #2463.
    crate::launch_guard::arm();
    let _reap_watchdog = crate::launch_guard::spawn_reap_watchdog();
    let catalog = match radio::compile_catalog() {
        Ok(catalog) => catalog,
        // One stale user-tier file blocks every launch, so nothing is
        // launchable: say why, and exit 1 (nothing was routed or run).
        Err(refusal) => {
            eprintln!("radio: no mission config can be launched right now.\n{refusal:#}");
            return Ok(1);
        }
    };
    if catalog.is_empty() {
        println!(
            "radio: no mission config is launchable: the merged registry (built-ins + \
             ~/.darkmux/mission-configs/) is empty."
        );
        return Ok(0);
    }

    // Through `route_and_record`, so wall 4's record is written once whatever the surface. Past the notice bound it
    // says what LM Studio reports (stderr, so stdout stays the answer), then keeps waiting to the ceiling. Why: #1698, #2917.
    let notice_after = radio::router_slow_notice_after();
    let decision = match radio::route_and_record_bounded(
        text.to_string(),
        catalog.clone(),
        radio::RadioSurface::Cli,
        radio::dispatch_router_call,
        notice_after,
    ) {
        radio::RouteWait::Done(decision) => decision,
        radio::RouteWait::Slow(pending) => {
            eprintln!("radio: {}", crate::radio_busy::router_wait_notice_live(notice_after));
            pending.recv().unwrap_or_else(|_| radio::routing_thread_ended_early())
        }
    };

    if let Some(report) = dry_run.then(|| dry_run_report(&decision)).flatten() {
        println!("{report}");
        return Ok(0);
    }
    match decision {
        // A refusal goes to the answering seat first; the bare reason and listing print only when that seat fails.
        // The CLI has no session, so it answers against an empty shelf. Why: #1698.
        RouteDecision::Refuse { .. } => {
            let shelf = crate::radio_answer::ArtifactShelf::default();
            let overrides = crate::radio_answer::AnswererOverrides::default();
            match crate::radio_answer::answer_live(text, &catalog, &shelf, &overrides, radio::RadioSurface::Cli) {
                Ok(crate::radio_answer::LiveAnswer::Answered(outcome)) => {
                    println!("{}", answer_line(&outcome.rendered));
                    Ok(0)
                }
                // Busy: say so at once instead of queueing to the ceiling. Exit 1, so a script can tell it from an answer. Why: #2917.
                Ok(crate::radio_answer::LiveAnswer::Busy(busy)) => {
                    println!("{}", answer_line(&busy.answering_seat_message()));
                    Ok(1)
                }
                // The model was reached for routing but not for answering: the
                // user got a degraded reply, and a script must be able to tell.
                Err(e) => Ok(crate::launch_guard::failure_exit_code(print_answer_failure(&answer_failure_output(&e, &catalog)))),
            }
        }
        // The routing seat never ran: the error once (it names its own fix) and a non-zero exit. Why: #2042.
        RouteDecision::Unavailable { error } => {
            eprintln!("{}", unreachable_text(&error));
            Ok(crate::launch_guard::failure_exit_code(1))
        }
        RouteDecision::Route { command, args } => {
            println!("{}", routing_line(&command));
            execute(&command, &args)
        }
    }
}

fn routing_line(command: &str) -> String {
    format!("radio: routing to `mission launch {command}`: from your text")
}

/// What would run, and nothing run. `None` when the router itself could not be reached.
fn dry_run_report(decision: &RouteDecision) -> Option<String> {
    match decision {
        RouteDecision::Refuse { .. } => {
            let seat = crate::radio_answer::answering_seat_provenance(&Default::default());
            Some(shown(&dry_run_answer_line(seat, darkmux_flow::presence::now_ms())))
        }
        RouteDecision::Unavailable { .. } => None,
        RouteDecision::Route { command, args } => {
            let with = if args.trim().is_empty() { "no arguments".to_string() } else { format!("args: {args:?}") };
            Some(format!("{}\nradio: --dry-run — would invoke `{command}` with {with}", routing_line(command)))
        }
    }
}

/// Names a fleet peer's seat too: the question would go there. Why: #3733.
fn dry_run_answer_line(seat: Result<crate::radio_answer::SeatProvenance, String>, now_ms: u64) -> String {
    let would = match seat {
        Ok(seat) => format!("would send it to the answering seat ({})", seat.describe(now_ms)),
        Err(why) => format!("would ask the answering seat, which does not resolve: {why}"),
    };
    format!("radio: --dry-run — your text names no mission config to launch; {would}")
}

struct AnswerFailureOutput {
    answer: String,
    diagnostic: Option<String>,
}

/// Exit 1: the question was not answered, and a script must be able to tell that from an answer.
fn print_answer_failure(out: &AnswerFailureOutput) -> i32 {
    if let Some(diagnostic) = &out.diagnostic {
        eprintln!("{diagnostic}");
    }
    println!("{}", out.answer);
    1
}

/// Never the router's reason. Both outputs carry text a model or endpoint wrote, so both are escaped
/// as [`answer_line`] escapes an answer. Why: #3123.
fn answer_failure_output(e: &anyhow::Error, catalog: &[CatalogEntry]) -> AnswerFailureOutput {
    match crate::radio_answer::seat_unavailable_notice(e) {
        Some(notice) => AnswerFailureOutput { answer: shown(&notice), diagnostic: None },
        // Not the router's reason: a routing model's free text, which called real commands invalid. Why: #3123.
        None => AnswerFailureOutput {
            answer: format!("radio: {UNCHECKED_ANSWER}\n{}", advertised_list_message(catalog)),
            diagnostic: Some(shown(&format!("radio: the answering seat failed ({e:#}); falling back to the plain refusal"))),
        },
    }
}

/// Escape sequences shown as text, so a reply cannot clear the screen, set the title or write the clipboard.
fn answer_line(rendered: &str) -> String {
    format!("radio: {}", shown(rendered))
}

/// The error can quote an endpoint's reply, so it is escaped as [`answer_line`] escapes.
fn unreachable_text(error: &str) -> String {
    format!("radio: could not reach a model.\n{}", shown(error))
}

fn command_failed_line(e: &anyhow::Error) -> String {
    format!("radio: command failed: {}", shown(&format!("{e:#}")))
}

/// Why: #3123.
pub(crate) const UNCHECKED_ANSWER: &str =
    "couldn't answer that with a reply it could check. `darkmux --help` lists every command.";

fn advertised_list_message(catalog: &[CatalogEntry]) -> String {
    let list =
        catalog.iter().map(|c| format!("`darkmux mission launch {}`", c.id)).collect::<Vec<_>>().join(", ");
    format!("Available commands: {list}.")
}

/// The model's pick is never the consent: the confirmed command is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Consent {
    Approved,
    Declined,
    /// No terminal, or EOF before an answer: nothing runs, and the exit is 1.
    Unanswered,
}

/// Each param quoted when it needs it, and always on one line.
pub(crate) fn launch_command_line(config_id: &str, params: &[String]) -> String {
    let mut line = format!("darkmux mission launch {config_id}");
    for param in params {
        line.push_str(" --param ");
        line.push_str(&shell_word(param));
    }
    line
}

fn shell_word(word: &str) -> String {
    let plain = !word.is_empty()
        && word.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':' | '=' | ',' | '@' | '+'));
    if plain {
        word.to_string()
    } else if word.contains(['\n', '\t']) {
        ansi_c_quoted(word)
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

/// `$'..'` keeps a multi-line value on one line, tells a newline from a typed `\n`, and still runs. Why: #4007.
fn ansi_c_quoted(word: &str) -> String {
    let escaped = word.replace('\\', "\\\\").replace('\'', "\\'").replace('\n', "\\n").replace('\t', "\\t");
    format!("$'{escaped}'")
}

/// Inputs made from the cwd that name files are temporary files gone once this process ends, so the
/// printed command is not runnable as is. `None` when no synthesized input is a file.
pub(crate) fn synthesized_inputs_advice(keys: &[&str]) -> Option<String> {
    let files: Vec<&str> = keys.iter().copied().filter(|k| crate::acp_panel::SYNTHESIZED_FILE_KEYS.contains(k)).collect();
    if files.is_empty() {
        return None;
    }
    let example = files.iter().map(|k| format!("`--param {k}=<path>`")).collect::<Vec<_>>().join(" and ");
    Some(format!(
        "The values for {} above name temporary files, removed when this exits, so the command does not run as printed later. \
         To launch it yourself, save the diff and a workspace spec for your checkout to files of your own and pass them as \
         {example}; `darkmux mission config show <config>` lists what each input takes.",
        files.join(", ")
    ))
}

/// `y`/`yes` is the only approval. An interrupt seen while waiting is never one: the SIGINT handler leaves the
/// read waiting, so a later `y` would launch a run already being torn down.
fn confirm_launch<R: std::io::BufRead, W: std::io::Write>(
    mut reader: R,
    mut writer: W,
    interactive: bool,
    command_line: &str,
    synthesized: &[&str],
) -> Consent {
    // The routing model chose the params: the strict escape shows escape sequences and direction marks as text.
    let shown_line = darkmux_types::user_files::escape_text_strict(command_line);
    let _ = writeln!(writer, "radio: chose this command from your text:\n\n    {shown_line}\n");
    if !interactive {
        let _ = writeln!(
            writer,
            "radio: not run: there is no interactive terminal to confirm on. Run the command above yourself to launch it."
        );
        if let Some(advice) = synthesized_inputs_advice(synthesized) {
            let _ = writeln!(writer, "radio: {advice}");
        }
        return Consent::Unanswered;
    }
    // A Ctrl-C that landed while the launch was being prepared is honored
    // here, before a prompt nobody is going to answer.
    if darkmux_types::interrupt::is_set() {
        let _ = writeln!(writer, "radio: not run: interrupted.");
        return Consent::Unanswered;
    }
    let _ = write!(writer, "Run it? [y/N] ");
    let _ = writer.flush();
    let mut line = String::new();
    let read = reader.read_line(&mut line);
    if darkmux_types::interrupt::is_set() {
        let _ = writeln!(writer, "\nradio: not run: interrupted.");
        return Consent::Unanswered;
    }
    match read {
        Ok(0) | Err(_) => {
            let _ = writeln!(writer, "\nradio: not run: no answer was read.");
            Consent::Unanswered
        }
        Ok(_) if matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") => Consent::Approved,
        Ok(_) => {
            let _ = writeln!(writer, "radio: not run.");
            Consent::Declined
        }
    }
}

fn confirm_on_terminal(command_line: &str, synthesized: &[&str]) -> Consent {
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    confirm_launch(std::io::BufReader::new(crate::crew::gate::InterruptibleStdin), std::io::stdout(), interactive, command_line, synthesized)
}

fn exit_for_unapproved(consent: Consent) -> Option<i32> {
    match consent {
        Consent::Approved => None,
        Consent::Declined => Some(0),
        Consent::Unanswered => Some(1),
    }
}

/// The same planning as the panel's `/mission launch`, so the two surfaces cannot drift. Inputs are prepared
/// before asking, so the user confirms every param that will run: the router's pick is never the consent.
fn execute(command: &str, args: &str) -> Result<i32> {
    let plan = crate::acp_panel::plan_launch(command, args).with_context(|| format!("radio: routed command `{command}`"))?;
    let cwd = std::env::current_dir().context("resolving current directory")?;
    let prepared = match plan.prepare(&cwd)? {
        crate::acp_panel::Prepared::Ready(prepared) => prepared,
        crate::acp_panel::Prepared::Nothing(msg) => {
            println!("radio: {msg}");
            return Ok(0);
        }
    };
    if let Some(note) = &prepared.note {
        println!("radio: {note}");
    }
    let command_line = launch_command_line(&plan.config_id, &prepared.params);
    if let Some(code) = exit_for_unapproved(confirm_on_terminal(&command_line, &prepared.synthesized_keys())) {
        return Ok(code);
    }
    match plan.route {
        crate::acp_panel::LaunchRoute::Ephemeral => run_ephemeral_and_report(&plan.config, &prepared.params),
        crate::acp_panel::LaunchRoute::Launch => spawn_mission_launch(&plan.config_id, &prepared.params),
    }
}

/// Exits on `outcome.success`: a run whose side branch errored fails even when its terminal step completed. Why: #1698.
fn run_ephemeral_and_report(config: &crate::crew::mission_config::MissionConfig, params: &[String]) -> Result<i32> {
    let cwd = std::env::current_dir().context("resolving current directory")?;
    let mut gate = cli_gate_handler();
    match crate::acp_panel::run_ephemeral(config, params, &cwd, Some(&mut *gate)) {
        Ok(outcome) => {
            println!("{}", shown(&outcome.text));
            if outcome.success { Ok(0) } else { Ok(1) }
        }
        Err(e) => {
            eprintln!("{}", command_failed_line(&e));
            Ok(1)
        }
    }
}

/// Inherits this process's stdio, so the child's tty sign-off gate sees the real terminal. The caller holds the
/// prepared launch (and its synthesized-input tempdir) until this returns.
fn spawn_mission_launch(config_id: &str, params: &[String]) -> Result<i32> {
    let exe = std::env::current_exe().context("resolving darkmux's own executable path")?;
    let mut cmd = std::process::Command::new(&exe);
    cmd.args(["mission", "launch", config_id]);
    for param in params {
        cmd.args(["--param", param]);
    }
    println!("radio: launching `{config_id}` …");
    // Polled, not `status()`: the child is not in `child_registry` (the reaper would race its finalize guard), and
    // `Child::wait` retries EINTR, so a targeted kill would hang radio. No hard exit, so destructors run. Why: #2463, #2477.
    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawning `darkmux mission launch {config_id}`"))?;
    loop {
        if let Some(status) = child.try_wait().context("waiting on `darkmux mission launch`")? {
            return Ok(status.code().unwrap_or(1));
        }
        if darkmux_types::interrupt::is_set() {
            return forward_signal_and_wait(&mut child);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// An announce point, not a kill budget: the child's finalize is bound by `fsync` latency, which no fixed number
/// bounds. Why: #2477.
const FORWARD_SIGNAL_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// Signal, then wait, then exit: exiting at once would race the child's finalize. The child is unreaped, so its pid
/// cannot be recycled. Past the grace it is not killed; the operator is told its pid. Why: #2477.
fn forward_signal_and_wait(child: &mut std::process::Child) -> Result<i32> {
    let pid = child.id();
    // `ESRCH` on an already-exited child is not news; any other send failure is, since the operator cannot tell
    // whether the mission finalized.
    if let Err(e) = darkmux_types::child_registry::kill_pid(pid, darkmux_types::child_registry::SIGTERM) {
        if e.raw_os_error() != Some(darkmux_types::child_registry::ESRCH) {
            eprintln!("radio: could not forward the interrupt to `mission launch` (pid {pid}): {e}");
        }
    }

    let deadline = std::time::Instant::now() + FORWARD_SIGNAL_GRACE;
    loop {
        if let Some(status) = child
            .try_wait()
            .context("waiting on `darkmux mission launch` after forwarding its signal")?
        {
            return Ok(status.code().unwrap_or(130));
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    eprintln!(
        "radio: the launched `mission launch` (pid {pid}) was asked to stop but is still \
         finishing after {}s — radio is exiting now and will stop watching it. It should \
         finalize on its own shortly; if it does not, `darkmux mission status` shows whether \
         the mission is still `active` and `darkmux mission abort <id>` closes it.",
        FORWARD_SIGNAL_GRACE.as_secs()
    );
    Ok(130)
}

/// Mirrors `mission_launch.rs`'s private gate-handler selection; the two handlers themselves are shared. Why: #1684.
fn cli_gate_handler() -> Box<crate::crew::gate::GateHandler<'static>> {
    if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        Box::new(crate::crew::gate::tty_prompt_handler())
    } else {
        Box::new(crate::crew::gate::refusal_handler())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> Vec<CatalogEntry> {
        vec![CatalogEntry { id: "pr-list".into(), description: "list PRs".into(), hint: None, accepts_args: true }]
    }

    #[test]
    fn an_unavailable_seat_prints_only_the_seat_failure() {
        let seat = anyhow::Error::new(crate::fleet::SubmitRefused {
            code: crate::fleet::RefusalCode::NotListed,
            reason: "studio does not accept work from laptop".into(),
        })
        .context("the answering seat `host@studio`");
        let err = crate::radio_answer::answer("what is a profile?", &catalog(), &crate::radio_answer::ArtifactShelf::default(), None, crate::radio_answer::GroundingScope::Full, radio::RadioSurface::Cli, &mut |_: &str, _| Err(anyhow::anyhow!("{seat:#}")))
            .unwrap_err();
        let out = answer_failure_output(&err, &catalog());
        assert!(out.answer.contains("the answering seat was unavailable"), "{}", out.answer);
        assert!(out.answer.contains("studio does not accept work from laptop"), "{}", out.answer);
        assert!(!out.answer.contains("does not define") && !out.answer.contains("mission launch"), "{}", out.answer);
        assert_eq!(out.diagnostic, None);
    }

    #[test]
    fn any_other_failure_keeps_the_plain_refusal() {
        let out = answer_failure_output(&anyhow::anyhow!("the reply named a command that cannot be run"), &catalog());
        assert!(out.answer.contains("`darkmux mission launch pr-list`"), "{}", out.answer);
        assert!(out.answer.contains("`darkmux --help`"), "points at the whole CLI: {}", out.answer);
        assert!(out.diagnostic.is_some());
    }

    /// Why: #3710.
    #[test]
    fn a_failed_answer_exits_1() {
        let out = AnswerFailureOutput { answer: "no answer".into(), diagnostic: None };
        assert_eq!(print_answer_failure(&out), 1);
    }

    fn signaled_child(script: &str) -> Result<i32> {
        use std::io::BufRead;
        let mut child = std::process::Command::new("/bin/sh").args(["-c", script]).stdout(std::process::Stdio::piped()).spawn()?;
        let mut ready = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap()).read_line(&mut ready)?;
        assert_eq!(ready, "ready\n");
        let exit = forward_signal_and_wait(&mut child);
        let _ = child.kill();
        let _ = child.wait();
        exit
    }

    /// The child gets time to end by itself, and its exit is radio's. Why: #2477, #3710.
    #[test]
    fn a_forwarded_signal_waits_for_the_child_and_takes_its_exit() {
        let finalizes = "trap 'sleep 0.3; exit 7' TERM; echo ready; while :; do sleep 0.05; done";
        assert_eq!(signaled_child(finalizes).unwrap(), 7);
        let dies = "echo ready; exec sleep 30";
        assert_eq!(signaled_child(dies).unwrap(), 130, "ended by the signal itself");
    }

    /// Why: #3123.
    #[test]
    fn the_fallback_does_not_repeat_the_routers_claims_as_fact() {
        let out = answer_failure_output(&anyhow::anyhow!("the reply named a command that cannot be run"), &catalog());
        assert!(out.answer.contains(UNCHECKED_ANSWER), "{}", out.answer);
        assert!(!out.answer.contains("not a valid command"), "{}", out.answer);
    }

    /// Production half only, so a needle spelled out in a test cannot satisfy it. Why: #1861.
    fn production_source() -> &'static str {
        let src = include_str!("radio_cli.rs");
        let cut = src.find("#[cfg(test)]").expect("this file has a test module");
        &src[..cut]
    }

    /// Why: #1861.
    #[test]
    fn the_cli_entry_point_answers_on_the_cli_surface() {
        let src = production_source();
        assert!(
            src.contains("answer_live(text, &catalog, &shelf, &overrides, radio::RadioSurface::Cli)"),
            "the CLI answering call must pass the CLI surface"
        );
        assert!(
            !src.contains("RadioSurface::Panel"),
            "nothing in `darkmux radio`'s own path may claim the panel surface"
        );
    }

    // `run()` has no injection seam for the routing call, so the dry-run decision is tested at function level. Why: #1698.
    #[test]
    fn dry_run_decision_never_reaches_execution() {
        let catalog = vec![radio::CatalogEntry {
            id: "review".to_string(),
            description: "Run the review pipeline.".to_string(),
            hint: None,
            accepts_args: true,
        }];
        let mut call = |_msg: &str| -> Result<String> { Ok("```json\n{\"command\": \"review\", \"args\": \"42\"}\n```".to_string()) };
        let decision = radio::route("review this", &catalog, &mut call);
        assert_eq!(
            decision,
            radio::RouteDecision::Route { command: "review".to_string(), args: "42".to_string() }
        );
    }


    #[test]
    fn a_dry_run_reports_the_route_and_leaves_an_unreachable_router_to_the_error() {
        let route = |args: &str| dry_run_report(&RouteDecision::Route { command: "review".into(), args: args.into() }).unwrap();
        assert_eq!(route(" "), "radio: routing to `mission launch review`: from your text\nradio: --dry-run — would invoke `review` with no arguments");
        assert!(route("--pr 7").ends_with("would invoke `review` with args: \"--pr 7\""));
        assert!(dry_run_report(&RouteDecision::Unavailable { error: "no model".into() }).is_none());
    }

    /// Why: #3733.
    #[test]
    fn a_dry_run_names_an_answering_seat_that_does_not_resolve() {
        let line = dry_run_answer_line(Err("no profile `deep`".into()), 0);
        assert!(line.contains("does not resolve: no profile `deep`"), "{line}");
    }

    struct NoRead;
    impl std::io::Read for NoRead {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            panic!("a non-interactive confirm must not read");
        }
    }

    fn ask(input: &str, interactive: bool) -> (Consent, String) {
        let mut out = Vec::new();
        let consent = confirm_launch(input.as_bytes(), &mut out, interactive, "darkmux mission launch review", &[]);
        (consent, String::from_utf8(out).unwrap())
    }

    #[test]
    fn a_yes_answer_approves_and_the_command_was_shown_first() {
        for yes in ["y\n", "Y\n", "yes\n", "  YES \n"] {
            let (consent, out) = ask(yes, true);
            assert_eq!(consent, Consent::Approved, "{yes:?}");
            assert!(out.contains("darkmux mission launch review") && out.contains("[y/N]"), "{out}");
        }
    }

    #[test]
    fn anything_but_yes_declines() {
        for no in ["n\n", "\n", "no\n", "maybe\n", "yep\n"] {
            assert_eq!(ask(no, true).0, Consent::Declined, "{no:?}");
        }
    }

    #[test]
    fn eof_is_never_consent() {
        let (consent, out) = ask("", true);
        assert_eq!(consent, Consent::Unanswered);
        assert!(out.contains("not run"), "{out}");
    }

    #[test]
    fn without_a_terminal_the_command_is_printed_and_nothing_is_read() {
        let mut out = Vec::new();
        let consent = confirm_launch(std::io::BufReader::new(NoRead), &mut out, false, "darkmux mission launch review", &[]);
        let out = String::from_utf8(out).unwrap();
        assert_eq!(consent, Consent::Unanswered);
        assert!(out.contains("darkmux mission launch review") && out.contains("not run") && out.contains("no interactive terminal"), "{out}");
    }

    /// Delivers the interrupt while the prompt waits, then a `y`: the handler sets the flag and the read resumes.
    struct InterruptedThenYes;
    impl std::io::Read for InterruptedThenYes {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            darkmux_types::interrupt::simulate_sigint_for_test();
            buf[..2].copy_from_slice(b"y\n");
            Ok(2)
        }
    }

    #[test]
    #[serial_test::serial]
    fn an_interrupt_during_the_prompt_is_never_consent_even_if_a_yes_follows() {
        // Why: #3100. It raises the process-wide interrupt flag.
        darkmux_types::run_in_own_process!();
        darkmux_types::interrupt::reset_for_test();
        let mut out = Vec::new();
        let consent =
            confirm_launch(std::io::BufReader::new(InterruptedThenYes), &mut out, true, "darkmux mission launch review", &[]);
        darkmux_types::interrupt::reset_for_test();
        assert_eq!(consent, Consent::Unanswered);
        assert!(String::from_utf8(out).unwrap().contains("interrupted"));
    }

    #[test]
    fn a_non_interactive_confirm_of_synthesized_inputs_says_how_to_run_it_yourself() {
        let mut out = Vec::new();
        let line = "darkmux mission launch review --param diff_file=/tmp/x/review.diff";
        let consent = confirm_launch(std::io::BufReader::new(NoRead), &mut out, false, line, &["diff_file", "workspace"]);
        let out = String::from_utf8(out).unwrap();
        assert_eq!(consent, Consent::Unanswered);
        assert!(out.contains("--param diff_file=/tmp/x/review.diff"), "the real param is shown: {out}");
        assert!(out.contains("diff_file, workspace") && out.contains("temporary files"), "{out}");
        assert!(out.contains("--param diff_file=<path>"), "{out}");
        // The inverse: nothing synthesized, nothing qualified.
        let mut plain = Vec::new();
        confirm_launch(std::io::BufReader::new(NoRead), &mut plain, false, line, &[]);
        assert!(!String::from_utf8(plain).unwrap().contains("temporary"));
    }

    #[test]
    fn the_advice_names_only_the_file_inputs_and_points_at_the_config_listing() {
        let advice = synthesized_inputs_advice(&["diff_file", "workspace", "head_sha"]).expect("advice");
        assert!(advice.contains("diff_file, workspace") && !advice.contains("head_sha"), "{advice}");
        assert!(advice.contains("darkmux mission config show <config>"), "{advice}");
        assert!(!advice.contains("mission show"), "{advice}");
        // The inverse: a commit hash alone names no temporary file.
        assert_eq!(synthesized_inputs_advice(&["head_sha"]), None);
        assert_eq!(synthesized_inputs_advice(&[]), None);
    }

    #[test]
    #[serial_test::serial]
    fn an_interrupt_already_seen_before_the_prompt_ends_it_without_asking_or_reading() {
        // Why: #3100. It raises the process-wide interrupt flag.
        darkmux_types::run_in_own_process!();
        darkmux_types::interrupt::reset_for_test();
        darkmux_types::interrupt::simulate_sigint_for_test();
        let mut out = Vec::new();
        let consent = confirm_launch(std::io::BufReader::new(NoRead), &mut out, true, "darkmux mission launch review", &[]);
        darkmux_types::interrupt::reset_for_test();
        let out = String::from_utf8(out).unwrap();
        assert_eq!(consent, Consent::Unanswered);
        assert!(out.contains("interrupted") && !out.contains("[y/N]"), "{out}");
    }

    #[test]
    fn only_an_approval_lets_the_launch_proceed_and_the_exits_differ() {
        assert_eq!(exit_for_unapproved(Consent::Approved), None);
        assert_eq!(exit_for_unapproved(Consent::Declined), Some(0));
        assert_eq!(exit_for_unapproved(Consent::Unanswered), Some(1));
    }

    #[test]
    fn the_printed_command_quotes_params_the_way_a_shell_needs() {
        let params = vec!["rules=a,b".to_string(), "args=fix the bug".to_string(), "t=it's".to_string()];
        assert_eq!(
            launch_command_line("review", &params),
            "darkmux mission launch review --param rules=a,b --param 'args=fix the bug' --param 't=it'\\''s'"
        );
    }

    /// `$'..'` is what a shell reads back as the same value, and a typed backslash-n differs from a newline in it.
    #[test]
    fn a_multi_line_value_is_printed_on_one_line_a_shell_reads_back() {
        let line = launch_command_line("coder-phase", &["task=it's a\n\t--param role=x \\n".to_string()]);
        assert_eq!(line, r"darkmux mission launch coder-phase --param $'task=it\'s a\n\t--param role=x \\n'");
        let mut out = Vec::new();
        confirm_launch(std::io::BufReader::new(NoRead), &mut out, false, &line, &[]);
        assert!(String::from_utf8(out).unwrap().contains(&format!("\n\n    {line}\n\n")));
    }

    #[test]
    fn advertised_list_message_lists_every_catalog_entry() {
        // An empty catalog never reaches this function: `run()` short-circuits before `route`.
        let catalog = vec![
            radio::CatalogEntry { id: "review".to_string(), description: "d".to_string(), hint: None, accepts_args: true },
            radio::CatalogEntry { id: "pr-list".to_string(), description: "d2".to_string(), hint: None, accepts_args: true },
        ];
        let msg = advertised_list_message(&catalog);
        assert!(msg.contains("`darkmux mission launch review`"), "{msg}");
        assert!(msg.contains("`darkmux mission launch pr-list`"), "{msg}");
    }


    /// What an answering or routing model can put in its reply.
    const HOSTILE: &str = "\x1b]0;owned\x07\x1b[2J\x1b]52;c;aGk=\x07\u{9b}2J\u{202e}";

    fn inert(text: &str) -> bool {
        !text.chars().any(|c| (c.is_control() && c != '\n' && c != '\t') || c == '\u{202e}')
    }

    #[test]
    fn a_hostile_answer_prints_inert_and_a_plain_one_unchanged() {
        let line = answer_line(&format!("Run `darkmux doctor`.{HOSTILE}\nsecond line"));
        assert!(inert(&line), "{line:?}");
        assert!(line.starts_with("radio: Run `darkmux doctor`.\\u{1b}]0;owned") && line.ends_with("\nsecond line"), "{line:?}");
        let plain = "Run `darkmux doctor`: café 日本語 🇺🇸\n\tindented";
        assert_eq!(answer_line(plain), format!("radio: {plain}"));
    }

    #[test]
    fn a_hostile_answering_failure_prints_inert() {
        let e = anyhow::anyhow!("endpoint said {HOSTILE}");
        let out = answer_failure_output(&e, &[]);
        assert!(inert(&out.answer), "{:?}", out.answer);
        assert!(inert(out.diagnostic.as_deref().unwrap_or_default()), "{:?}", out.diagnostic);
    }

    #[test]
    fn a_routed_command_with_a_hostile_param_is_confirmed_inert() {
        let line = launch_command_line("review", &[format!("pr={HOSTILE}")]);
        let mut out = Vec::new();
        confirm_launch(std::io::BufReader::new(NoRead), &mut out, false, &line, &[]);
        let out = String::from_utf8(out).unwrap();
        assert!(inert(&out), "{out:?}");
    }

    #[test]
    fn the_busy_unreachable_and_ephemeral_lines_print_hostile_text_inert() {
        assert!(inert(&answer_line(&format!("seat busy: {HOSTILE}"))));
        let unreachable = unreachable_text(&format!("endpoint said {HOSTILE}\nretry"));
        assert!(inert(&unreachable) && unreachable.ends_with("\nretry"), "{unreachable:?}");
        assert!(inert(&shown(&format!("step output {HOSTILE}\n\tdone"))));
        let failed = command_failed_line(&anyhow::anyhow!("boom {HOSTILE}"));
        assert!(inert(&failed), "{failed:?}");
        assert_eq!(unreachable_text("no model loaded"), "radio: could not reach a model.\nno model loaded");
        assert_eq!(command_failed_line(&anyhow::anyhow!("café")), "radio: command failed: café");
    }

    /// `budget=<RLM>5 / 500<RLM>` would otherwise display as `budget=500 / 5` while argv runs the stored order.
    #[test]
    fn the_confirmed_command_shows_direction_marks_and_joiners_as_text() {
        let line = launch_command_line("review", &["budget=\u{200f}5 / 500\u{200f}".into(), "ids=\u{61c}17, 42\u{61c}".into(), "a\u{200d}b".into()]);
        let mut out = Vec::new();
        confirm_launch(std::io::BufReader::new(NoRead), &mut out, false, &line, &[]);
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("'budget=\\u{200f}5 / 500\\u{200f}'"), "{out}");
        assert!(out.contains("'ids=\\u{61c}17, 42\\u{61c}'"), "{out}");
        assert!(out.contains("'a\\u{200d}b'"), "{out}");
    }
}
