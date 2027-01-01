//! `darkmux run list`: the CLI twin of `GET /runs`, over the same `darkmux_serve::build_runs` union;
//! this module only selects and renders, and `--json` is never paginated. Why: #1905, #2902.

use anyhow::Result;
use serde::Serialize;
use darkmux_serve::usage_sum::{UsageBreakdown, UsageGroup, UsageSplit};
use darkmux_serve::{AbandonReason, Run, RunKind, RunStatus};
use darkmux_types::style;
use darkmux_types::user_files::escape_text as shown;

use crate::cli::RunKindArg;

pub(crate) fn run(
    kind: RunKindArg,
    limit: usize,
    all: bool,
    json: bool,
    usage: bool,
    since: Option<&str>,
) -> Result<i32> {
    let flows_dir = darkmux_types::config_access::flows_dir();
    let lab_dir = darkmux_types::config_access::lab_dir();
    let since_secs = match since {
        Some(spec) => Some(
            darkmux_serve::usage_sum::parse_since(spec, now_unix()).map_err(|e| anyhow::anyhow!(e))?,
        ),
        None => None,
    };
    // The same three inputs `runs_handler` assembles for `GET /runs`. Why: #1905.
    let fleet = darkmux_serve::fleet_records_for_runs();
    let mut built = darkmux_serve::build_runs_with_usage(&flows_dir, Some(&lab_dir), &fleet.records, since_secs);
    overlay_not_reporting(&mut built.runs, || {
        let view = darkmux_serve::fleet_view::fetch_local_daemon_view_within(&darkmux_types::config_access::serve_client_addr(), darkmux_serve::fleet_view::LOCAL_VIEW_COLD_WAIT)?;
        Some((view, darkmux_serve::live_session_ids()))
    });
    let mut filtered = filter_since(filter_by_kind(built.runs, kind), since_secs);
    let mut report = usage.then(|| UsageReport {
        since: built.since.clone(),
        default_window: built.default_window,
        breakdown: built.usage,
    });
    if darkmux_types::panel_audience::remote() {
        withhold_addresses(&mut filtered, report.as_mut());
    }

    let since_label = since.map(|_| built.since.as_str());
    if json {
        let payload = json_payload(&filtered, kind, &fleet.state, since_label, report.as_ref());
        crate::cli_json::emit(&payload)?;
        return Ok(0);
    }

    let rows = select_rows(filtered, limit, all);
    render_text(&rows, kind, &fleet.state, since_label);
    if let Some(report) = &report {
        println!();
        for line in usage_lines(report, style::terminal_width()) {
            println!("{line}");
        }
    }
    Ok(0)
}

/// Every field known to be an address is withheld whatever its value: a peer's records name
/// endpoints this machine's configuration does not. Why: #3157.
fn withhold_addresses(rows: &mut [Run], report: Option<&mut UsageReport>) {
    use darkmux_types::panel_audience::WITHHELD;
    for route in rows.iter_mut().filter_map(|r| r.route.as_mut()) {
        *route = WITHHELD.to_string();
    }
    for endpoint in report.into_iter().flat_map(|r| r.breakdown.groups.iter_mut()).filter_map(|g| g.endpoint.as_mut()) {
        *endpoint = WITHHELD.to_string();
    }
}

/// A running row always passes, however long ago it wrote a record. Why: #2902, #3762.
fn filter_since(rows: Vec<Run>, since: Option<u64>) -> Vec<Run> {
    match since {
        Some(bound) => rows.into_iter().filter(|r| r.status == RunStatus::Running || run_activity(r) >= bound).collect(),
        None => rows,
    }
}

/// Empty is never silent; `Off` is silent by design: a standalone install has no fleet substrate. Why: #1905.
fn fleet_warning(state: &darkmux_serve::source_state::SourceState) -> Option<String> {
    use darkmux_serve::source_state::SourceState;
    match state {
        SourceState::Ok | SourceState::Off => None,
        SourceState::Stale { age_ms, .. } => Some(format!(
            "fleet: could not reach the shared stream; showing a snapshot {} old: runs on other machines may be missing or out of date",
            format_span(age_ms / 1_000)
        )),
        SourceState::Unavailable { .. } => Some(
            "fleet: could not reach the shared stream and nothing was cached: runs on other machines are missing from this list".to_string(),
        ),
    }
}

fn filter_by_kind(rows: Vec<Run>, kind: RunKindArg) -> Vec<Run> {
    match kind {
        RunKindArg::All => rows,
        RunKindArg::Mission => rows.into_iter().filter(|r| r.kind == RunKind::Mission).collect(),
        RunKindArg::Dispatch => rows.into_iter().filter(|r| r.kind == RunKind::Dispatch).collect(),
        RunKindArg::Lab => rows.into_iter().filter(|r| r.kind == RunKind::Lab).collect(),
    }
}

/// For the `--since` bound only; ordering is by `Run::receive_key`. Why: #3066.
fn run_activity(r: &Run) -> u64 {
    r.updated_ts.or(r.completed_ts).or(r.started_ts).unwrap_or(0)
}

struct Selection {
    rows: Vec<Run>,
    shown_terminal: usize,
    total_terminal: usize,
}

/// `limit` is the total row count, but running rows are never truncated: a cap must never hide
/// live work. `limit == 0` is unlimited, as in `mission status`. Why: #1905.
fn select_rows(mut rows: Vec<Run>, limit: usize, all: bool) -> Selection {
    rows.sort_by_key(|r| std::cmp::Reverse(r.receive_key));
    let (running, terminal): (Vec<Run>, Vec<Run>) =
        rows.into_iter().partition(|r| r.status == RunStatus::Running);
    let total_terminal = terminal.len();
    let unlimited = all || limit == 0;
    let terminal_budget = limit.saturating_sub(running.len());
    let terminal_shown: Vec<Run> =
        if unlimited { terminal } else { terminal.into_iter().take(terminal_budget).collect() };
    let shown_terminal = terminal_shown.len();
    let mut out = running;
    out.extend(terminal_shown);
    Selection { rows: out, shown_terminal, total_terminal }
}

/// Counts are over the whole union, so the footer agrees with the table above it. Why: #1876, #1891.
fn footer(sel: &Selection, width: Option<usize>) -> Option<String> {
    if sel.shown_terminal >= sel.total_terminal {
        return None;
    }
    let shown = sel.rows.len();
    let hidden = sel.total_terminal - sel.shown_terminal;
    let total = shown + hidden;
    let full = format!("showing {shown} of {total} runs ({hidden} more not shown: `--all` for every run)");
    match width {
        Some(w) if full.chars().count() > w => {
            Some(format!("showing {shown} of {total} runs · `--all` for every run"))
        }
        _ => Some(full),
    }
}

pub(crate) fn kind_label(kind: RunKind) -> &'static str {
    match kind {
        RunKind::Mission => "mission",
        RunKind::Dispatch => "dispatch",
        RunKind::Lab => "lab",
    }
}

fn kind_arg_label(kind: RunKindArg) -> &'static str {
    match kind {
        RunKindArg::All => "all",
        RunKindArg::Mission => "mission",
        RunKindArg::Dispatch => "dispatch",
        RunKindArg::Lab => "lab",
    }
}


fn running_on_another_machine(r: &Run) -> bool {
    if r.status != RunStatus::Running {
        return false;
    }
    match (&r.machine_uid, darkmux_hardware::machine_uid()) {
        (Some(uid), Some(mine)) => !uid.eq_ignore_ascii_case(mine),
        // A machine whose own name is unknown cannot rule a row out. Why: #3066.
        _ => match (&r.machine, darkmux_types::config_access::machine_id()) {
            (Some(name), Some(mine)) => !name.eq_ignore_ascii_case(&mine),
            (Some(_), None) => true,
            (None, _) => false,
        },
    }
}

/// The daemon's overlay (`darkmux_serve::apply_not_reporting`): it gathers only for a running row
/// on another machine, bounded, and a failed gather marks nothing. Why: #3066.
fn overlay_not_reporting(
    rows: &mut [Run],
    gather: impl FnOnce() -> Option<(darkmux_serve::fleet_view::FleetView, Option<std::collections::HashSet<String>>)>,
) {
    if !rows.iter().any(running_on_another_machine) {
        return;
    }
    if let Some((view, live)) = gather() {
        darkmux_serve::apply_not_reporting(rows, Some(&view), live.as_ref());
    }
}

/// The viewer's word too (`ui/src/lib/runStatusWord.ts`), pinned by `tests/fixtures/run-status-words.json`. Why: #3066.
pub(crate) fn status_label(r: &Run) -> &'static str {
    match r.status {
        RunStatus::Running if r.not_reporting => "not reporting",
        RunStatus::Abandoned if r.abandoned_reason == Some(AbandonReason::Aborted) => "aborted",
        RunStatus::Abandoned => "no ending",
        status => status.as_str(),
    }
}

fn now_unix() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn relative_age(now: u64, then: u64) -> String {
    let secs = now.saturating_sub(then);
    match secs {
        0..=59 => "now".to_string(),
        60..=3_599 => format!("{}m", secs / 60),
        3_600..=86_399 => format!("{}h", secs / 3_600),
        86_400..=2_591_999 => format!("{}d", secs / 86_400),
        _ => format!("{}w", secs / 604_800),
    }
}

/// Compact like the viewer's `fmtC`; `-` when nothing was measured. From 999,995 the millions arm
/// takes over, since two decimals of thousands would read `1000.00k`. Why: #2902.
fn tokens_cell(tokens: Option<u64>) -> String {
    let Some(n) = tokens else {
        return "-".to_string();
    };
    if n >= 10_000_000 {
        format!("{:.0}M", n as f64 / 1e6)
    } else if n >= 999_995 {
        format!("{:.1}M", n as f64 / 1e6)
    } else if n >= 1000 {
        format!("{:.2}k", n as f64 / 1000.0)
    } else {
        n.to_string()
    }
}

pub(crate) fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, chunk) in digits.as_bytes().rchunks(3).rev().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(std::str::from_utf8(chunk).expect("ascii digits"));
    }
    out
}

fn started_cell(now: u64, r: &Run) -> String {
    match r.started_ts {
        Some(ts) => format!("{} ago", relative_age(now, ts)),
        None => "-".to_string(),
    }
}

fn format_span(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3_599 => format!("{}m", secs / 60),
        3_600..=86_399 => format!("{}h", secs / 3_600),
        _ => format!("{}d", secs / 86_400),
    }
}

fn duration_cell(now: u64, r: &Run) -> String {
    let Some(started) = r.started_ts else {
        return "-".to_string();
    };
    if r.status == RunStatus::Running {
        // The trailing `+` reads as "at least this long", not a finished duration. Why: #1905.
        return format!("{}+", format_span(now.saturating_sub(started)));
    }
    match r.completed_ts {
        Some(end) => format_span(end.saturating_sub(started)),
        None => "-".to_string(),
    }
}

/// Elides the middle: machine-minted ids carry their discriminating suffix at the end. Why: #1905.
fn ellipsize(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max || max == 0 {
        return s.to_string();
    }
    if max == 1 {
        return "…".to_string();
    }
    let keep = max - 1;
    let head = keep.div_ceil(2);
    let tail = keep - head;
    let chars: Vec<char> = s.chars().collect();
    let front: String = chars[..head].iter().collect();
    let back: String = chars[n - tail..].iter().collect();
    format!("{front}…{back}")
}

/// Escaped, cut at a middle `…` and padded to `cols` display columns, so a wide character cannot
/// push later columns out of line. Why: #3641.
pub(crate) fn cell(s: &str, cols: usize) -> String {
    let fitted = darkmux_flow::hooks::bounded_for_display(&shown(s), cols);
    let pad = cols.saturating_sub(darkmux_flow::hooks::display_columns(&fitted));
    format!("{fitted}{}", " ".repeat(pad))
}

pub(crate) fn cell_width(s: &str) -> usize {
    darkmux_flow::hooks::display_columns(&shown(s))
}

/// The Rust twin of `ui/src/lib/format.ts::shortModel`: the prefix is bookkeeping, and its 8 columns
/// can drop a row's whole subtitle. Why: #1905.
fn short_model(model: &str) -> &str {
    darkmux_gestalt::bare_model_key(model)
}

/// For when the MACHINE column has been shed. Why: #1929.
fn subtitle_with_machine(r: &Run) -> String {
    let mut bits = subtitle_bits(r);
    bits.extend(r.machine.as_deref().map(shown));
    bits.extend(relay_text(r));
    bits.join(" · ")
}

/// The same words as `ui/src/lib/relayWords.ts`. Why: #3066.
fn relay_text(r: &Run) -> Option<String> {
    r.relay.as_ref().map(|relay| format!("from {}", shown(&relay.asked_on_machine)))
}

/// The same fields, join and order as `ui/src/lenses/runs/format.ts::runSubtitle`; machine is its
/// own column. Why: #1929.
fn subtitle_for(r: &Run) -> String {
    let mut bits = subtitle_bits(r);
    bits.extend(relay_text(r));
    bits.join(" · ")
}

/// Every bit is escaped: a run row can come from a peer through the hub. Why: #3641.
fn subtitle_bits(r: &Run) -> Vec<String> {
    let mut bits: Vec<String> = Vec::new();
    if let Some(workload) = &r.workload {
        bits.push(shown(workload));
    }
    if let Some(verify) = verify_label(r) {
        bits.push(verify.to_string());
    }
    if let Some(role) = &r.role {
        bits.push(shown(role));
    }
    if let Some(model) = &r.model {
        bits.push(shown(short_model(model)));
    }
    if let Some(route) = &r.route {
        bits.push(format!("via {}", shown(route)));
    }
    bits
}

/// Three states: the workload's own tests are a different fact from how the dispatch ended. Why: #2494.
fn verify_label(r: &Run) -> Option<&'static str> {
    match (r.kind, r.verify_passed, r.workload.is_some()) {
        (RunKind::Lab, Some(true), _) => Some("verify pass"),
        (RunKind::Lab, Some(false), _) => Some(VERIFY_FAIL_LABEL),
        (RunKind::Lab, None, true) => Some("verify \u{2014}"),
        (RunKind::Lab, None, false) => None,
        (RunKind::Mission | RunKind::Dispatch, _, _) => None,
    }
}

const VERIFY_FAIL_LABEL: &str = "verify FAIL";

/// Each width is the longest label its column can hold (`{:<w$}` is a minimum, never a cut),
/// pinned by `every_column_label_fits_its_width`. Why: #1905.
const INDENT_COLS: usize = 2;
const KIND_COLS: usize = 8; // "dispatch"
const STATUS_COLS: usize = 13; // "not reporting"
const STARTED_COLS: usize = 10;
const DURATION_COLS: usize = 10;
/// `999.99k` is the widest [`tokens_cell`] below a billion tokens. Why: #2902.
const TOKENS_COLS: usize = 7;
const ID_GAP_COLS: usize = 2;
/// Widest fleet name today is `m1-max-32gb-studio` (18). Why: #1929.
const MACHINE_COLS: usize = 20;

/// Includes the leading indent. Pinned by `every_clamped_row_fits_the_width_it_was_planned_for`,
/// which measures the rendered string. Why: #1905.
const FIXED_COLS: usize = INDENT_COLS
    + KIND_COLS
    + 1
    + STATUS_COLS
    + 1
    + STARTED_COLS
    + 1
    + DURATION_COLS
    + 1
    + TOKENS_COLS
    + ID_GAP_COLS;

/// Out of [`FIXED_COLS`]: the column is shed on a narrow pane (a phone gets 36 columns). Why: #1929.
const MACHINE_TOTAL_COLS: usize = MACHINE_COLS + 1;

/// Piped output (`None`) always shows it; a known width only when the row still clears its floor. Why: #1929.
fn show_machine_column(width: Option<usize>) -> bool {
    match width {
        None => true,
        Some(w) => w >= MIN_ROW_COLS + MACHINE_TOTAL_COLS,
    }
}
const MIN_ID_COLS: usize = 12;

/// Below it the row is wider than the pane: an id elided past twelve characters stops identifying. Why: #1905.
const MIN_ROW_COLS: usize = FIXED_COLS + MIN_ID_COLS;

/// Piped output (`None`) never clamps: it stays complete and greppable. Why: #1905.
fn id_width(rows: &[Run], width: Option<usize>) -> usize {
    // The MACHINE column's cost belongs in this budget whenever it is shown. Why: #1929.
    let fixed = FIXED_COLS + if show_machine_column(width) { MACHINE_TOTAL_COLS } else { 0 };
    // The 90th percentile, not the max: one outlier id would pad every other row. Why: #1929.
    let mut lens: Vec<usize> = rows.iter().map(|r| shown(&r.id).chars().count()).collect();
    lens.sort_unstable();
    let max_id = if lens.is_empty() {
        0
    } else {
        lens[(lens.len() * 9 / 10).min(lens.len() - 1)]
    };
    match width {
        None => max_id,
        Some(w) => {
            if max_id + fixed <= w {
                max_id
            } else {
                // The floor is stated once, in `MIN_ROW_COLS`; by construction this cannot underflow. Why: #1905.
                w.max(MIN_ROW_COLS + (fixed - FIXED_COLS)) - fixed
            }
        }
    }
}

fn header_line(id_w: usize, machine_col: bool) -> String {
    format!(
        "{:i$}{:<k$} {:<s$} {:<t$} {:<d$} {:>n$}{:g$}{:<id_w$}{}",
        "",
        "KIND",
        "STATUS",
        "STARTED",
        "DURATION",
        "TOKENS",
        "",
        "ID",
        if machine_col { format!(" {:<w$}", "MACHINE", w = MACHINE_COLS) } else { String::new() },
        i = INDENT_COLS,
        k = KIND_COLS,
        s = STATUS_COLS,
        t = STARTED_COLS,
        d = DURATION_COLS,
        n = TOKENS_COLS,
        g = ID_GAP_COLS,
    )
}

/// Split out so a test can measure the rendered row. Why: #1905.
fn format_row(now: u64, r: &Run, id_w: usize, width: Option<usize>, machine_col: bool) -> String {
    let id_cell = format!("{:<id_w$}", ellipsize(&shown(&r.id), id_w));
    let base = format!(
        "{:i$}{:<k$} {:<s$} {:<t$} {:<d$} {:>n$}{:g$}{}{}",
        "",
        kind_label(r.kind),
        status_label(r),
        started_cell(now, r),
        duration_cell(now, r),
        tokens_cell(r.tokens),
        "",
        id_cell,
        if machine_col {
            format!(" {}", cell(r.machine.as_deref().unwrap_or("-"), MACHINE_COLS))
        } else {
            String::new()
        },
        i = INDENT_COLS,
        k = KIND_COLS,
        s = STATUS_COLS,
        t = STARTED_COLS,
        d = DURATION_COLS,
        n = TOKENS_COLS,
        g = ID_GAP_COLS,
    );
    let subtitle = if machine_col { subtitle_for(r) } else { subtitle_with_machine(r) };
    if subtitle.is_empty() {
        return base;
    }
    // An overflowing subtitle is dropped whole, never wrapped. Why: #1905.
    let full = format!("{base}  {subtitle}");
    match width {
        None => full,
        Some(w) if full.chars().count() <= w => full,
        // A failed verify outlives the dropped subtitle. Why: #2494.
        Some(w) => {
            let failed = format!("{base}  {VERIFY_FAIL_LABEL}");
            if verify_label(r) == Some(VERIFY_FAIL_LABEL) && failed.chars().count() <= w {
                failed
            } else {
                base
            }
        }
    }
}

/// With `--since` it names the bound: a bounded question gets a bounded answer. Why: #2902.
fn empty_state_line(kind: RunKindArg, since: Option<&str>) -> String {
    match (kind, since) {
        (RunKindArg::All, None) => "no recorded run activity yet".to_string(),
        (_, None) => format!("no recorded {} runs yet", kind_arg_label(kind)),
        (RunKindArg::All, Some(bound)) => format!("no run activity since {bound}"),
        (_, Some(bound)) => format!("no {} runs since {bound}", kind_arg_label(kind)),
    }
}

fn render_text(
    sel: &Selection,
    kind: RunKindArg,
    fleet: &darkmux_serve::source_state::SourceState,
    since: Option<&str>,
) {
    // Before the table: an incomplete answer is qualified where the reader meets it. Why: #1905.
    if let Some(warning) = fleet_warning(fleet) {
        eprintln!("{}", style::warn(&warning));
    }
    if sel.rows.is_empty() {
        println!("{}", style::dim(&empty_state_line(kind, since)));
        return;
    }

    let width = style::terminal_width();
    let machine_col = show_machine_column(width);
    let id_w = id_width(&sel.rows, width);
    let now = now_unix();

    println!("{}", style::header(&format!("runs: {} shown", sel.rows.len())));
    println!("{}", header_line(id_w, machine_col));
    for r in &sel.rows {
        println!("{}", format_row(now, r, id_w, width, machine_col));
    }
    if let Some(line) = footer(sel, width) {
        println!("{}", style::dim(&line));
    }
}

/// (#2902) What `--usage` reports: the breakdown and the bound it covers.
#[derive(Serialize, schemars::JsonSchema)]
pub struct UsageReport {
    /// The inclusive bound, in the flow schema's own `ts` spelling: the
    /// operator's `--since`, else the default window's first day.
    since: String,
    /// True when no `--since` was given and the bound is the default
    /// 14-day scan window.
    default_window: bool,
    #[serde(flatten)]
    breakdown: UsageBreakdown,
}

/// The `--json` document. The top-level `since` appears whenever `--since`
/// was given, `usage` only with `--usage`; every row carries its own
/// `tokens` regardless.
///
/// Never paginated (#1905, matching `mission status --json`): a machine reader
/// gets every row the kind filter selected; `--limit`/`--all` only shape the
/// human table.
#[derive(Serialize, schemars::JsonSchema)]
pub struct RunListOutput<'a> {
    /// The kind filter the rows were selected by.
    pub kind: RunKindArg,
    /// Most recently active first.
    pub runs: Vec<&'a Run>,
    pub total: usize,
    /// The same honesty `runs_handler` ships as `meta`: a script must be able
    /// to tell an incomplete answer from a quiet fleet.
    pub fleet: &'a darkmux_serve::source_state::SourceState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<&'a UsageReport>,
}

fn json_payload<'a>(
    rows: &'a [Run],
    kind: RunKindArg,
    fleet: &'a darkmux_serve::source_state::SourceState,
    since: Option<&'a str>,
    usage: Option<&'a UsageReport>,
) -> RunListOutput<'a> {
    let mut sorted: Vec<&Run> = rows.iter().collect();
    sorted.sort_by_key(|r| std::cmp::Reverse(r.receive_key));
    RunListOutput { kind, total: sorted.len(), runs: sorted, fleet, since, usage }
}


const USAGE_INDENT: usize = 2;
const CALLS_COLS: usize = 5;
const COUNT_COLS: usize = 11; // "999,999,999"
const GENERATED_COLS: usize = 10;
const ENDPOINT_MAX_COLS: usize = 40;
const MACHINE_MAX_COLS: usize = 20;
const MODEL_MAX_COLS: usize = 28;

fn endpoint_cell(g: &UsageGroup) -> &str {
    none_or(g.endpoint_id.as_deref().or(g.endpoint.as_deref()))
}

fn none_or(s: Option<&str>) -> &str {
    s.unwrap_or("(none)")
}

fn count_cell(n: Option<u64>) -> String {
    match n {
        Some(n) => grouped(n),
        None => "-".to_string(),
    }
}

fn usage_numbers(s: &UsageSplit) -> String {
    format!(
        "{:>c$} {:>w$} {:>w$} {:>g$} {:>w$}",
        grouped(s.calls),
        grouped(s.input),
        count_cell(s.cached),
        grouped(s.generated),
        grouped(s.total),
        c = CALLS_COLS,
        w = COUNT_COLS,
        g = GENERATED_COLS,
    )
}

fn merged(a: &UsageSplit, b: &UsageSplit) -> UsageSplit {
    UsageSplit {
        calls: a.calls + b.calls,
        total: a.total + b.total,
        input: a.input + b.input,
        cached: match (a.cached, b.cached) {
            (None, None) => None,
            (x, y) => Some(x.unwrap_or(0) + y.unwrap_or(0)),
        },
        generated: a.generated + b.generated,
        unreported: a.unreported + b.unreported,
    }
}

/// So the rows plus this line equal the total. Why: #3067.
fn no_run_note(split: &UsageSplit) -> String {
    let calls = if split.calls == 1 { "call" } else { "calls" };
    format!("{} {calls} on no run ({} tokens): in the totals, on no run's TOKENS cell", grouped(split.calls), grouped(split.total))
}

/// Why: #3067.
fn unlisted_note(split: &UsageSplit) -> String {
    let calls = if split.calls == 1 { "call" } else { "calls" };
    format!("{} {calls} on a run with no row here ({} tokens): in the totals, on no row's TOKENS cell", grouped(split.calls), grouped(split.total))
}

/// Calls with no usage block add 0 tokens, as the endpoint window budget reads them. Why: #3067.
fn unreported_note(n: u64) -> String {
    let calls = if n == 1 { "call" } else { "calls" };
    format!("{n} {calls} reported no usage: counted in CALLS, 0 tokens each")
}

/// Each line is a fact off the records, nothing inferred; cells are cut only against a known width. Why: #2902.
fn usage_lines(report: &UsageReport, width: Option<usize>) -> Vec<String> {
    let b = &report.breakdown;
    let o = &b.overall;
    let mut lines = Vec::new();
    let window = if report.default_window { "the default 14-day window" } else { "--since" };
    lines.push(style::header(&format!(
        "usage since {} ({window}) · {} calls",
        report.since,
        grouped(o.usage_records)
    )));

    let machine_w = b
        .groups
        .iter()
        .map(|g| cell_width(none_or(g.machine.as_deref())))
        .max()
        .unwrap_or(0)
        .max("MACHINE".len());
    let ep_w = b.groups.iter().map(|g| cell_width(endpoint_cell(g))).max().unwrap_or(0).max("ENDPOINT".len());
    let model_w = b
        .groups
        .iter()
        .map(|g| cell_width(none_or(g.requested_model.as_deref())))
        .max()
        .unwrap_or(0)
        .max("MODEL".len());
    let (machine_w, ep_w, model_w) = match width {
        Some(_) => (machine_w.min(MACHINE_MAX_COLS), ep_w.min(ENDPOINT_MAX_COLS), model_w.min(MODEL_MAX_COLS)),
        None => (machine_w, ep_w, model_w),
    };
    let label = |machine: &str, ep: &str, model: &str| {
        format!(
            "{:i$}{} {} {} ",
            "",
            cell(machine, machine_w),
            cell(ep, ep_w),
            cell(model, model_w),
            i = USAGE_INDENT,
        )
    };
    lines.push(format!(
        "{}{:>c$} {:>w$} {:>w$} {:>g$} {:>w$}",
        label("MACHINE", "ENDPOINT", "MODEL"),
        "CALLS",
        "INPUT",
        "CACHED",
        "GENERATED",
        "TOTAL",
        c = CALLS_COLS,
        w = COUNT_COLS,
        g = GENERATED_COLS,
    ));
    let sub_indent = " ".repeat(USAGE_INDENT + 2);
    for g in &b.groups {
        lines.push(format!(
            "{}{}",
            label(none_or(g.machine.as_deref()), endpoint_cell(g), none_or(g.requested_model.as_deref())),
            usage_numbers(&merged(&g.work, &g.utility))
        ));
        if g.utility.calls > 0 {
            lines.push(format!(
                "{sub_indent}{:<u$} {}",
                "utility",
                usage_numbers(&g.utility),
                u = machine_w + 1 + ep_w + 1 + model_w - 2,
            ));
        }
        if let Some(served) = &g.reported_model {
            lines.push(style::dim(&format!("{sub_indent}reported model: {}", shown(served))));
        }
    }
    let (mut work, mut utility) = (UsageSplit::default(), UsageSplit::default());
    for g in &b.groups {
        work = merged(&work, &g.work);
        utility = merged(&utility, &g.utility);
    }
    let all = merged(&work, &utility);
    lines.push(format!("{}{}", label("all", "", ""), usage_numbers(&all)));
    if utility.calls > 0 {
        lines.push(format!("{}{}", label("utility", "", ""), usage_numbers(&utility)));
    }
    if b.no_run.calls > 0 {
        lines.push(style::dim(&no_run_note(&b.no_run)));
    }
    if b.unlisted.calls > 0 {
        lines.push(style::dim(&unlisted_note(&b.unlisted)));
    }
    if all.unreported > 0 {
        lines.push(style::dim(&unreported_note(all.unreported)));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::ValueEnum;

    fn mk_run(id: &str, kind: RunKind, status: RunStatus, updated_ts: u64) -> Run {
        Run {
            id: id.to_string(),
            kind,
            status,
            machine: None,
            machine_uid: None,
            route: None,
            role: None,
            model: None,
            started_ts: Some(updated_ts),
            completed_ts: if status == RunStatus::Running { None } else { Some(updated_ts) },
            updated_ts: Some(updated_ts),
            tracked: true,
            dispatch_id: None,
            abandoned_reason: None,
            tokens: None,
            workload: None,
            verify_passed: None,
            relay: None,
            receive_key: updated_ts * 1000 * 1024,
            not_reporting: false,
            activity: None,
            activity_elapsed_ms: None,
        }
    }


    #[test]
    fn filter_by_kind_all_keeps_every_kind() {
        let rows = vec![
            mk_run("m1", RunKind::Mission, RunStatus::Complete, 100),
            mk_run("d1", RunKind::Dispatch, RunStatus::Complete, 100),
            mk_run("l1", RunKind::Lab, RunStatus::Complete, 100),
        ];
        assert_eq!(filter_by_kind(rows, RunKindArg::All).len(), 3);
    }

    #[test]
    fn filter_by_kind_narrows_to_one_kind() {
        let rows = vec![
            mk_run("m1", RunKind::Mission, RunStatus::Complete, 100),
            mk_run("d1", RunKind::Dispatch, RunStatus::Complete, 100),
            mk_run("l1", RunKind::Lab, RunStatus::Complete, 100),
        ];
        let got = filter_by_kind(rows, RunKindArg::Lab);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].id, "l1");
    }


    /// Why: #1905.
    #[test]
    fn live_run_survives_a_limit_that_would_bury_it_by_recency() {
        let mut rows = vec![mk_run("running-old", RunKind::Dispatch, RunStatus::Running, 1)];
        for i in 0..15u64 {
            rows.push(mk_run(&format!("terminal-{i}"), RunKind::Mission, RunStatus::Complete, 1_000 + i));
        }

        let sel = select_rows(rows, 10, false);

        assert!(
            sel.rows.iter().any(|r| r.id == "running-old"),
            "the live run was truncated away: this is the exact defect #1905 exists to fix"
        );
        assert_eq!(sel.rows.len(), 10, "--limit 10 must render 10 ROWS, not 10 terminal rows plus the live one");
        assert_eq!(sel.total_terminal, 15);
        assert_eq!(sel.shown_terminal, 9);
    }

    /// Why: #1905.
    #[test]
    fn more_live_runs_than_the_limit_prints_all_of_them_and_no_history() {
        let mut rows: Vec<Run> = (0..12u64)
            .map(|i| mk_run(&format!("live-{i}"), RunKind::Dispatch, RunStatus::Running, i))
            .collect();
        for i in 0..5u64 {
            rows.push(mk_run(&format!("t{i}"), RunKind::Mission, RunStatus::Complete, 900 + i));
        }

        let sel = select_rows(rows, 10, false);

        assert_eq!(sel.rows.len(), 12, "every live run must render even past the limit");
        assert!(
            sel.rows.iter().all(|r| r.status == RunStatus::Running),
            "the terminal budget is exhausted by live rows, so no history should render"
        );
        assert_eq!(sel.shown_terminal, 0);
        assert_eq!(sel.total_terminal, 5);
    }

    #[test]
    fn live_rows_count_against_the_limit_rather_than_adding_to_it() {
        let mut rows: Vec<Run> = (0..3u64)
            .map(|i| mk_run(&format!("live-{i}"), RunKind::Dispatch, RunStatus::Running, i))
            .collect();
        for i in 0..20u64 {
            rows.push(mk_run(&format!("t{i}"), RunKind::Mission, RunStatus::Complete, 900 + i));
        }

        let sel = select_rows(rows, 10, false);

        assert_eq!(sel.rows.len(), 10);
        assert_eq!(sel.shown_terminal, 7);
        assert_eq!(sel.total_terminal, 20);
    }

    #[test]
    fn running_rows_sort_before_terminal_rows() {
        let rows = vec![
            mk_run("terminal-newest", RunKind::Mission, RunStatus::Complete, 9_999),
            mk_run("running-oldest", RunKind::Dispatch, RunStatus::Running, 1),
        ];
        let sel = select_rows(rows, 10, false);
        assert_eq!(sel.rows[0].id, "running-oldest", "running rows must sort first regardless of recency");
        assert_eq!(sel.rows[1].id, "terminal-newest");
    }

    #[test]
    fn terminal_rows_within_the_limit_are_the_most_recent_ones() {
        let rows: Vec<Run> =
            (0..5u64).map(|i| mk_run(&format!("t{i}"), RunKind::Mission, RunStatus::Complete, i)).collect();
        let sel = select_rows(rows, 2, false);
        let ids: Vec<&str> = sel.rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, vec!["t4", "t3"]);
    }

    #[test]
    fn all_flag_lifts_the_terminal_cap() {
        let rows: Vec<Run> =
            (0..20u64).map(|i| mk_run(&format!("t{i}"), RunKind::Mission, RunStatus::Complete, i)).collect();
        let sel = select_rows(rows, 10, true);
        assert_eq!(sel.shown_terminal, 20);
        assert_eq!(sel.total_terminal, 20);
        assert_eq!(sel.rows.len(), 20);
    }

    #[test]
    fn limit_zero_is_treated_as_unlimited_matching_mission_status_convention() {
        let rows: Vec<Run> =
            (0..5u64).map(|i| mk_run(&format!("t{i}"), RunKind::Mission, RunStatus::Complete, i)).collect();
        let sel = select_rows(rows, 0, false);
        assert_eq!(sel.shown_terminal, 5);
    }


    #[test]
    fn footer_is_absent_when_nothing_was_truncated() {
        let sel = Selection { rows: vec![], shown_terminal: 5, total_terminal: 5 };
        assert_eq!(footer(&sel, None), None);
    }

    #[test]
    fn footer_names_the_real_total_not_the_cap() {
        let rows: Vec<Run> =
            (0..10u64).map(|i| mk_run(&format!("t{i}"), RunKind::Mission, RunStatus::Complete, i)).collect();
        let sel = Selection { rows, shown_terminal: 10, total_terminal: 47 };
        let line = footer(&sel, None).expect("something was hidden, footer must print");
        assert!(line.contains("10"), "must name what's shown: {line}");
        assert!(line.contains("47"), "must name the REAL total, not the cap: {line}");
        assert!(line.contains("--all"), "must name the escape hatch: {line}");
    }

    /// Why: #1876, #1891.
    #[test]
    fn footer_counts_the_union_it_rendered_not_the_terminal_half() {
        let mut rows = vec![mk_run("live", RunKind::Dispatch, RunStatus::Running, 1)];
        for i in 0..15u64 {
            rows.push(mk_run(&format!("t{i}"), RunKind::Mission, RunStatus::Complete, 1_000 + i));
        }
        let sel = select_rows(rows, 10, false);
        let line = footer(&sel, None).expect("6 terminal rows were hidden, footer must print");
        assert!(line.contains("showing 10 of 16 runs"), "footer disagreed with the table: {line}");
        assert!(line.contains("6 more"), "must name how many were hidden: {line}");
    }


    /// Why: #1929.
    #[test]
    fn one_freakishly_long_id_does_not_pad_every_other_row() {
        let mut rows: Vec<Run> =
            (0..20u64).map(|i| mk_run(&format!("short-{i}"), RunKind::Lab, RunStatus::Complete, i)).collect();
        rows.push(mk_run(&"x".repeat(83), RunKind::Mission, RunStatus::Complete, 99));
        let w = id_width(&rows, None);
        assert!(
            w < 40,
            "one 83-char id widened the column to {w}: the other 20 rows now carry that padding"
        );
    }

    /// Why: #1929.
    #[test]
    fn machine_renders_under_its_own_header_and_not_in_the_subtitle() {
        let mut r = mk_run("run-1", RunKind::Lab, RunStatus::Complete, 1);
        r.machine = Some("MacBook-Pro".to_string());
        assert!(header_line(20, true).contains("MACHINE"), "the column must be labelled");
        assert!(format_row(2, &r, 20, None, true).contains("MacBook-Pro"));
        assert!(!subtitle_for(&r).contains("MacBook-Pro"), "machine must no longer be a subtitle field");
    }

    #[test]
    fn a_row_with_no_machine_renders_a_dash_under_the_column() {
        let r = mk_run("run-1", RunKind::Mission, RunStatus::Complete, 1);
        assert!(format_row(2, &r, 20, None, true).contains('-'));
    }

    /// Why: #1929.
    #[test]
    fn the_machine_column_sheds_on_a_narrow_pane_rather_than_overflowing() {
        assert!(show_machine_column(None), "piped output stays complete");
        assert!(show_machine_column(Some(200)));
        assert!(!show_machine_column(Some(54)), "a phone-width pane must shed it");

        let mut r = mk_run("run-1", RunKind::Dispatch, RunStatus::Complete, 1);
        r.machine = Some("MacBook-Pro".to_string());
        assert_eq!(subtitle_with_machine(&r), "MacBook-Pro", "shed means it rejoins the subtitle");
        r.role = Some("coder".to_string());
        assert_eq!(subtitle_with_machine(&r), "coder · MacBook-Pro");
    }

    /// Why: #1929.
    #[test]
    fn adding_the_machine_column_did_not_raise_the_narrow_floor() {
        assert_eq!(MIN_ROW_COLS, FIXED_COLS + MIN_ID_COLS);
        assert!(!show_machine_column(Some(MIN_ROW_COLS)), "the floor row has no room for the column");
    }


    /// Why: #1905.
    #[test]
    fn a_standalone_install_is_never_warned_about_its_missing_fleet() {
        use darkmux_serve::source_state::SourceState;
        assert_eq!(fleet_warning(&SourceState::Off), None);
        assert_eq!(fleet_warning(&SourceState::Ok), None);
    }

    /// Why: #1905.
    #[test]
    fn an_incomplete_fleet_read_is_named_rather_than_rendered_as_quiet() {
        use darkmux_serve::source_state::SourceState;
        let stale = fleet_warning(&SourceState::Stale { age_ms: 120_000, detail: "could not reach Redis" })
            .expect("a stale fleet read must be disclosed");
        assert!(stale.contains("2m"), "must say how old the snapshot is: {stale}");
        assert!(stale.contains("other machines"), "must say what is affected: {stale}");

        let gone = fleet_warning(&SourceState::Unavailable { detail: "could not reach Redis" })
            .expect("an unavailable fleet read must be disclosed");
        assert!(gone.contains("missing"), "must say the list is incomplete: {gone}");
    }

    /// A Redis error can embed the connection URL, password included. Why: #1905.
    #[test]
    fn the_fleet_warning_never_echoes_the_source_detail() {
        use darkmux_serve::source_state::SourceState;
        let secret = "redis://user:hunter2@hub.example:6379";
        let line = fleet_warning(&SourceState::Unavailable { detail: secret }).unwrap();
        assert!(!line.contains("hunter2"), "the warning leaked credential-bearing detail: {line}");
        assert!(!line.contains("redis://"), "the warning leaked a connection URL: {line}");
    }

    #[test]
    fn the_footer_fits_a_narrow_pane_without_losing_disclosure() {
        let rows: Vec<Run> =
            (0..3u64).map(|i| mk_run(&format!("t{i}"), RunKind::Mission, RunStatus::Complete, i)).collect();
        let sel = Selection { rows, shown_terminal: 3, total_terminal: 111 };

        let narrow = footer(&sel, Some(58)).expect("rows were hidden, footer must print");
        assert!(narrow.chars().count() <= 58, "footer rendered {} cols at width 58: {narrow}", narrow.chars().count());
        assert!(narrow.contains('3'), "must still name what was shown: {narrow}");
        assert!(narrow.contains("111"), "must still name the REAL total, not the cap: {narrow}");
        assert!(narrow.contains("--all"), "must still name the escape hatch: {narrow}");

        let wide = footer(&sel, Some(120)).unwrap();
        assert!(wide.contains("108 more not shown"), "a wide pane should keep the restatement: {wide}");
    }


    #[test]
    fn run_activity_prefers_updated_then_completed_then_started() {
        let mut r = mk_run("x", RunKind::Mission, RunStatus::Complete, 0);
        r.updated_ts = None;
        r.completed_ts = None;
        r.started_ts = Some(5);
        assert_eq!(run_activity(&r), 5);
        r.completed_ts = Some(7);
        assert_eq!(run_activity(&r), 7);
        r.updated_ts = Some(9);
        assert_eq!(run_activity(&r), 9);
    }


    /// Measures the output: a test recomputing the arithmetic would agree with a wrong constant.
    #[test]
    fn every_clamped_row_fits_the_width_it_was_planned_for() {
        let mut r = mk_run(
            "dispatch-code-reviewer-1787054517-1526-0-and-then-some-more",
            RunKind::Dispatch,
            RunStatus::Complete,
            1_000,
        );
        r.role = Some("code-reviewer".to_string());
        r.model = Some("darkmux:qwen3.6-35b-a3b".to_string());
        r.machine = Some("MacBook-Pro.local".to_string());
        let rows = vec![r];

        for w in [MIN_ROW_COLS, MIN_ROW_COLS + 1, 70, 80, 100, 120, 200] {
            let id_w = id_width(&rows, Some(w));
            let header = header_line(id_w, show_machine_column(Some(w)));
            let row = format_row(2_000, &rows[0], id_w, Some(w), show_machine_column(Some(w)));
            assert!(
                header.chars().count() <= w,
                "header rendered {} cols at width {w}: {header:?}",
                header.chars().count()
            );
            assert!(
                row.chars().count() <= w,
                "row rendered {} cols at width {w}: {row:?}",
                row.chars().count()
            );
        }
    }

    #[derive(serde::Deserialize)]
    struct WordCase {
        status: RunStatus,
        #[serde(default)]
        abandoned_reason: Option<AbandonReason>,
        #[serde(default)]
        not_reporting: bool,
        word: String,
    }
    #[derive(serde::Deserialize)]
    struct RelayCase {
        asked_on_machine: String,
        text: String,
    }
    #[derive(serde::Deserialize)]
    struct Words {
        statuses: Vec<WordCase>,
        relay: RelayCase,
    }
    fn words() -> Words {
        serde_json::from_str(include_str!("../tests/fixtures/run-status-words.json")).expect("the shared words parse")
    }

    /// Why: #3066.
    #[test]
    fn the_status_column_reads_the_words_the_board_reads() {
        for c in words().statuses {
            let mut r = mk_run("r", RunKind::Mission, c.status, 1);
            r.abandoned_reason = c.abandoned_reason;
            r.not_reporting = c.not_reporting;
            assert_eq!(status_label(&r), c.word, "{:?} {:?}", c.status, c.abandoned_reason);
        }
    }

    fn running_on(machine: &str) -> Run {
        let mut r = mk_run("r", RunKind::Dispatch, RunStatus::Running, 1);
        r.machine = Some(machine.to_string());
        r
    }

    fn down_peer_view() -> darkmux_serve::fleet_view::FleetView {
        use crate::machine_list::tests::{machine, own_row, view};
        use darkmux_serve::fleet_view::{CardOutcome, Liveness, UnreachableReason};
        view(vec![
            own_row(),
            machine("far-peer", Liveness::NoBeat, CardOutcome::Unreachable { reason: UnreachableReason::ListenerOff, detail: None }),
        ])
    }

    /// Why: #3066.
    #[test]
    fn the_overlay_gathers_nothing_when_no_row_runs_on_another_machine() {
        let mut done_elsewhere = running_on("far-peer");
        done_elsewhere.status = RunStatus::Complete;
        let mut rows = vec![done_elsewhere, mk_run("local", RunKind::Dispatch, RunStatus::Running, 1)];
        overlay_not_reporting(&mut rows, || panic!("a gather happened with no running remote row"));
        assert!(rows.iter().all(|r| !r.not_reporting));
    }

    /// Why: #3066.
    #[test]
    fn the_overlay_marks_a_running_row_on_a_down_peer_and_nothing_on_a_failed_read() {
        let mut rows = vec![running_on("far-peer")];
        overlay_not_reporting(&mut rows, || Some((down_peer_view(), Some(Default::default()))));
        assert!(rows[0].not_reporting, "the down peer's running row is marked");

        let mut rows = vec![running_on("far-peer")];
        overlay_not_reporting(&mut rows, || None);
        assert!(!rows[0].not_reporting, "no view: nothing is marked");

        let mut rows = vec![running_on("far-peer")];
        overlay_not_reporting(&mut rows, || Some((down_peer_view(), None)));
        assert!(!rows[0].not_reporting, "a failed beat read: nothing is marked");
    }

    /// Why: #3017.
    #[test]
    fn rows_order_by_receive_key_not_by_the_executors_clock() {
        let mut skewed = mk_run("skewed", RunKind::Mission, RunStatus::Complete, 4_000_000_000);
        skewed.receive_key = 1_700_000_000_000 * 1024;
        let mut honest = mk_run("honest", RunKind::Dispatch, RunStatus::Complete, 1_700_000_100);
        honest.receive_key = 1_700_000_100_000 * 1024;
        let sel = select_rows(vec![skewed.clone(), honest.clone()], 10, false);
        let ids: Vec<&str> = sel.rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["honest", "skewed"]);
        let rows = [skewed, honest];
        let payload = json_payload(&rows, RunKindArg::All, &darkmux_serve::source_state::SourceState::Ok, None, None);
        assert_eq!(payload.runs.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["honest", "skewed"]);
    }

    /// Why: #3066.
    #[test]
    fn a_relayed_run_reads_from_the_asking_machine() {
        let w = words().relay;
        let mut r = mk_run("r", RunKind::Dispatch, RunStatus::Complete, 1);
        r.role = Some("coder".into());
        r.machine = Some("studio".into());
        r.relay = Some(darkmux_serve::RunRelay { asked_on_machine: w.asked_on_machine, sender_run: None });
        assert_eq!(subtitle_for(&r), format!("coder · {}", w.text));
        assert_eq!(subtitle_with_machine(&r), format!("coder · studio · {}", w.text));
    }

    /// `{:<w$}` is a minimum width and never truncates.
    #[test]
    fn every_column_label_fits_its_width() {
        for c in words().statuses {
            let label = c.word;
            assert!(
                label.chars().count() <= STATUS_COLS,
                "status label {label:?} is {} cols, STATUS_COLS is {STATUS_COLS}: every row \
                 carrying this status renders over budget",
                label.chars().count()
            );
        }
        for k in [RunKind::Mission, RunKind::Dispatch, RunKind::Lab] {
            let label = kind_label(k);
            assert!(label.chars().count() <= KIND_COLS, "kind label {label:?} exceeds KIND_COLS");
        }
    }

    #[test]
    fn below_the_floor_the_id_holds_its_minimum_rather_than_vanishing() {
        let rows = vec![mk_run(
            "dispatch-code-reviewer-1787054517-1526-0",
            RunKind::Dispatch,
            RunStatus::Unparseable,
            1,
        )];
        assert_eq!(id_width(&rows, Some(MIN_ROW_COLS)), MIN_ID_COLS);
        assert_eq!(
            id_width(&rows, Some(MIN_ROW_COLS - 20)),
            MIN_ID_COLS,
            "the id column must not shrink past its floor on a very narrow pane"
        );
    }

    #[test]
    fn piped_output_keeps_the_full_id_and_subtitle() {
        let mut r = mk_run("a-very-long-run-identifier-indeed", RunKind::Mission, RunStatus::Complete, 1);
        r.role = Some("pr-reviewer".to_string());
        let rows = vec![r];
        let id_w = id_width(&rows, None);
        let line = format_row(2, &rows[0], id_w, None, true);
        assert!(line.contains("a-very-long-run-identifier-indeed"), "piped id was elided: {line}");
        assert!(line.contains("pr-reviewer"), "piped subtitle was dropped: {line}");
    }

    #[test]
    fn an_overlong_subtitle_is_dropped_whole_not_wrapped() {
        let mut r = mk_run("run-1", RunKind::Mission, RunStatus::Complete, 1);
        r.role = Some("a-role-name-far-too-long-to-fit-in-this-narrow-pane".to_string());
        let rows = vec![r];
        let id_w = id_width(&rows, Some(MIN_ROW_COLS));
        let line = format_row(2, &rows[0], id_w, Some(MIN_ROW_COLS), show_machine_column(Some(MIN_ROW_COLS)));
        assert!(!line.contains("a-role-name"), "subtitle should have been dropped whole: {line}");
        assert!(line.chars().count() <= MIN_ROW_COLS);
        assert_eq!(line.lines().count(), 1, "a dropped subtitle must never become a second line");
    }

    /// Why: #2494.
    #[test]
    fn a_lab_row_shows_its_verify_outcome_in_three_states() {
        let lab = |verify: Option<bool>| {
            let mut r = mk_run("quick-coding-1", RunKind::Lab, RunStatus::Complete, 1);
            r.workload = Some("quick-coding".to_string());
            r.model = Some("darkmux:qwen3.6-35b-a3b".to_string());
            r.verify_passed = verify;
            r
        };
        assert_eq!(subtitle_for(&lab(Some(false))), "quick-coding \u{b7} verify FAIL \u{b7} qwen3.6-35b-a3b");
        assert_eq!(subtitle_for(&lab(Some(true))), "quick-coding \u{b7} verify pass \u{b7} qwen3.6-35b-a3b");
        assert_eq!(subtitle_for(&lab(None)), "quick-coding \u{b7} verify \u{2014} \u{b7} qwen3.6-35b-a3b");
        let failed = format_row(2, &lab(Some(false)), 20, None, true);
        assert!(failed.contains("verify FAIL"), "{failed}");
        assert!(failed.contains("complete"), "the dispatch result is still shown as it was: {failed}");
        let mut running = lab(None);
        running.workload = None;
        assert!(!subtitle_for(&running).contains("verify"), "{}", subtitle_for(&running));
        let mut m = mk_run("m1", RunKind::Mission, RunStatus::Complete, 1);
        m.verify_passed = Some(false);
        assert!(!subtitle_for(&m).contains("verify"), "verify is a lab-row fact");
    }

    /// Why: #2494.
    #[test]
    fn a_failed_verify_survives_a_terminal_too_narrow_for_the_subtitle() {
        let mut r = mk_run("quick-coding-1", RunKind::Lab, RunStatus::Complete, 1);
        r.workload = Some("quick-coding".to_string());
        r.model = Some("qwen3.6-35b-a3b-with-a-long-name".to_string());
        r.verify_passed = Some(false);
        let base_len = format_row(2, &mk_run("quick-coding-1", RunKind::Mission, RunStatus::Complete, 1), 20, Some(200), false)
            .chars()
            .count();
        let width = base_len + "  verify FAIL".chars().count();
        let line = format_row(2, &r, 20, Some(width), false);
        assert!(line.ends_with("verify FAIL"), "{line}");
        assert!(line.chars().count() <= width, "still fits the width: {line}");
        assert!(!line.contains("qwen3.6"), "the rest of the subtitle is still dropped: {line}");
        r.verify_passed = Some(true);
        assert!(!format_row(2, &r, 20, Some(width), false).contains("verify"));
    }

    #[test]
    fn the_darkmux_namespace_is_stripped_from_the_displayed_model() {
        let mut r = mk_run("run-1", RunKind::Dispatch, RunStatus::Complete, 1);
        r.model = Some("darkmux:qwen3.6-35b-a3b".to_string());
        let sub = subtitle_for(&r);
        assert_eq!(sub, "qwen3.6-35b-a3b", "the darkmux: prefix leaked into the run listing");
        r.model = Some("gpt-4o".to_string());
        assert_eq!(subtitle_for(&r), "gpt-4o");
    }

    #[test]
    fn subtitle_for_carries_no_reason() {
        let r = mk_run("run-1", RunKind::Mission, RunStatus::Complete, 1);
        assert_eq!(subtitle_for(&r), "");
    }

    #[test]
    fn ellipsize_never_exceeds_its_budget_and_keeps_the_discriminating_tail() {
        let id = "dispatch-code-reviewer-1787054517-1526-0";
        for max in 1..=id.chars().count() + 2 {
            assert!(ellipsize(id, max).chars().count() <= max.max(1), "max={max}");
        }
        let short = ellipsize(id, 20);
        assert!(short.ends_with("1526-0"), "the discriminating tail was elided: {short}");
        assert!(ellipsize("ααααααααααββββββββββ", 9).chars().count() <= 9);
    }

    #[test]
    fn a_running_row_marks_its_duration_as_still_elapsing() {
        let mut r = mk_run("live", RunKind::Dispatch, RunStatus::Running, 100);
        r.completed_ts = None;
        let cell = duration_cell(160, &r);
        assert_eq!(cell, "1m+", "a live run's duration must read as at-least, not finished");
    }

    #[test]
    fn an_absent_timestamp_renders_a_dash_rather_than_an_inferred_value() {
        let mut r = mk_run("lab-run", RunKind::Lab, RunStatus::Complete, 100);
        r.started_ts = None;
        assert_eq!(started_cell(200, &r), "-");
        assert_eq!(duration_cell(200, &r), "-");
    }


    /// Why: #2902.
    #[test]
    fn tokens_cell_is_compact_like_the_viewer_and_dashes_when_absent() {
        assert_eq!(tokens_cell(None), "-");
        assert_eq!(tokens_cell(Some(0)), "0");
        assert_eq!(tokens_cell(Some(984)), "984");
        assert_eq!(tokens_cell(Some(999)), "999");
        assert_eq!(tokens_cell(Some(1000)), "1.00k");
        assert_eq!(tokens_cell(Some(29_180)), "29.18k");
        assert_eq!(tokens_cell(Some(999_600)), "999.60k");
        assert_eq!(tokens_cell(Some(999_994)), "999.99k");
        assert_eq!(tokens_cell(Some(999_995)), "1.0M", "rounds into the millions arm, never 1000.00k");
        assert_eq!(tokens_cell(Some(1_234_567)), "1.2M");
        assert_eq!(tokens_cell(Some(12_345_678)), "12M");
        for n in [0u64, 999, 1000, 999_999, 1_000_000, 9_999_999, 10_000_000, 999_999_999] {
            assert!(tokens_cell(Some(n)).chars().count() <= TOKENS_COLS, "{n} overflows TOKENS_COLS");
        }
    }

    #[test]
    fn header_and_row_carry_the_tokens_column_between_duration_and_id() {
        let header = header_line(12, false);
        let d = header.find("DURATION").expect("DURATION header");
        let t = header.find("TOKENS").expect("TOKENS header");
        let i = header.find("ID").expect("ID header");
        assert!(d < t && t < i, "{header:?}");
        let mut r = mk_run("run-1", RunKind::Dispatch, RunStatus::Complete, 100);
        r.tokens = Some(29_180);
        let row = format_row(200, &r, 12, None, false);
        let cell_end = row.find("29.18k").expect("the cell") + "29.18k".len();
        assert_eq!(cell_end, t + "TOKENS".len(), "right-aligned under the header:\n{header}\n{row}");
        r.tokens = None;
        let row = format_row(200, &r, 12, None, false);
        assert_eq!(row.find(" -  ").map(|p| p + 2), Some(t + "TOKENS".len()), "absent reads as a dash:\n{header}\n{row}");
    }

    /// Why: #2902.
    /// A run can wait for a sign-off for days and is still running. Why: #3762.
    #[test]
    fn filter_since_keeps_every_running_row() {
        let rows = vec![mk_run("waits", RunKind::Mission, RunStatus::Running, 10), mk_run("ended", RunKind::Mission, RunStatus::Complete, 10)];
        let kept: Vec<String> = filter_since(rows, Some(1_000)).into_iter().map(|r| r.id).collect();
        assert_eq!(kept, ["waits"]);
    }

    #[test]
    fn filter_since_keeps_rows_active_at_or_after_the_bound() {
        let rows = vec![
            mk_run("old", RunKind::Mission, RunStatus::Complete, 99),
            mk_run("at", RunKind::Mission, RunStatus::Complete, 100),
            mk_run("new", RunKind::Dispatch, RunStatus::Running, 150),
        ];
        let kept: Vec<String> = filter_since(rows.clone(), Some(100)).into_iter().map(|r| r.id).collect();
        assert_eq!(kept, vec!["at", "new"]);
        assert_eq!(filter_since(rows, None).len(), 3, "no bound keeps everything");
    }

    fn split(calls: u64, total: u64, input: u64, cached: Option<u64>, generated: u64) -> UsageSplit {
        UsageSplit { calls, total, input, cached, generated, unreported: 0 }
    }

    fn sample_report() -> UsageReport {
        UsageReport {
            since: "2026-09-12T00:00:00Z".to_string(),
            default_window: true,
            breakdown: UsageBreakdown {
                overall: darkmux_serve::usage_sum::UsageSum {
                    total: 2045,
                    prompt: 1755,
                    completion: 290,
                    cached: Some(140),
                    utility: 145,
                    usage_records: 9,
                    reported: 9,
                },
                no_run: split(2, 110, 95, None, 15),
                unlisted: split(0, 0, 0, None, 0),
                groups: vec![
                    UsageGroup {
                        machine: Some("laptop".into()),
                        endpoint_id: None,
                        endpoint: Some("http://127.0.0.1:1234/v1".into()),
                        requested_model: Some("qwen-a".into()),
                        reported_model: None,
                        work: split(3, 360, 300, Some(40), 60),
                        utility: split(0, 0, 0, None, 0),
                    },
                    UsageGroup {
                        machine: Some("laptop".into()),
                        endpoint_id: Some("azure".into()),
                        endpoint: Some("azure:example.azure.com/gpt-x".into()),
                        requested_model: Some("gpt-x".into()),
                        reported_model: Some("gpt-x-2026-01".into()),
                        work: split(1, 500, 400, Some(100), 100),
                        utility: split(1, 35, 30, None, 5),
                    },
                    UsageGroup {
                        machine: Some("studio".into()),
                        endpoint_id: None,
                        endpoint: Some("http://127.0.0.1:1234/v1".into()),
                        requested_model: Some("util-4b".into()),
                        reported_model: None,
                        work: split(0, 0, 0, None, 0),
                        utility: split(2, 110, 95, None, 15),
                    },
                    UsageGroup {
                        machine: None,
                        endpoint_id: None,
                        endpoint: None,
                        requested_model: None,
                        reported_model: None,
                        work: split(2, 1040, 930, None, 110),
                        utility: split(0, 0, 0, None, 0),
                    },
                ],
            },
        }
    }

    /// Why: #2902.
    #[test]
    fn usage_lines_render_each_endpoint_model_with_utility_split_and_reported_model_as_a_fact() {
        let lines = usage_lines(&sample_report(), None);
        let text = lines.join("\n");
        assert!(lines[0].starts_with("usage since 2026-09-12T00:00:00Z"), "{text}");
        assert!(lines[0].contains("9 calls") && !lines[0].contains("legacy"), "{text}");
        assert!(text.contains("2 calls on no run (110 tokens)"), "{text}");
        let header = &lines[1];
        for col in ["MACHINE", "ENDPOINT", "MODEL", "CALLS", "INPUT", "CACHED", "GENERATED", "TOTAL"] {
            assert!(header.contains(col), "{col} missing from {header:?}");
        }
        let qwen = lines.iter().find(|l| l.contains("qwen-a")).expect("qwen-a line");
        assert!(qwen.contains("laptop") && qwen.contains("http://127.0.0.1:1234/v1") && qwen.ends_with("360"), "{qwen:?}");
        // The same URL on another machine is its own line. Why: #3067.
        let gpt_line = lines.iter().find(|l| l.contains("gpt-x ")).expect("gpt-x line");
        assert!(gpt_line.contains("azure ") && !gpt_line.contains("example.azure.com"), "{gpt_line:?}");
        let util_line = lines.iter().find(|l| l.contains("util-4b")).expect("util-4b line");
        assert!(util_line.contains("studio") && util_line.contains("http://127.0.0.1:1234/v1"), "{util_line:?}");
        assert!(qwen.contains(" 40 "), "cached reported: {qwen:?}");
        let gpt = lines.iter().position(|l| l.contains("gpt-x ") || l.ends_with("gpt-x")).expect("gpt-x line");
        assert!(lines[gpt].ends_with("535"), "work + utility: {:?}", lines[gpt]);
        assert!(lines[gpt + 1].trim_start().starts_with("utility") && lines[gpt + 1].ends_with("35"), "{:?}", lines[gpt + 1]);
        assert!(lines[gpt + 2].contains("reported model: gpt-x-2026-01"), "{:?}", lines[gpt + 2]);
        assert_eq!(text.matches("reported model:").count(), 1, "only the differing group says so");
        let util = lines.iter().position(|l| l.contains("util-4b")).expect("util-4b line");
        assert!(lines[util].ends_with("110") && lines[util + 1].trim_start().starts_with("utility"), "{text}");
        assert!(lines[util].contains(" - "), "{:?}", lines[util]);
        assert!(text.contains("(none)"), "{text}");
        let all = lines.iter().find(|l| l.trim_start().starts_with("all")).expect("all line");
        assert!(all.contains("1,755") && all.contains("140") && all.contains("290") && all.ends_with("2,045"), "{all:?}");
        let util_total = lines.iter().rev().find(|l| l.trim_start().starts_with("utility")).unwrap();
        assert!(util_total.ends_with("145"), "{util_total:?}");
        for word in ["$", "cost", "local", "cloud", "metered", "saved"] {
            assert!(!text.to_lowercase().contains(word), "{word:?} in {text}");
        }
    }

    /// Why: #3067.
    #[test]
    fn usage_lines_name_calls_on_a_run_with_no_row_only_when_there_are_some() {
        let mut report = sample_report();
        assert!(!usage_lines(&report, None).join("\n").contains("no row here"));
        report.breakdown.unlisted = split(1, 50, 40, None, 10);
        let text = usage_lines(&report, None).join("\n");
        assert!(text.contains("1 call on a run with no row here (50 tokens)"), "{text}");
    }

    /// Why: #3067.
    #[test]
    fn usage_lines_name_calls_that_reported_no_usage() {
        let mut report = sample_report();
        report.breakdown.groups[0].work.unreported = 2;
        let text = usage_lines(&report, None).join("\n");
        assert!(text.contains("2 calls reported no usage: counted in CALLS, 0 tokens each"), "{text}");
        assert!(!usage_lines(&sample_report(), None).join("\n").contains("reported no usage"));
    }

    /// Why: #2902.
    #[test]
    fn since_without_usage_still_reports_its_bound() {
        let rows = vec![mk_run("m1", RunKind::Mission, RunStatus::Complete, 100)];
        let fleet = darkmux_serve::source_state::SourceState::Off;
        let payload = serde_json::to_value(json_payload(&rows, RunKindArg::All, &fleet, Some("2026-09-12T00:00:00Z"), None)).unwrap();
        assert_eq!(payload["since"], "2026-09-12T00:00:00Z");
        assert!(payload.get("usage").is_none());
        assert_eq!(empty_state_line(RunKindArg::All, None), "no recorded run activity yet");
        assert_eq!(empty_state_line(RunKindArg::Lab, None), "no recorded lab runs yet");
        assert_eq!(empty_state_line(RunKindArg::All, Some("2026-09-12T00:00:00Z")), "no run activity since 2026-09-12T00:00:00Z");
        assert_eq!(empty_state_line(RunKindArg::Lab, Some("2026-09-12T00:00:00Z")), "no lab runs since 2026-09-12T00:00:00Z");
    }

    #[test]
    fn usage_json_carries_the_same_breakdown_structurally() {
        let rows = vec![mk_run("m1", RunKind::Mission, RunStatus::Complete, 100)];
        let fleet = darkmux_serve::source_state::SourceState::Off;
        let report = sample_report();
        let payload = serde_json::to_value(json_payload(&rows, RunKindArg::All, &fleet, Some(&report.since), Some(&report))).unwrap();
        assert_eq!(payload["usage"]["since"], "2026-09-12T00:00:00Z");
        assert_eq!(payload["usage"]["default_window"], true);
        assert_eq!(payload["usage"]["overall"]["total"], 2045);
        assert_eq!(payload["usage"]["overall"]["cached"], 140);
        let groups = payload["usage"]["groups"].as_array().unwrap();
        assert_eq!(groups.len(), 4);
        assert_eq!(groups[1]["reported_model"], "gpt-x-2026-01");
        assert_eq!(groups[1]["work"]["cached"], 100);
        assert_eq!((groups[1]["machine"].as_str(), groups[1]["endpoint_id"].as_str()), (Some("laptop"), Some("azure")), "{}", groups[1]);
        assert!(groups[3].get("machine").is_none(), "absent on the wire: {}", groups[3]);
        assert!(groups[1]["utility"].get("cached").is_none(), "absent, never 0: {}", groups[1]);
        assert!(groups[3].get("endpoint").is_none(), "absent on the wire: {}", groups[3]);
        assert_eq!(payload["since"], "2026-09-12T00:00:00Z");
        let plain = serde_json::to_value(json_payload(&rows, RunKindArg::All, &fleet, None, None)).unwrap();
        assert!(plain.get("usage").is_none() && plain.get("since").is_none());
        assert_eq!(plain["runs"][0]["id"], "m1");
    }


    /// A text scan reaches into `ui/` on purpose: the TS side has no binding to pin against. Why: #1905.
    #[test]
    fn run_kind_arg_vocabulary_matches_the_ui_runs_kinds_twin() {
        let mut rust_kinds: Vec<String> = RunKindArg::value_variants()
            .iter()
            .map(|v| {
                v.to_possible_value()
                    .expect("every RunKindArg variant must have a possible value")
                    .get_name()
                    .to_string()
            })
            .collect();
        rust_kinds.sort();

        let route_ts = include_str!("../ui/src/lib/route.ts");
        let (_, after) = route_ts.split_once("RUNS_KINDS = [").expect(
            "RUNS_KINDS not found in ui/src/lib/route.ts: the twin this test pins against \
             was renamed or removed; darkmux run list --kind and the RUNS lens's kind chips \
             can now drift apart silently (#1905)",
        );
        let (body, _) = after.split_once(']').expect(
            "RUNS_KINDS has no closing `]` in ui/src/lib/route.ts: the twin this test pins \
             against changed shape (#1905)",
        );
        let mut ts_kinds: Vec<String> = body
            .split(',')
            .filter_map(|tok| {
                let t = tok.trim().trim_matches('"');
                if t.is_empty() { None } else { Some(t.to_string()) }
            })
            .collect();
        ts_kinds.sort();

        assert_eq!(
            rust_kinds, ts_kinds,
            "darkmux run list --kind's accepted values (RunKindArg, src/cli.rs) drifted from \
             ui/src/lib/route.ts's RUNS_KINDS: update BOTH twins together (#1905), the pill \
             row and the CLI flag must show the same vocabulary"
        );

        // The third leg, `panel.rs`'s `RUN_LIST_KIND_OPT`: a drift there leaves the console spawning a kind
        // clap rejects. Text-scanned because that module is private. Why: #1911.
        let panel_rs = include_str!("../crates/darkmux-serve/src/panel.rs");
        let (_, after) = panel_rs.split_once("const RUN_LIST_KIND_OPT: PanelOpt = PanelOpt {").expect(
            "RUN_LIST_KIND_OPT not found in crates/darkmux-serve/src/panel.rs: the console \
             option table this pins against was renamed or removed, so `darkmux run list \
             --kind` and the panel that spawns it can now drift apart silently (#1911)",
        );
        let (body, _) = after.split_once("};").expect(
            "RUN_LIST_KIND_OPT has no closing `};` in panel.rs: the twin changed shape (#1911)",
        );
        let mut panel_kinds: Vec<String> = body
            .match_indices("value: \"")
            .filter_map(|(i, _)| {
                let rest = &body[i + "value: \"".len()..];
                rest.split_once('"').map(|(v, _)| v.to_string())
            })
            .collect();
        panel_kinds.sort();
        assert_eq!(
            rust_kinds, panel_kinds,
            "darkmux run list --kind's accepted values drifted from the console panel's own \
             RUN_LIST_KIND_OPT table (crates/darkmux-serve/src/panel.rs): the panel would \
             spawn a flag the CLI no longer accepts, or hide one it does (#1911)"
        );
    }

    const HOSTILE: &str = "\x1b]0;owned\x07\x1b[2J\x1b]52;c;aGk=\x07\u{9b}2J\u{202e}";

    fn inert(text: &str) -> bool {
        !text.chars().any(|c| (c.is_control() && c != '\n') || c == '\u{202e}')
    }

    fn hostile_run() -> Run {
        let mut r = mk_run(&format!("run-{HOSTILE}"), RunKind::Dispatch, RunStatus::Complete, 1);
        r.machine = Some(format!("peer{HOSTILE}"));
        r.role = Some(HOSTILE.into());
        r.model = Some(HOSTILE.into());
        r.route = Some(HOSTILE.into());
        r.workload = Some(HOSTILE.into());
        r.relay = Some(darkmux_serve::RunRelay { asked_on_machine: HOSTILE.into(), sender_run: None });
        r
    }

    #[test]
    fn a_hostile_peer_row_prints_inert_in_every_layout() {
        let r = hostile_run();
        for (width, machine_col) in [(None, true), (None, false), (Some(400), true), (Some(400), false)] {
            let row = format_row(2, &r, id_width(std::slice::from_ref(&r), width), width, machine_col);
            assert!(inert(&row), "{row:?}");
        }
    }

    // Colors forced off (process-global, hence serial).
    #[test]
    #[serial_test::serial]
    fn a_hostile_usage_group_prints_inert_and_its_columns_hold_their_width() {
        darkmux_types::style::set_colorize_override(Some(false));
        let _restore = RestoreColor;
        let mut report = sample_report();
        let g = &mut report.breakdown.groups[1];
        g.machine = Some(HOSTILE.into());
        g.endpoint_id = Some(HOSTILE.into());
        g.requested_model = Some(format!("日本語{HOSTILE}"));
        g.reported_model = Some(HOSTILE.into());
        for width in [None, Some(200)] {
            let text = usage_lines(&report, width).join("\n");
            assert!(inert(&text), "{text:?}");
        }
        let lines = usage_lines(&report, Some(200));
        let header = darkmux_flow::hooks::display_columns(&lines[1]);
        let wide = lines.iter().find(|l| l.contains("日本語")).expect("the wide-model row");
        assert_eq!(darkmux_flow::hooks::display_columns(wide), header, "{lines:#?}");
    }

    #[test]
    fn plain_run_text_and_unicode_print_unchanged() {
        let mut r = mk_run("run-1", RunKind::Dispatch, RunStatus::Complete, 1);
        r.role = Some("café".into());
        r.model = Some("日本語-model".into());
        assert!(format_row(2, &r, 20, None, true).ends_with("  café · 日本語-model"), "{}", format_row(2, &r, 20, None, true));
        let text = usage_lines(&sample_report(), None).join("\n");
        assert!(text.contains("reported model: gpt-x-2026-01"), "{text}");
    }

    struct RestoreColor;
    impl Drop for RestoreColor {
        fn drop(&mut self) {
            darkmux_types::style::set_colorize_override(None);
        }
    }
}
