//! `darkmux doctor`: pre-flight checks for a darkmux setup. Any Fail exits 1; a Warn never does.

use anyhow::Result;
mod checks_container;
mod checks_credentials;
mod checks_lessons;
mod checks_power;
mod checks_hooks;
mod checks_engines;
mod checks_installed;
mod checks_clients;
mod checks_sandbox;
use checks_hooks::check_hooks;
mod fleet_submission;
pub use fleet_submission::{
    fleet_submission_checks, BusyFacts, BusySettings, FleetSubmissionFacts, ProviderReport, TrustView,
};
use darkmux_eureka as eureka;
use darkmux_hardware as hardware;
use darkmux_heuristics as heuristics;
use darkmux_profiles::engine;
use darkmux_profiles::profiles;
use std::env;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::Command;

/// Ordered by severity, so the worst of several is their `max`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Status {
    Pass,
    Warn,
    Fail,
}

#[derive(Debug, Clone)]
pub struct Check {
    pub name: String,
    pub status: Status,
    pub message: String,
    pub hint: Option<String>,
}

#[derive(Debug, Default, Clone)]
pub struct DoctorReport {
    pub checks: Vec<Check>,
}

/// Passed in by the root crate, which owns the embed and which this crate cannot depend on. Why: #1426.
#[derive(Debug, Clone)]
pub struct EmbeddedSkill {
    pub name: String,
    pub content: String,
}

impl DoctorReport {
    pub fn worst_status(&self) -> Status {
        self.checks.iter().map(|c| c.status).max().unwrap_or(Status::Pass)
    }

    pub(crate) fn pass_count(&self) -> usize {
        self.checks
            .iter()
            .filter(|c| c.status == Status::Pass)
            .count()
    }
    pub(crate) fn warn_count(&self) -> usize {
        self.checks
            .iter()
            .filter(|c| c.status == Status::Warn)
            .count()
    }
    pub(crate) fn fail_count(&self) -> usize {
        self.checks
            .iter()
            .filter(|c| c.status == Status::Fail)
            .count()
    }
}

/// Printed even when it passes: it answers "which build is running?". Why: #1129.
const BUILD_CHECK_NAME: &str = "build";

/// Printed even when it passes: its message is the viewer's URLs.
const DAEMON_CHECK_NAME: &str = "daemon reachable";

fn check_build_info() -> Check {
    Check {
        name: BUILD_CHECK_NAME.into(),
        status: Status::Pass,
        message: format!(
            "darkmux {} · flow schema {}",
            darkmux_types::build_version(),
            darkmux_flow::FLOW_SCHEMA_VERSION,
        ),
        hint: None,
    }
}

pub fn run() -> DoctorReport {
    run_with(checks_sandbox::configured())
}

fn run_with(configured: (Result<darkmux_sandbox::BackendKind, String>, darkmux_types::config_access::Source)) -> DoctorReport {
    run_on(configured, darkmux_platform::current())
}

/// `platform` reaches only the managed-runtime rows.
fn run_on(
    configured: (Result<darkmux_sandbox::BackendKind, String>, darkmux_types::config_access::Source),
    platform: &dyn darkmux_platform::Platform,
) -> DoctorReport {
    let (sandbox, sandbox_source) = configured;
    let docker_runtime = checks_sandbox::docker_only(&sandbox, "docker runtime", check_docker_runtime);
    let host_runtime = sandbox
        .as_ref()
        .ok()
        .filter(|k| k.on_host())
        .map(|k| {
            let way_back = darkmux_sandbox::way_back_to_docker_given(darkmux_sandbox::setting_value(*k), sandbox_source);
            darkmux_crew::dispatch_internal::host_runtime_status(*k, way_back)
        });
    let sandbox_row = checks_sandbox::sandbox_row(
        &sandbox,
        sandbox_source,
        Some(&docker_runtime),
        checks_sandbox::Here::now(),
        host_runtime.as_ref(),
    );
    let mut checks = vec![
        check_build_info(),
        check_profile_registry(),
        check_temp_residue(),
        check_lms_binary(),
        checks_engines::check_tensorfold_engine(),
        checks_engines::check_flint_engine(),
        checks_installed::check_installed_engines(),
        sandbox_row,
        docker_runtime,
        check_models_loaded(),
        check_profile_loaded_match(),
        check_darkmux_version_vs_latest_release(),
        // Before the reachability row, so a port mismatch reads in one command. Why: #2765.
        check_serve_address(),
        check_daemon_reachable(),
        check_daemon_freshness(),
        check_daemon_docker(&sandbox),
        check_daemon_sandbox(),
        check_binary_vs_source(),
        checks_sandbox::docker_only(&sandbox, RUNTIME_IMAGE_CHECK_NAME, check_runtime_image_freshness),
        checks_sandbox::docker_only(&sandbox, RUNTIME_BINARY_CACHE_CHECK_NAME, check_runtime_binary_cache),
        check_ram_headroom(),
        check_load_projection(),
        check_power_state(),
        check_platform_and_provider(),
        check_crew_role_prompt_coverage(),
        check_rules_registry(),
        check_flow_sink_health(),
        check_machine_id_resolution(),
        machine_uid_check(hardware::machine_uid()),
        check_lmstudio_url(),
        check_openai_base_url_conflict(),
        check_redis_config(),
        check_gh_allowlist(),
        check_removed_radio_router_staffing(),
        check_renamed_budget_settings(),
        check_role_skill_references(),
        check_inactivity_timeout(),
        check_step_command_timeout(),
        check_dispatch_free_concurrency(),
        check_turn_delay(),
        check_reasoning_checkpoint_interval(),
        check_max_stall_recoveries(),
        check_host_sampler_interval(),
        check_live_channel(),
        check_host_sampler(),
        check_liveness_retention(),
        check_generation_checkpoint_interval(),
    ];
    let after_sandbox = checks.iter().position(|c| c.name == checks_sandbox::SANDBOX_CHECK_NAME).map_or(checks.len(), |i| i + 1);
    let runtimes: Vec<Check> = checks_sandbox::managed_runtimes_on(&sandbox, platform);
    checks.splice(after_sandbox..after_sandbox, runtimes);
    checks.push(checks_sandbox::check_sandbox_memory());
    checks.extend(check_thermal_governor());
    checks.extend(checks_sandbox::check_undecided_sandboxes());
    checks.extend(checks_clients::check_clients_settings(&sandbox));
    checks.push(checks_clients::check_clients_remote());
    checks.extend(vec![
        check_host_probe(),
        check_quarantined_mirrors(),
        checks_power::check_power_posture(),
        checks_sandbox::docker_only(&sandbox, checks_container::NAME, checks_container::check_container_user),
        checks_container::check_lab_tests_placement(&sandbox),
        checks_sandbox::check_mission_config_workspace_paths(),
        checks_credentials::check_unmanaged_endpoint_credentials(),
        check_endpoints(),
        check_default_engine(),
        check_env_masks_config(),
        check_binary_split_brain(),
        check_flows_dir_writable(),
        check_audit_integrity(),
        check_audit_write_drops(),
        check_unknown_flow_actions(),
        check_state_file_permissions(),
        check_serve_daemon_token(),
        check_serve_reads(),
        check_utility_model_binding(),
        check_utility_model_in_profiles(),
        check_unpriceable_residents(),
        check_unreachable_darkmux_residents(),
        check_role_profiles(),
        check_radio_peer_seat(),
        check_fleet_routes(),
        check_role_tool_vocab_typos(),
        check_ignored_project_darkmux(),
        checks_lessons::check_stranded_lessons(),
        check_relative_home(),
        check_relative_skills_dir(),
        check_mission_envelope_readability(),
    ]);
    let checks = [checks, check_enum_settings(), check_numeric_env(), check_user_file_keys(), check_hooks(), eureka_checks()].concat();
    DoctorReport { checks }
}

const SKILLS_FRESHNESS_CHECK_NAME: &str = "darkmux skills freshness"; // drift-guard:allow darkmux skills — noun (the installed skills), the doctor-check name, not the retired verb (#1469)

/// Only `darkmux-*` names are inspected. A skill that is not installed, or that this binary no longer
/// bundles, is no finding. Why: #1426.
pub fn check_installed_skills_freshness(targets: &[PathBuf], embedded: &[EmbeddedSkill]) -> Check {
    let mut matched = 0usize;
    let mut stale: Vec<String> = Vec::new();
    let mut not_installed: Vec<String> = Vec::new();

    for skill in embedded {
        if !skill.name.starts_with("darkmux-") {
            continue;
        }
        match installed_skill_content(targets, &skill.name) {
            Some(content) if content == skill.content => matched += 1,
            Some(_) => stale.push(skill.name.clone()),
            None => not_installed.push(skill.name.clone()),
        }
    }

    stale.sort();
    not_installed.sort();

    let mut detail: Vec<String> = vec![format!("{matched} up to date")];
    if !stale.is_empty() {
        detail.push(format!("{} stale ({})", stale.len(), stale.join(", ")));
    }
    if !not_installed.is_empty() {
        detail.push(format!(
            "{} embedded but not installed ({})",
            not_installed.len(),
            not_installed.join(", ")
        ));
    }
    let message = format!("darkmux-* skills: {}", detail.join("; "));

    // `init` cannot tell stale from edited, so the hint never promises a refresh. Why: #1927.
    if stale.is_empty() {
        Check {
            name: SKILLS_FRESHNESS_CHECK_NAME.into(),
            status: Status::Pass,
            message,
            hint: None,
        }
    } else {
        Check {
            name: SKILLS_FRESHNESS_CHECK_NAME.into(),
            status: Status::Warn,
            message,
            hint: Some(
                "content differs from this binary's bundled copy — an older darkmux installed it, or \
                 it was edited locally. `darkmux init` refreshes a copy it can prove darkmux itself \
                 wrote (a provenance stamp recorded at install time) and leaves every other one alone, \
                 so a skill installed before darkmux started recording provenance stays listed here \
                 even after `init` runs. `darkmux init --force` takes this binary's version of ALL of \
                 them, discarding any local edit, and records provenance so later runs refresh \
                 silently; to take just one, delete that skill's directory and re-run `init`"
                    .into(),
            ),
        }
    }
}

/// An unreadable `SKILL.md` reads as empty, so it is reported stale. Why: #1426.
fn installed_skill_content(targets: &[PathBuf], name: &str) -> Option<String> {
    for target in targets {
        let skill_md = target.join(name).join("SKILL.md");
        if skill_md.exists() {
            return Some(std::fs::read_to_string(&skill_md).unwrap_or_default());
        }
    }
    None
}

/// A repo's `.darkmux/` may hold only `darkmux_types::project_files::PROJECT_ENTRIES`; anything else in it is never read.
/// Why: #2998.
fn check_ignored_project_darkmux() -> Check {
    ignored_project_status(darkmux_types::paths::ignored_project_state())
}

/// Every other command refuses to start on one. Why: #2664.
fn check_relative_home() -> Check {
    relative_home_status(darkmux_types::paths::relative_home_problem())
}

fn relative_home_status(problem: Option<String>) -> Check {
    let name = "DARKMUX_HOME".to_string();
    match problem {
        Some(message) => Check { name, status: Status::Fail, message, hint: None },
        None => Check { name, status: Status::Pass, message: "unset or absolute".into(), hint: None },
    }
}

/// `init` and `config set` refuse one too. Why: #3795.
fn check_relative_skills_dir() -> Check {
    relative_skills_dir_status(darkmux_types::config_access::relative_skills_dir_problem())
}

fn relative_skills_dir_status(problem: Option<String>) -> Check {
    let name = "skills source".to_string();
    match problem {
        Some(message) => Check { name, status: Status::Fail, message, hint: None },
        None => Check { name, status: Status::Pass, message: "no override, or an absolute one".into(), hint: None },
    }
}

fn ignored_project_status(state: Option<darkmux_types::paths::IgnoredProjectState>) -> Check {
    let name = "project-local .darkmux".to_string();
    let Some(state) = state else {
        return Check { name, status: Status::Pass, message: "nothing stranded in the working directory".into(), hint: None };
    };
    let listed = state.stranded.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ");
    let hint = match &state.adoptable_dir {
        Some(dir) => format!(
            "to use that directory as the root, run darkmux with DARKMUX_HOME={}; otherwise move what you need to ~/.darkmux (a registry is ~/.darkmux/profiles.json)",
            dir.display()
        ),
        None => "move what you need to ~/.darkmux (a registry is ~/.darkmux/profiles.json) and delete the rest".into(),
    };
    Check {
        name,
        status: Status::Warn,
        message: format!("stranded, darkmux no longer reads a project-local root or registry: {listed}"),
        hint: Some(hint),
    }
}

const RETIRED_ENV_CHECK_NAME: &str = "retired env vars";

/// Why: #340.
fn check_role_tool_vocab_typos() -> Check {
    let roles = match darkmux_crew::loader::load_roles() {
        Ok(rs) => rs,
        Err(e) => {
            return Check {
                name: "role tool-vocab".into(),
                status: Status::Warn,
                message: format!("could not load role manifests: {e:#}"),
                hint: None,
            };
        }
    };

    let mut findings: Vec<(String, Vec<String>)> = Vec::new();
    for role in &roles {
        let unknowns =
            darkmux_crew::dispatch_internal::unknown_role_vocab_tokens(&role.tool_palette);
        if !unknowns.is_empty() {
            findings.push((role.id.clone(), unknowns));
        }
    }
    findings.sort_by(|a, b| a.0.cmp(&b.0));

    if findings.is_empty() {
        return Check {
            name: "role tool-vocab".into(),
            status: Status::Pass,
            message: format!(
                "all {} role manifest(s) use known tool-vocab tokens",
                roles.len()
            ),
            hint: None,
        };
    }

    let summary = findings
        .iter()
        .map(|(role, unknowns)| format!("`{role}`: [{}]", unknowns.join(", ")))
        .collect::<Vec<_>>()
        .join("; ");
    Check {
        name: "role tool-vocab".into(),
        status: Status::Warn,
        message: format!(
            "{} role(s) declare unknown tool-vocab tokens: {summary}",
            findings.len()
        ),
        hint: Some(format!(
            "Edit the offending role manifest(s) — likely typos. Known tokens: {}.",
            darkmux_crew::dispatch_internal::known_role_vocab_csv()
        )),
    }
}

/// A broken chain is a Fail, never a Warn. Why: #163.
fn check_audit_integrity() -> Check {
    let reports = match darkmux_flow::integrity_check_all() {
        Ok(r) => r,
        Err(e) => {
            return Check {
                name: "audit integrity".into(),
                status: Status::Warn,
                message: format!("could not walk audit dir: {e:#}"),
                hint: Some(
                    "Check DARKMUX_AUDIT_DIR or the default `~/.darkmux/audit/` is readable."
                        .into(),
                ),
            };
        }
    };

    if reports.is_empty() {
        let dir = darkmux_flow::audit_dir().display().to_string();
        return no_audit_files_check(darkmux_types::config_access::audit_enabled(), &dir);
    }

    summarize_audit_reports(&reports)
}

/// Why: #3987.
fn no_audit_files_check(audit_enabled: bool, dir: &str) -> Check {
    let hint = if audit_enabled {
        "Nothing has been recorded there yet, or the files were moved or their volume is not mounted. `darkmux flow note --text \"audit check\"` writes a first record; until a file exists, `darkmux flow integrity-check` exits 1."
    } else {
        "AuditFileSink is opt-in: set DARKMUX_AUDIT_DIR to enable a BLAKE3 hash-chained audit log whose edits `darkmux flow integrity-check` detects (absent a full re-chain — the chain is un-anchored), alongside the casual LocalFile sink."
    };
    Check {
        name: "audit integrity".into(),
        status: Status::Warn,
        message: darkmux_flow::no_audit_files_line(audit_enabled, dir),
        hint: Some(hint.into()),
    }
}

fn summarize_audit_reports(reports: &[darkmux_flow::IntegrityReport]) -> Check {
    let broken: Vec<&darkmux_flow::IntegrityReport> =
        reports.iter().filter(|r| !r.chain_valid).collect();
    if !broken.is_empty() {
        let first = broken[0];
        let summary = format!(
            "{}/{} file(s) BROKEN — {}{} ({})",
            broken.len(),
            reports.len(),
            first.path,
            first.break_at_line.map(|n| format!(" at line {n}")).unwrap_or_default(),
            first
                .break_reason
                .clone()
                .unwrap_or_else(|| "no reason captured".into()),
        );
        let unrecognized = first.break_at_line == Some(1) && first.records_checked == 0;
        let hint = if first.break_at_line.is_none() {
            "Nothing in that file was verified, and this is not evidence of editing. Make it a file you can read (its permissions, its disk), then run `darkmux flow integrity-check`."
        } else if unrecognized {
            "A file from before 2.6.0 (or in an unrecognized format), not verified: nothing in it was checked, and this is not evidence of editing. Archive it (move it aside) so a fresh chain starts. Run `darkmux flow integrity-check` for the full per-file breakdown."
        } else {
            "Audit log has been edited or a write was interleaved. Run `darkmux flow integrity-check` for the full per-file breakdown. If tampering is suspected, the chain break locates the affected line; records before that line link consistently, which is evidence they are unmodified — not proof."
        };
        return Check {
            name: "audit integrity".into(),
            status: Status::Fail,
            message: summary,
            hint: Some(hint.into()),
        };
    }

    // Not a break: the set-aside bytes were never in the chain. Why: #3062.
    let torn: Vec<&str> = reports
        .iter()
        .flat_map(|r| r.torn_tails.iter().map(String::as_str))
        .collect();
    let restarted: Vec<&str> = reports.iter().filter(|r| r.chain_restarted).map(|r| r.path.as_str()).collect();
    if !torn.is_empty() || !restarted.is_empty() {
        return torn_or_restarted_check(&torn, &restarted);
    }

    let total_records: u64 = reports.iter().map(|r| r.records_checked).sum();
    Check {
        name: "audit integrity".into(),
        status: Status::Pass,
        // "at this check": verification is a point in time, not a lasting property. Why: #189.
        message: format!(
            "{} file(s), {total_records} record(s), all chains pass the integrity walk at this check{}",
            reports.len(),
            torn_last_lines_note(reports)
        ),
        hint: None,
    }
}

/// Said, never warned about: the only way to clear it would be to edit the audit log. Why: #3737.
fn torn_last_lines_note(reports: &[darkmux_flow::IntegrityReport]) -> String {
    let torn: Vec<&str> = reports.iter().filter(|r| r.torn_last_line.is_some()).map(|r| r.path.as_str()).collect();
    if torn.is_empty() {
        return String::new();
    }
    format!("; the last line of {} day file(s) looks like the start of an interrupted write, or was cut, so it is not verified: {}", torn.len(), torn.join(", "))
}

/// A `restarted` day file was emptied, or had its first line set aside.
fn torn_or_restarted_check(torn: &[&str], restarted: &[&str]) -> Check {
    let restart_note = if restarted.is_empty() {
        String::new()
    } else {
        format!(
            "{} day file(s) restarted their chain, so the verified chain covers only what was written after: {}",
            restarted.len(),
            restarted.join(", ")
        )
    };
    let message = match (torn.is_empty(), restart_note.is_empty()) {
        (true, _) => restart_note,
        (false, true) => format!("{} torn audit tail(s) set aside after an interrupted write: {}", torn.len(), torn.join(", ")),
        (false, false) => format!("{} torn audit tail(s) set aside after an interrupted write ({restart_note}): {}", torn.len(), torn.join(", ")),
    };
    Check {
        name: "audit integrity".into(),
        status: Status::Warn,
        message,
        hint: Some("A write was interrupted mid-line, or a day file was found cut (emptied, whitespace only, or its first line set aside), and the chain continued or started over. Set-aside bytes are in the named sidecar files (an empty restart sidecar means the file was found empty); inspect or delete them once reviewed. The chain check does not detect records removed from the end of a day file.".into()),
    }
}

const UNKNOWN_ACTION_SCAN_DAYS: usize = 7;

/// Contract 5: an unknown action still reads, and is never taken as vocabulary.
fn check_unknown_flow_actions() -> Check {
    let dir = darkmux_types::config_access::flows_dir();
    unknown_flow_actions_check(&darkmux_flow::reader::unknown_actions_in(&dir, UNKNOWN_ACTION_SCAN_DAYS))
}

fn unknown_flow_actions_check(tally: &darkmux_flow::reader::UnknownActions) -> Check {
    let name = "flow action vocabulary".to_string();
    if tally.total() == 0 {
        return Check {
            name,
            status: Status::Pass,
            message: format!("every action in the last {UNKNOWN_ACTION_SCAN_DAYS} day file(s) is one this darkmux knows"),
            hint: None,
        };
    }
    let names: Vec<String> = tally.by_name().iter().map(|(a, n)| format!("{a} ({n})")).collect();
    Check {
        name,
        status: Status::Warn,
        message: format!(
            "{} record(s) in the last {UNKNOWN_ACTION_SCAN_DAYS} day file(s) carry an action this darkmux does not know: {}",
            tally.total(),
            names.join(", ")
        ),
        hint: Some(
            "They read as-is and nothing acts on them. A newer darkmux on this machine or a peer \
             writes actions this build does not know; upgrading this binary names them. A record \
             from a 3.x archive, or of an action a release retired, is unknown here for good: \
             nothing maps an old spelling."
                .into(),
        ),
    }
}

/// The chain walk cannot see a dropped write, so its breadcrumbs are counted for every audited day. Why: #877.
fn check_audit_write_drops() -> Check {
    audit_write_drops_check(&darkmux_flow::dropped_audit_writes())
}

fn audit_write_drops_check(dropped: &[darkmux_flow::DroppedAuditWrites]) -> Check {
    let name = "audit write integrity".to_string();
    if dropped.is_empty() {
        return Check {
            name,
            status: Status::Pass,
            message: "no dropped audit writes recorded over the days the audit trail covers".into(),
            hint: None,
        };
    }
    let total: u64 = dropped.iter().map(|d| d.count).sum();
    let days: Vec<String> = dropped.iter().map(|d| format!("{} ({})", d.day, d.count)).collect();
    Check {
        name,
        status: Status::Warn,
        message: format!(
            "{total} audit write(s) FAILED on {}: the hash chain is INCOMPLETE for those records (the records that were written still link)",
            days.join(", ")
        ),
        hint: Some(
            "An AuditFileSink write failed (audit dir unwritable / ENOSPC / flock contention). \
             Confirm DARKMUX_AUDIT_DIR (or ~/.darkmux/audit) is writable; each dropped record is \
             in that day's flow file as `action=audit.write_failed`. It stays reported, and \
             `darkmux flow integrity-check` exits 3, while the audit trail covers that day; \
             once reviewed, archive the audit files through that day to retire it."
                .into(),
        ),
    }
}

/// Callers discard a failed flow write, so an unwritable dir shows here. A full disk is not probed. Why: #3650.
fn check_flows_dir_writable() -> Check {
    use darkmux_flow::DayFileAccess;
    let today = darkmux_flow::day_utc_now();
    let flows = darkmux_types::config_access::flows_dir();
    let flows_problem = darkmux_flow::day_file_write_problem(&flows, &today, DayFileAccess::Append);
    let audit = darkmux_types::config_access::audit_enabled().then(darkmux_flow::audit_dir);
    let audit_problem = audit.and_then(|dir| darkmux_flow::day_file_write_problem(&dir, &today, DayFileAccess::ReadWrite));
    flows_dir_writable_check(&flows, flows_problem, audit_problem)
}

fn flows_dir_writable_check(dir: &std::path::Path, flows: Option<String>, audit: Option<String>) -> Check {
    let name = "flow records writable".to_string();
    if flows.is_none() && audit.is_none() {
        return Check {
            name,
            status: Status::Pass,
            message: format!("day files can be written under {}", dir.display()),
            hint: None,
        };
    }
    let flows = flows.map(|p| format!("flow records cannot be written under {}: {p}", dir.display()));
    let audit = audit.map(|p| format!("audit records cannot be written: {p}"));
    Check {
        name,
        status: Status::Fail,
        message: [flows, audit].into_iter().flatten().collect::<Vec<_>>().join("; "),
        hint: Some(
            "While this holds, every record to that sink is dropped (for the flows dir, the \
             dispatch bookends included); the work itself still runs. Fix the path or its \
             permissions (a day file left read-only or owned by root by a `sudo darkmux` run \
             counts), or point the dir at a writable one: `darkmux config set dirs.flows <dir>` \
             or `audit.dir` (an exported DARKMUX_FLOWS_DIR or DARKMUX_AUDIT_DIR wins over it)."
                .into(),
        ),
    }
}

const STATE_FILE_PERMS_CHECK_NAME: &str = "state file permissions";

/// Caps the files checked per run, so years of findings cannot slow `doctor`. Why: #2452.
#[cfg(unix)]
const STATE_FILE_SCAN_BUDGET: usize = 2_000;

#[cfg(unix)]
struct ScanRoot {
    label: &'static str,
    path: std::path::PathBuf,
    recursive: bool,
}

/// Never paths: see [`build_state_file_permissions_check`].
#[cfg(unix)]
#[derive(Default)]
struct RootTally {
    checked: usize,
    violations: usize,
    modes: std::collections::BTreeSet<u32>,
    symlinks_skipped: usize,
}

/// A symlink is counted, never followed: a planted one would aim the printed `chmod` outside the store.
/// Why: #2295, #2452.
#[cfg(unix)]
fn check_one_state_file(path: &std::path::Path, tally: &mut RootTally) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(sym_md) = std::fs::symlink_metadata(path) else { return };
    if sym_md.file_type().is_symlink() {
        tally.symlinks_skipped += 1;
        return;
    }
    if !sym_md.file_type().is_file() {
        return;
    }
    tally.checked += 1;
    let mode = sym_md.permissions().mode() & 0o777;
    // Readable by group or other is the criterion; a writable-only 0o620 is not reported. Why: #2452.
    if mode & 0o044 != 0 {
        tally.violations += 1;
        tally.modes.insert(mode);
    }
}

/// Returns `true` when `allowance` ran out mid-walk. A symlinked root is counted and skipped whole.
#[cfg(unix)]
fn scan_state_root(root: &ScanRoot, tally: &mut RootTally, allowance: usize) -> bool {
    let Ok(root_md) = std::fs::symlink_metadata(&root.path) else { return false };
    if root_md.file_type().is_symlink() {
        tally.symlinks_skipped += 1;
        return false;
    }
    if root_md.file_type().is_file() {
        if tally.checked >= allowance {
            return true;
        }
        check_one_state_file(&root.path, tally);
        return false;
    }
    let mut stack = vec![root.path.clone()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            if tally.checked >= allowance {
                return true;
            }
            let Ok(file_type) = entry.file_type() else { continue };
            if file_type.is_symlink() {
                tally.symlinks_skipped += 1;
                continue;
            }
            if file_type.is_dir() {
                if root.recursive {
                    stack.push(entry.path());
                }
                continue;
            }
            if file_type.is_file() {
                check_one_state_file(&entry.path(), tally);
            }
        }
    }
    false
}

#[cfg(unix)]
fn describe_root_violations(label: &str, tally: &RootTally) -> String {
    let modes: Vec<String> = tally.modes.iter().map(|m| format!("{m:o}")).collect();
    let word = if modes.len() == 1 { "mode" } else { "modes" };
    format!("{label} ({}, {word} {})", tally.violations, modes.join(", "))
}

/// Never prints a file name: names are operator content, and a tailnet peer can read this output (#2452).
/// States counts, modes and the fix, never a verdict on exposure (#1839).
#[cfg(unix)]
fn build_state_file_permissions_check(roots: &[ScanRoot], budget: usize) -> Check {
    let mut checked = 0usize;
    let mut violations = 0usize;
    let mut symlinks_skipped = 0usize;
    let mut per_root: Vec<(&'static str, RootTally)> = Vec::new();
    let mut truncated: Vec<&str> = Vec::new();

    // An equal share per root, unspent shares rolling forward, so a large store never hides a later one.
    // Why: #2452.
    let n = roots.len().max(1);
    let share = budget / n;
    let mut carry = budget % n;
    for root in roots {
        let allowance = share + carry;
        let mut tally = RootTally::default();
        if scan_state_root(root, &mut tally, allowance) {
            truncated.push(root.label);
        }
        carry = allowance.saturating_sub(tally.checked);
        checked += tally.checked;
        violations += tally.violations;
        symlinks_skipped += tally.symlinks_skipped;
        if tally.violations > 0 {
            per_root.push((root.label, tally));
        }
    }

    let mut suffix = String::new();
    if !truncated.is_empty() {
        suffix.push_str(&format!(
            " — the {budget}-file scan budget ran out in: {}; those store(s) are not exhaustive",
            truncated.join(", ")
        ));
    }
    if symlinks_skipped > 0 {
        suffix.push_str(&format!(
            "{} {symlinks_skipped} symlink(s) skipped — their targets are not inspected",
            if suffix.is_empty() { " —" } else { ";" }
        ));
    }

    if violations == 0 {
        let status = if truncated.is_empty() {
            Status::Pass
        } else {
            Status::Warn
        };
        return Check {
            name: STATE_FILE_PERMS_CHECK_NAME.into(),
            status,
            message: format!(
                "{checked} darkmux state file(s) checked; none are group- or world-readable{suffix}"
            ),
            hint: None,
        };
    }

    let breakdown: Vec<String> =
        per_root.iter().map(|(label, t)| describe_root_violations(label, t)).collect();
    let message = format!(
        "{violations} of {checked} darkmux state file(s) are group- or world-readable — {}{suffix}",
        breakdown.join(", ")
    );

    let offending_paths: Vec<String> = roots
        .iter()
        .filter(|r| per_root.iter().any(|(label, _)| *label == r.label))
        .map(|r| format!("\"{}\"", r.path.display()))
        .collect();
    let targets = offending_paths.join(" ");
    let hint = Some(format!(
        "darkmux sets the mode only when IT creates a file — one written by an older binary, or \
         loosened by hand afterward, keeps whatever mode it already had. File NAMES are omitted \
         from this report on purpose: `darkmux doctor` output is republished verbatim by the \
         viewer's console lens, and the names in these stores are yours, not darkmux's. List them \
         on this machine, then restrict them:\n  \
         find {targets} -type f \\( -perm -g+r -o -perm -o+r \\) -print\n  \
         find {targets} -type f \\( -perm -g+r -o -perm -o+r \\) -exec chmod go-rwx {{}} +"
    ));

    Check { name: STATE_FILE_PERMS_CHECK_NAME.into(), status: Status::Warn, message, hint }
}

/// A file keeps the mode it was created with, so one from before #2259 may be readable. Why: #2452.
/// A test must pin `DARKMUX_HOME`: two of these roots otherwise resolve to the real `~/.darkmux`.
#[cfg(unix)]
fn check_state_file_permissions() -> Check {
    let roots = vec![
        ScanRoot { label: "hooks outbox", path: darkmux_types::config_access::hooks_outbox_dir(), recursive: false },
        ScanRoot { label: "fleet roster", path: darkmux_types::config_access::fleet_file(), recursive: false },
        ScanRoot { label: "mission/phase state", path: darkmux_crew::loader::missions_dir(), recursive: true },
        ScanRoot { label: "findings", path: darkmux_types::config_access::findings_dir(), recursive: true },
        ScanRoot { label: "mods", path: darkmux_types::config_access::mods_dir(), recursive: true },
        ScanRoot { label: "flow records", path: darkmux_types::config_access::flows_dir(), recursive: false },
    ];
    build_state_file_permissions_check(&roots, STATE_FILE_SCAN_BUDGET)
}

#[cfg(not(unix))]
fn check_state_file_permissions() -> Check {
    not_applicable(STATE_FILE_PERMS_CHECK_NAME, "POSIX file modes only — Windows ACLs are a separate story")
}

/// Never a Warn: a loopback-only daemon needs no token. Why: #881.
fn serve_token_status(token_present: bool) -> (Status, String, Option<String>) {
    if token_present {
        (
            Status::Pass,
            "serve token resolves: fleet work submission requires it (with a verified sender); reads need it only \
             when serve.read_auth is on"
                .into(),
            None,
        )
    } else {
        (
            Status::Pass,
            "no serve token: the daemon is loopback-only and this machine takes and sends no fleet work".into(),
            Some(
                "To take or send fleet work, set ONE shared bearer token on every machine: \
                 `security add-generic-password -U -a \"$USER\" -s darkmux-serve-token -w` (macOS) + \
                 `darkmux config set serve.token_keychain true`, or export DARKMUX_SERVE_TOKEN."
                    .into(),
            ),
        )
    }
}

/// Read auth with no token fails, since `darkmux serve` refuses to start in it. Why: #2988.
fn serve_reads_status(read_auth: bool, token_present: bool) -> (Status, String, Option<String>) {
    match (read_auth, token_present) {
        (false, _) => (
            Status::Pass,
            "open to whatever reaches the daemon, including tailnet peers through `tailscale serve` \
             (serve.read_auth off)"
                .into(),
            Some("To require the serve token for reads from off this machine: `darkmux config set serve.read_auth true`.".into()),
        ),
        (true, true) => (
            Status::Pass,
            "a read not from this machine needs the serve token, proxied requests included (serve.read_auth on)".into(),
            None,
        ),
        (true, false) => (
            Status::Fail,
            "serve.read_auth is on but no serve token resolves: `darkmux serve` refuses to start".into(),
            Some(
                "Store the token: `security add-generic-password -U -a \"$USER\" -s darkmux-serve-token -w` + \
                 `darkmux config set serve.token_keychain true` (or export DARKMUX_SERVE_TOKEN), or \
                 `darkmux config set serve.read_auth false`."
                    .into(),
            ),
        ),
    }
}

/// Named for the state it reports, not for a posture. Why: #1839.
fn check_serve_daemon_token() -> Check {
    let (status, message, hint) = serve_token_status(darkmux_flow::serve_token_present());
    Check { name: "serve daemon token".into(), status, message, hint }
}

fn check_serve_reads() -> Check {
    let (status, message, hint) =
        serve_reads_status(darkmux_types::config_access::serve_read_auth(), darkmux_flow::serve_token_present());
    Check { name: "serve reads".into(), status, message, hint }
}

fn check_utility_model_binding() -> Check {
    let registry = darkmux_profiles::profiles::load_registry(None).ok().map(|l| l.registry);
    // An unmanaged endpoint is described from its entry and never reads `lms ps`. Why: #3207.
    if let Some(c) = registry.as_ref().and_then(utility_endpoint_status) {
        return c;
    }
    let registry_util = registry.as_ref().and_then(|r| r.utility_model_id().map(str::to_string));
    let n_ctx = registry.as_ref().and_then(|r| r.utility_model_n_ctx());
    let loaded = if registry_util.is_some() {
        engine::lmstudio().loaded().ok()
    } else {
        None
    };
    utility_binding_status(registry_util.as_deref(), n_ctx, loaded.as_deref())
}

/// `None` when the binding names no endpoint, or names LM Studio. Why: #3207.
fn utility_endpoint_status(registry: &darkmux_types::ProfileRegistry) -> Option<Check> {
    let name = "utility model".to_string();
    let id = registry.utility_model_id()?;
    let ep = registry.utility_endpoint()?;
    let named = ep.named_id().unwrap_or("(unnamed)").to_string();
    match ep.kind() {
        // Every dispatching preflight refuses this binding. Why: #3698.
        Ok(darkmux_types::EndpointKind::Managed(backend)) if backend.starts_servers() => Some(Check {
            name,
            status: Status::Fail,
            message: darkmux_types::config_enum::utility_on_engine_server(registry)
                .iter()
                .map(|v| format!("utility model `{id}`: {v}"))
                .collect(),
            hint: Some(format!(
                "Radio routing and every dispatch, mission launch and lab run refuse this binding until it is \
                 fixed: drop `endpoint` to run the utility model on LM Studio, or bind it to a `url` endpoint \
                 instead of `{named}`. (#3448, #3698)"
            )),
        }),
        Ok(darkmux_types::EndpointKind::Managed(_)) => None,
        Ok(darkmux_types::EndpointKind::Unmanaged) => {
            let window = match registry.utility_model_n_ctx() {
                Some(n) => format!("n_ctx {n}"),
                None => "no window declared".to_string(),
            };
            Some(Check {
                name,
                status: Status::Pass,
                message: format!(
                    "utility model `{id}` runs on endpoint `{named}` ({}), which darkmux does not manage: \
                     radio routing and compaction are sent there with the bare id, and nothing is loaded ({window})",
                    ep.host().unwrap_or_else(|| "no host".to_string())
                ),
                hint: registry.utility_model_n_ctx().is_none().then(|| {
                    format!(
                        "Declare the window the endpoint serves, so a compaction payload is bounded by it rather \
                         than by the work model's: `\"internal\": {{ \"utility\": {{ \"id\": \"{id}\", \"n_ctx\": N, \
                         \"endpoint\": \"{named}\" }} }}`. (#3207)"
                    )
                }),
            })
        }
        Err(e) => Some(Check {
            name,
            status: Status::Fail,
            message: format!("utility model `{id}` names endpoint `{named}`, which cannot be used: {e}"),
            hint: Some(
                "Radio routing and every dispatch that compacts refuse this binding until it is fixed: define the \
                 endpoint under `endpoints`, fix its id, or drop `endpoint` to run the utility model on LM Studio. (#3207)"
                    .into(),
            ),
        }),
    }
}

/// `loaded` is `None` when `lms ps` could not be queried.
fn utility_binding_status(
    registry_util: Option<&str>,
    n_ctx: Option<u32>,
    loaded: Option<&[darkmux_types::LoadedModel]>,
) -> Check {
    let name = "utility model".to_string();
    let Some(id) = registry_util else {
        return Check {
            name,
            // Warn, not Pass: the default view hides a Pass, and here no dispatch compacts. Why: #2604.
            status: Status::Warn,
            message: "no machine utility model registered; compaction is OFF for every \
                      dispatch on this machine (no runtime fallback since #2571)"
                .into(),
            hint: Some(
                "No action needed for compaction if you are deliberately running without it; radio and ACP routing NEED this binding (a message cannot be routed without a utility model). To set it: register a small fast model as this machine's utility model in ~/.darkmux/profiles.json: `\"internal\": { \"utility\": { \"id\": \"<model-id>\", \"n_ctx\": <window> } }`. It serves compaction and radio routing for every role, decoupled from your profiles, and is never selectable for a task. (#590, #2571, #2914)".into(),
            ),
        };
    };
    match loaded {
        None => Check {
            name,
            status: Status::Warn,
            message: format!(
                "utility model `{id}` registered; couldn't query LMStudio to confirm it's loaded"
            ),
            hint: Some("Start LMStudio and ensure `lms ps` returns successfully.".into()),
        },
        Some(models) => utility_residency_status(id, n_ctx, models),
    }
}

/// Contract 4: `decide_preflight` owns the rule, and a copy darkmux did not load is never used.
fn utility_residency_status(id: &str, n_ctx: Option<u32>, models: &[darkmux_types::LoadedModel]) -> Check {
    use darkmux_crew::dispatch_internal::{decide_preflight, PreflightDecision};
    let want = n_ctx.unwrap_or(0);
    match decide_preflight(id, None, want, models) {
        PreflightDecision::Reuse { identifier, resident_ctx } => utility_loaded(id, &identifier, resident_ctx, n_ctx),
        PreflightDecision::Reload { stale_identifier, stale_ctx } => {
            utility_undersized(id, &stale_identifier, stale_ctx, want)
        }
        PreflightDecision::LoadFresh { foreign_identifier: Some(foreign) } => {
            let ctx = models.iter().find(|m| m.identifier == foreign).map_or(0, |m| m.context);
            utility_foreign(id, &foreign, ctx, n_ctx)
        }
        PreflightDecision::LoadFresh { foreign_identifier: None } => utility_not_loaded(id, n_ctx),
    }
}

fn utility_load_command(id: &str, n_ctx: Option<u32>) -> String {
    let window = n_ctx.map_or_else(|| "<window>".to_string(), |n| n.to_string());
    namespaced_load_command(id, &window, &darkmux_gestalt::namespaced_identifier(id, None))
}

/// Contract 4: a bare `lms load` makes a copy darkmux never uses.
fn namespaced_load_command(model_id: &str, window: &str, identifier: &str) -> String {
    format!("lms load {} --context-length {window} --identifier {identifier}", darkmux_gestalt::bare_model_key(model_id))
}

fn profile_model_load_command(pm: &darkmux_types::ProfileModel) -> String {
    let window = pm.n_ctx.map_or_else(|| "<n_ctx>".to_string(), |n| n.to_string());
    namespaced_load_command(&pm.id, &window, &darkmux_profiles::ownership::namespaced_identifier(pm))
}

/// Contract 4: `decide_preflight` is the one owner of the rule.
fn preflight_for(
    pm: &darkmux_types::ProfileModel,
    loaded: &[darkmux_types::LoadedModel],
) -> darkmux_crew::dispatch_internal::PreflightDecision {
    darkmux_crew::dispatch_internal::decide_preflight(&pm.id, pm.identifier.as_deref(), pm.n_ctx.unwrap_or(0), loaded)
}

fn darkmux_reuses(pm: &darkmux_types::ProfileModel, loaded: &[darkmux_types::LoadedModel]) -> bool {
    matches!(preflight_for(pm, loaded), darkmux_crew::dispatch_internal::PreflightDecision::Reuse { .. })
}

/// `0` is a window `lms ps` did not report.
fn reported_ctx(ctx: u64) -> String {
    if ctx == 0 {
        "an unreported n_ctx".to_string()
    } else {
        format!("n_ctx {ctx}")
    }
}

fn utility_loaded(id: &str, identifier: &str, resident_ctx: u64, n_ctx: Option<u32>) -> Check {
    let declared = n_ctx.map_or_else(|| "no window declared".to_string(), |n| format!("the binding declares {n}"));
    Check {
        name: "utility model".into(),
        status: Status::Pass,
        message: format!(
            "utility model `{id}` registered and loaded as `{identifier}` at {} ({declared})",
            reported_ctx(resident_ctx)
        ),
        hint: bare_binding_window_hint(id, n_ctx),
    }
}

fn utility_undersized(id: &str, stale: &str, stale_ctx: u64, want: u32) -> Check {
    Check {
        name: "utility model".into(),
        status: Status::Warn,
        message: format!(
            "utility model `{id}` is loaded as `{stale}` at {}, below the binding's {want}: the next job that \
             uses it unloads that instance and loads it again at {want}",
            reported_ctx(stale_ctx)
        ),
        hint: Some(format!(
            "No action needed: compaction and radio routing reload it themselves. To pay that now: `lms unload \
             {stale}`, then `{}`. (contract 4)",
            utility_load_command(id, Some(want))
        )),
    }
}

fn utility_foreign(id: &str, foreign: &str, ctx: u64, n_ctx: Option<u32>) -> Check {
    let key = darkmux_gestalt::bare_model_key(id);
    Check {
        name: "utility model".into(),
        status: Status::Warn,
        message: format!(
            "utility model `{id}` is loaded only as `{foreign}` ({}), a copy darkmux did not load and never uses: \
             the next job that uses it loads `{}` beside it",
            reported_ctx(ctx),
            darkmux_gestalt::namespaced_identifier(key, None)
        ),
        hint: Some(format!(
            "No action needed: compaction and radio routing load darkmux's own instance themselves and leave \
             `{foreign}` alone. To pay that load now: `{}`. If you loaded `{foreign}` only for darkmux, `lms unload \
             {foreign}` frees its memory. (contract 4)",
            utility_load_command(id, n_ctx)
        )),
    }
}

fn utility_not_loaded(id: &str, n_ctx: Option<u32>) -> Check {
    Check {
        name: "utility model".into(),
        status: Status::Warn,
        message: format!("utility model `{id}` registered but NOT loaded"),
        // A dispatch loads the compactor itself, so a load by hand only moves the cost earlier. Why: #1616.
        hint: Some(format!(
            "No verb needs this loaded first: the binding names the model darkmux's own jobs run on (compaction, and radio/ACP routing since #2914), and every path that uses it self-loads it at the binding's `n_ctx` under the `darkmux:` namespace (#1616). Loading it by hand just pays that cost now instead of during the first dispatch or route; if you do, keep the namespace and the context: `{}`: since a bare `lms load` creates a resident darkmux won't reuse and `machine eject` can't reclaim. (#590, #1616, #1675, #2914)",
            utility_load_command(id, n_ctx)
        )),
    }
}

/// With none, compaction uses the primary's window and radio routing a fixed 16K. Why: #2914.
fn bare_binding_window_hint(id: &str, n_ctx: Option<u32>) -> Option<String> {
    n_ctx.is_none().then(|| {
        format!(
            "Declare the utility model's window once, in the binding: `\"internal\": {{ \"utility\": \
             {{ \"id\": \"{id}\", \"n_ctx\": <window> }} }}`. Without it, compaction loads the model at \
             the primary's window and radio routing at 16384, each saying so at dispatch time. (#2914)"
        )
    })
}

/// Such an entry looks like a work model, but its `n_ctx` does nothing. Why: #2914.
fn check_utility_model_in_profiles() -> Check {
    match darkmux_profiles::profiles::load_registry(None) {
        Ok(l) => utility_in_profiles_status(&l.registry),
        Err(_) => Check {
            name: "utility model in profiles".into(),
            status: Status::Warn,
            message: "the profile registry did not load (see the `profile registry` row): can't check whether a profile lists the utility model".into(),
            hint: None,
        },
    }
}

fn utility_in_profiles_status(registry: &darkmux_types::ProfileRegistry) -> Check {
    let name = "utility model in profiles".to_string();
    let Some(utility) = registry.utility_model_id() else {
        return Check { name, status: Status::Pass, message: "no machine utility model registered".into(), hint: None };
    };
    let bare = |id: &str| darkmux_gestalt::bare_model_key(id).to_string();
    let utility_key = bare(utility);
    let mut offenders: Vec<(String, Option<u32>)> = registry
        .profiles
        .iter()
        .filter_map(|(profile_name, profile)| {
            // A hosted model sharing the id is served elsewhere, so it is no leftover. Why: #2914.
            profile
                .models
                .iter()
                .find(|m| m.is_managed() && bare(&m.id) == utility_key)
                .map(|m| (profile_name.clone(), m.n_ctx))
        })
        .collect();
    offenders.sort();
    if offenders.is_empty() {
        return Check {
            name,
            status: Status::Pass,
            message: format!("no profile lists the utility model `{utility}`; profiles hold work models only"),
            hint: None,
        };
    }
    let listed: Vec<String> = offenders
        .iter()
        .map(|(p, n)| match n {
            Some(n) => format!("{p} (n_ctx {n})"),
            None => p.clone(),
        })
        .collect();
    let window = match (registry.utility_model_n_ctx(), offenders.iter().filter_map(|(_, n)| *n).max()) {
        (Some(declared), _) => format!("The binding already declares n_ctx {declared}"),
        (None, Some(largest)) => format!(
            "Move the window into the binding: `\"internal\": {{ \"utility\": {{ \"id\": \"{utility}\", \
             \"n_ctx\": {largest} }} }}` (the largest a profile declared for it)"
        ),
        (None, None) => format!(
            "Declare its window in the binding: `\"internal\": {{ \"utility\": {{ \"id\": \"{utility}\", \
             \"n_ctx\": <window> }} }}`"
        ),
    };
    Check {
        name,
        status: Status::Warn,
        message: format!(
            "profile{} list{} the utility model `{utility}` as a work model: {}",
            if offenders.len() == 1 { "" } else { "s" },
            if offenders.len() == 1 { "s" } else { "" },
            listed.join(", ")
        ),
        hint: Some(format!(
            "A task never runs on the utility model (#2914), so these entries are inert and their \
             n_ctx is ignored; the window comes from `internal.utility` alone. {window}, then remove \
             `{utility}` from each profile's `models[]` in ~/.darkmux/profiles.json. A profile with \
             no other model needs a work model added."
        )),
    }
}

/// Routing runs on the utility model, so a `role_profiles.radio-router` binding does nothing. Why: #2914.
fn check_removed_radio_router_staffing() -> Check {
    let role_binding = darkmux_types::config_access::role_profile("radio-router");
    removed_radio_router_staffing_status(role_binding.as_deref())
}

fn removed_radio_router_staffing_status(role_binding: Option<&str>) -> Check {
    let name = "radio router staffing (removed)".to_string();
    let Some(profile) = role_binding else {
        return Check { name, status: Status::Pass, message: "not present".into(), hint: None };
    };
    let paths = darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser);
    Check {
        name,
        status: Status::Warn,
        message: format!(
            "config.json binds `role_profiles.radio-router` to `{profile}`: the router has no profile; \
             delete the `radio-router` entry from the `role_profiles` block in {} by hand",
            home_display(&paths.config)
        ),
        hint: Some(format!(
            "Since 5.0 (#2914) radio routing runs on the machine's utility model, declared once as \
             `internal.utility` in {} (with its `n_ctx`), never on a profile. \
             This binding has no effect; a profile that existed only for the router can \
             be deleted. The answering seat is still staffed by `radio.answerer_profile` / \
             `role_profiles.radio-host`.",
            home_display(&paths.profiles)
        )),
    }
}

/// While one is resident, `machine.state` stays unknown. Read from the ledger, never re-derived. Why: #1819.
fn check_unpriceable_residents() -> Check {
    let ledger = darkmux_profiles::engine::local().ledger();
    resident_pricing_status(&ledger.residents_read, &ledger.messages, &ledger.models)
}

/// Never "every resident model is priceable" without a list: a failed read warns. Why: #3616.
fn resident_pricing_status(
    read: &darkmux_profiles::model_ledger::ResidentsRead,
    messages: &[darkmux_profiles::model_ledger::LedgerMessage],
    models: &[darkmux_profiles::model_ledger::ModelRow],
) -> Check {
    use darkmux_profiles::model_ledger::ResidentsRead;
    match read {
        ResidentsRead::Listed => unpriceable_residents_status(models),
        ResidentsRead::NotReported(why) => not_applicable("resident pricing", why),
        ResidentsRead::Unknown => residents_unknown_status(messages),
    }
}

fn residents_unknown_status(messages: &[darkmux_profiles::model_ledger::LedgerMessage]) -> Check {
    use darkmux_profiles::model_ledger::Severity;
    let why: Vec<&str> = messages.iter().filter(|m| m.severity != Severity::Info).map(|m| m.text.as_str()).collect();
    Check {
        name: "resident pricing".into(),
        status: Status::Warn,
        message: format!("could not read the resident models, so their pricing is not checked: {}", why.join("; ")),
        hint: Some("`darkmux machine resources` shows the same ledger and every message behind it.".into()),
    }
}

fn unpriceable_residents_status(models: &[darkmux_profiles::model_ledger::ModelRow]) -> Check {
    let name = "resident pricing".to_string();
    let unpriceable: Vec<&str> = models
        .iter()
        // A server darkmux started is priced by measuring it, and this fix is about weights files. Why: #3450.
        .filter(|m| m.potential_bytes.is_none() && m.server.is_none())
        .map(|m| m.model_key.as_str())
        .collect();
    if unpriceable.is_empty() {
        return Check {
            name,
            status: Status::Pass,
            message: "every resident model is priceable (measured arch facts or the #1819 size-based estimate)".into(),
            hint: None,
        };
    }
    Check {
        name,
        status: Status::Warn,
        message: format!(
            "{} resident model(s) genuinely unpriceable — no readable config.json, no readable GGUF header, AND no catalog size, so even the size-based estimate has nothing to work from: {} — the machine's fit verdict stays UNKNOWN while any of these are loaded",
            unpriceable.len(),
            unpriceable.join(", ")
        ),
        hint: Some(
            "darkmux tried a config.json, then the GGUF header, then a catalog-size estimate — none of the three had anything to work from. A corrupt/truncated download, an ambiguous multi-file GGUF directory (no unambiguous -00001-of- shard to read), or an unusual weights format neither reader understands are the likely causes. If an MLX build of the same model exists (check the LMStudio catalog for a `-mlx`/`-bit` variant), load that instead — MLX builds ship a config.json and price normally. Otherwise this resident's commitment is invisible to the machine page's totals and its fit verdict for the whole machine stays UNKNOWN for as long as it's loaded.".into(),
        ),
    }
}

/// Names a stranded `darkmux:` resident, never unloads it. Matches identity only: one loaded below its
/// declared `n_ctx` still passes. Why: #1944.
fn check_unreachable_darkmux_residents() -> Check {
    let (registry, registry_path) = match darkmux_profiles::profiles::load_registry(None) {
        Ok(r) => (r.registry, r.path),
        Err(_) => {
            return Check {
                name: "unreachable residents".into(),
                status: Status::Warn,
                message: "the profile registry did not load (see the `profile registry` row): can't check resident reachability".into(),
                hint: None,
            };
        }
    };
    // No darkmux resident can exist without LM Studio. Why: #3207.
    if !registry.needs_lmstudio() {
        return lmstudio_unneeded_check("unreachable residents");
    }
    let loaded = match engine::lmstudio().loaded() {
        Ok(l) => l,
        Err(_) => {
            return Check {
                name: "unreachable residents".into(),
                status: Status::Warn,
                message: "could not enumerate loaded models".into(),
                hint: None,
            };
        }
    };
    unreachable_residents_status(&loaded, &registry, &registry_path)
}

fn unreachable_residents_status(
    loaded: &[darkmux_types::LoadedModel],
    registry: &darkmux_types::ProfileRegistry,
    registry_path: &std::path::Path,
) -> Check {
    let name = "unreachable residents".to_string();

    let mut addressable: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for profile in registry.profiles.values() {
        for m in &profile.models {
            addressable.insert(darkmux_profiles::ownership::namespaced_identifier(m));
        }
    }
    if let Some(util_id) = registry.utility_model_id() {
        // `internal.utility` holds a bare id, but it is loaded under its namespaced form. Why: #590.
        let util_pm = darkmux_types::ProfileModel { id: util_id.to_string(), ..Default::default() };
        addressable.insert(darkmux_profiles::ownership::namespaced_identifier(&util_pm));
    }

    let unreachable: Vec<&str> = loaded
        .iter()
        .filter(|l| darkmux_profiles::ownership::is_darkmux_owned(&l.identifier))
        .filter(|l| !addressable.contains(&l.identifier))
        .map(|l| l.identifier.as_str())
        .collect();

    if unreachable.is_empty() {
        return Check {
            name,
            status: Status::Pass,
            message: "every darkmux-owned resident is addressable by some profile".into(),
            hint: None,
        };
    }

    // A resident from a quarantined profile would otherwise read as a true orphan. Why: #1944.
    let quarantine_note = if registry.quarantined.is_empty() {
        String::new()
    } else {
        format!(
            " Note: {} registry entr{} {} currently quarantined (failed to parse: see the profile-registry check): {}. If one of the residents above was loaded from a quarantined profile, or a profile naming a quarantined endpoint, it may simply be waiting on that entry to be fixed, not genuinely orphaned.",
            registry.quarantined.len(),
            if registry.quarantined.len() == 1 { "y" } else { "ies" },
            if registry.quarantined.len() == 1 { "is" } else { "are" },
            registry
                .quarantined
                .iter()
                .map(|q| format!("{} \"{}\"", q.kind, q.name))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };

    Check {
        name,
        status: Status::Warn,
        message: format!(
            "{} darkmux-owned resident(s) unreachable — no profile in this registry declares them right now: {}",
            unreachable.len(),
            unreachable.join(", ")
        ),
        hint: Some(format!(
            "darkmux never auto-unloads a resident outside a reconcile it's already planning (operator sovereignty, #44). A reconcile pass DOES evict a darkmux-owned orphan like this — but only on the next dispatch that reaches it, and only through THIS same registry (this registry was loaded from {}). To reclaim the RAM now rather than wait: `lms unload <identifier>` for each one listed (e.g. `lms unload {}`), or `darkmux machine eject` to sweep every darkmux-owned resident if nothing is running. This is usually a leftover from a superseded profile version or review-staffing seat — no data loss either way.{}",
            home_display(registry_path),
            unreachable[0],
            quarantine_note
        )),
    }
}

/// An unmapped role is no finding: it falls back to `default_profile`. Why: #1475.
fn check_role_profiles() -> Check {
    let map = darkmux_types::config_access::role_profiles();
    if map.is_empty() {
        return role_profiles_status(
            &map,
            &std::collections::BTreeMap::new(),
            &std::collections::BTreeSet::new(),
            &std::collections::BTreeSet::new(),
        );
    }
    // A binding on a role id that does not exist is flagged too. Why: #1547.
    let known_roles: std::collections::BTreeSet<String> = match darkmux_crew::loader::load_roles() {
        Ok(roles) => roles.into_iter().map(|r| r.id).collect(),
        Err(e) => {
            return Check {
                name: "role profiles".into(),
                status: Status::Warn,
                message: format!("can't verify the role->profile map (role library load failed: {e})"),
                hint: Some("Fix the role library (`darkmux role list`), then re-run.".into()),
            };
        }
    };
    match profiles::load_registry(None) {
        Ok(l) => {
            // A quarantined profile needs its entry fixed; an absent one needs adding. Why: #1475.
            let quarantined: std::collections::BTreeSet<String> = l
                .registry
                .quarantined
                .iter()
                .filter(|q| q.kind == darkmux_types::QuarantinedEntryKind::Profile)
                .map(|q| q.name.clone())
                .collect();
            role_profiles_status(&map, &l.registry.profiles, &quarantined, &known_roles)
        }
        Err(e) => Check {
            name: "role profiles".into(),
            status: Status::Warn,
            message: format!("can't verify the role->profile map (profile registry load failed: {e:#})"),
            hint: Some("Fix the profile registry (`darkmux doctor` profile-registry check), then re-run.".into()),
        },
    }
}

fn check_radio_peer_seat() -> Check {
    let mut seats = Vec::new();
    if let Some(reference) = darkmux_types::config_access::radio_answerer_profile() {
        seats.push(("radio.answerer_profile".to_string(), reference));
    }
    if let Some(reference) = darkmux_types::config_access::role_profile("radio-host") {
        seats.push(("role_profiles.radio-host".to_string(), reference));
    }
    let needs_roster = seats.iter().any(|(_, reference)| {
        darkmux_types::profile_address::ProfileAddress::parse(reference).map_or(true, |a| a.machine.is_some())
    });
    if !needs_roster {
        return radio_peer_seat_status(&seats, &std::collections::BTreeSet::new());
    }
    let mut known: std::collections::BTreeSet<String> = match darkmux_fleet::load_roster() {
        Ok(roster) => roster.machines.into_keys().collect(),
        Err(e) => {
            return Check {
                name: "radio peer seat".into(),
                status: Status::Warn,
                message: format!("can't verify the answering seat's machine (the fleet roster did not load: {e:#})"),
                hint: Some("Fix the roster file (`darkmux machine list`), then re-run.".into()),
            };
        }
    };
    known.extend(darkmux_flow::resolve_machine_id());
    radio_peer_seat_status(&seats, &known)
}

/// Only a well-formed `<profile>@<machine>` is judged; `role_profiles` reports a malformed one. Why: #3005.
fn radio_peer_seat_status(seats: &[(String, String)], known_machines: &std::collections::BTreeSet<String>) -> Check {
    let name = "radio peer seat".to_string();
    let unknown: Vec<String> = seats
        .iter()
        .filter_map(|(source, reference)| {
            let machine = darkmux_types::profile_address::ProfileAddress::parse(reference).ok()?.machine?;
            let known = known_machines.iter().any(|k| darkmux_fleet::same_machine(k, &machine));
            (!known).then(|| format!("{source} = `{reference}` names machine `{machine}`"))
        })
        .collect();
    if unknown.is_empty() {
        return Check { name, status: Status::Pass, message: "no radio answering seat names an unknown machine".into(), hint: None };
    }
    Check {
        name,
        status: Status::Warn,
        message: format!("{}, which is not in this machine's fleet roster", unknown.join("; ")),
        hint: Some(
            "The answering seat is sent to that machine, so every question fails until it is reachable. \
             Add it with `darkmux machine add <id> <address>`, or correct the machine name in the seat."
                .into(),
        ),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FleetRoute {
    source: String,
    role: String,
    address: String,
}

/// An address naming `local` runs here, so there is no peer to ask. Why: #3009.
fn fleet_routes(
    answerer: Option<String>,
    bindings: &std::collections::BTreeMap<String, String>,
    local: Option<&str>,
) -> Vec<FleetRoute> {
    let written = answerer
        .map(|a| ("radio.answerer_profile".to_string(), "radio-host".to_string(), a))
        .into_iter()
        .chain(bindings.iter().map(|(role, a)| (format!("role_profiles.{role}"), role.clone(), a.clone())));
    written
        .filter(|(_, _, address)| {
            darkmux_types::profile_address::ProfileAddress::parse(address)
                .ok()
                .and_then(|a| a.machine)
                .is_some_and(|m| !local.is_some_and(|l| darkmux_fleet::same_machine(l, &m)))
        })
        .map(|(source, role, address)| FleetRoute { source, role, address })
        .collect()
}

fn refusal_word(code: darkmux_fleet::RefusalCode) -> String {
    serde_json::to_value(code).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_else(|| "unknown".into())
}

fn route_finding(route: &FleetRoute, check: &darkmux_fleet::ReadOnlyCheck) -> (bool, String) {
    use darkmux_fleet::{CheckOutcome, EndpointClass, ReadOnlyCheck, SeatOutlook};
    let head = format!("{} = `{}`", route.source, route.address);
    let outcome = match check {
        ReadOnlyCheck::NotPinned { machine } => {
            return (
                false,
                format!(
                    "{head}: not pinned yet: the first `dispatch` or radio answer to {machine} pins its node \
                     (doctor does not pin, and sent nothing to it)"
                ),
            )
        }
        ReadOnlyCheck::Asked(outcome) => outcome,
    };
    match outcome {
        CheckOutcome::Routable { profile, report } => {
            let endpoint = match report.endpoint {
                EndpointClass::Managed => "managed",
                EndpointClass::Unmanaged => "unmanaged",
                EndpointClass::Unknown => "endpoint unknown",
            };
            let seat = match report.seat {
                SeatOutlook::Free => "seat free",
                SeatOutlook::WouldQueue => "seat busy, a run would queue",
                SeatOutlook::Unknown => "seat unknown",
            };
            (true, format!("{head}: the receiver would run role {} on {profile} ({endpoint}; {seat})", route.role))
        }
        CheckOutcome::Refused { code, reason } => {
            (false, format!("{head}: refused by the receiver ({}): {reason}", refusal_word(*code)))
        }
        CheckOutcome::Unanswered { detail } => (false, format!("{head}: the receiver could not be asked: {detail}")),
    }
}

/// A Warn, never a Fail: doctor does not depend on a peer being up. Why: #3009.
fn fleet_routes_status(results: &[(FleetRoute, darkmux_fleet::ReadOnlyCheck)]) -> Check {
    let name = "fleet routes".to_string();
    if results.is_empty() {
        return Check {
            name,
            status: Status::Pass,
            message: "no role binding or radio seat is addressed to a fleet peer".into(),
            hint: None,
        };
    }
    let findings: Vec<(bool, String)> = results.iter().map(|(r, o)| route_finding(r, o)).collect();
    let message = findings.iter().map(|(_, m)| m.as_str()).collect::<Vec<_>>().join("; ");
    if findings.iter().all(|(ok, _)| *ok) {
        return Check { name, status: Status::Pass, message, hint: None };
    }
    Check {
        name,
        status: Status::Warn,
        message,
        hint: Some(
            "Each route was checked with its receiver, which runs the same gates a real job meets and \
             answers without running anything. Its sentence above names the fix: on the receiver, \
             `darkmux machine trust` for a sender it does not list or a role or profile it does not \
             grant; or fix the address, the fleet token, or the receiver's listener."
                .into(),
        ),
    }
}

fn check_fleet_routes() -> Check {
    let routes = fleet_routes(
        darkmux_types::config_access::radio_answerer_profile(),
        &darkmux_types::config_access::role_profiles(),
        darkmux_flow::resolve_machine_id().as_deref(),
    );
    let results: Vec<(FleetRoute, darkmux_fleet::ReadOnlyCheck)> = std::thread::scope(|s| {
        let asked: Vec<_> = routes
            .into_iter()
            .map(|r| {
                s.spawn(move || {
                    let outcome = darkmux_fleet::check_route_read_only(&r.address, &r.role, None);
                    (r, outcome)
                })
            })
            .collect();
        asked.into_iter().filter_map(|h| h.join().ok()).collect()
    });
    fleet_routes_status(&results)
}

/// The peer's registry defines the profile, not this one. Why: #3005.
fn is_peer_binding(role: &str, profile: &str) -> bool {
    role == "radio-host"
        && darkmux_types::profile_address::ProfileAddress::parse(profile).is_ok_and(|a| a.machine.is_some())
}

#[derive(Default)]
struct BindingSort<'a> {
    unknown_role_pairs: Vec<(&'a String, &'a String)>,
    quarantined_pairs: Vec<(&'a String, &'a String)>,
    undefined_pairs: Vec<(&'a String, &'a String)>,
}

fn sort_role_bindings<'a>(
    map: &'a std::collections::BTreeMap<String, String>,
    known_profiles: &std::collections::BTreeMap<String, darkmux_types::Profile>,
    quarantined: &std::collections::BTreeSet<String>,
    known_roles: &std::collections::BTreeSet<String>,
) -> BindingSort<'a> {
    let mut sorted = BindingSort::default();
    for (role, profile) in map.iter() {
        if !known_roles.contains(role.as_str()) {
            sorted.unknown_role_pairs.push((role, profile));
            continue;
        }
        if known_profiles.contains_key(profile.as_str()) || is_peer_binding(role, profile) {
            continue; // both halves defined + healthy, or the profile lives on a fleet peer
        }
        if quarantined.contains(profile.as_str()) {
            sorted.quarantined_pairs.push((role, profile));
        } else {
            sorted.undefined_pairs.push((role, profile));
        }
    }
    sorted
}

/// The role is checked first: when it does not exist, the profile does not matter. Why: #1547.
fn role_profiles_status(
    map: &std::collections::BTreeMap<String, String>,
    known_profiles: &std::collections::BTreeMap<String, darkmux_types::Profile>,
    quarantined: &std::collections::BTreeSet<String>,
    known_roles: &std::collections::BTreeSet<String>,
) -> Check {
    let name = "role profiles".to_string();
    if map.is_empty() {
        return Check {
            name,
            status: Status::Pass,
            message: "no role->profile bindings configured; unmapped roles use default_profile".into(),
            hint: Some(
                "Optional: bind a role to a profile with `darkmux config set role_profiles.<role> <profile>` (e.g. `role_profiles.coder qwen35b`). Profiles stay role-agnostic; the map welds a role to one on this machine. (#1475)".into(),
            ),
        };
    }
    let BindingSort { unknown_role_pairs, quarantined_pairs, undefined_pairs } =
        sort_role_bindings(map, known_profiles, quarantined, known_roles);
    if unknown_role_pairs.is_empty() && quarantined_pairs.is_empty() && undefined_pairs.is_empty() {
        return Check {
            name,
            status: Status::Pass,
            message: format!(
                "{} role->profile binding{} — all name a real role and a defined profile",
                map.len(),
                if map.len() == 1 { "" } else { "s" }
            ),
            hint: None,
        };
    }
    let fmt_pairs = |pairs: &[(&String, &String)]| {
        pairs
            .iter()
            .map(|(role, profile)| format!("{role} -> {profile}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut msg_parts: Vec<String> = Vec::new();
    let mut hint_parts: Vec<String> = Vec::new();
    if !unknown_role_pairs.is_empty() {
        msg_parts.push(format!(
            "binding{} on an unknown role id: {}",
            if unknown_role_pairs.len() == 1 { "" } else { "s" },
            fmt_pairs(&unknown_role_pairs)
        ));
        hint_parts.push(
            "Check the role id against `darkmux role list` — a binding on a role id that doesn't exist can never resolve, no matter what profile it names.".into(),
        );
    }
    if !undefined_pairs.is_empty() {
        msg_parts.push(format!(
            "binding{} to an undefined profile: {}",
            if undefined_pairs.len() == 1 { "" } else { "s" },
            fmt_pairs(&undefined_pairs)
        ));
        hint_parts.push(
            "Point each undefined binding at a profile in `darkmux profile list`, or add the profile to profiles.json — `darkmux config set role_profiles.<role> <profile>`.".into(),
        );
    }
    if !quarantined_pairs.is_empty() {
        msg_parts.push(format!(
            "binding{} to a quarantined profile: {}",
            if quarantined_pairs.len() == 1 { "" } else { "s" },
            fmt_pairs(&quarantined_pairs)
        ));
        hint_parts.push(
            "A quarantined target IS in profiles.json but its entry failed to parse — fix the profile entry (see the profile-registry check), don't re-point the binding.".into(),
        );
    }
    hint_parts.push(
        "Until fixed, resolving that role errors (it does NOT silently fall back to default_profile). (#1475)".into(),
    );
    Check {
        name,
        status: Status::Warn,
        message: format!("role->profile {}", msg_parts.join("; ")),
        hint: Some(hint_parts.join(" ")),
    }
}

/// Flow records, presence and the fleet roster all key on this one name. Why: #2924.
fn check_machine_id_resolution() -> Check {
    use darkmux_flow::MachineIdSource;
    match darkmux_flow::resolve_machine_id_with_source() {
        Some((id, MachineIdSource::Env)) => Check {
            name: "machine_id".into(),
            status: Status::Pass,
            message: format!("`{id}` (from DARKMUX_MACHINE_ID env)"),
            hint: None,
        },
        Some((id, MachineIdSource::Config)) => Check {
            name: "machine_id".into(),
            status: Status::Pass,
            message: format!("`{id}` (from config.json machine_id)"),
            hint: None,
        },
        Some((id, MachineIdSource::Hostname)) => Check {
            name: "machine_id".into(),
            status: Status::Pass,
            message: format!("`{id}` (from hostname)"),
            hint: Some(
                "Set a logical fleet name (e.g. `studio`, `mini-1`) with `darkmux config set machine_id <name>`: this name is what flow records, presence and the fleet roster all join on, and an operator-chosen one survives a hostname change.".into(),
            ),
        },
        None => Check {
            name: "machine_id".into(),
            status: Status::Warn,
            message: "could not resolve a machine_id — flow records will lack machine provenance".into(),
            hint: Some(
                "Set a logical fleet name with `darkmux config set machine_id <name>` (e.g. `studio`, `mini-1`), or install `hostname(1)` on PATH.".into(),
            ),
        },
    }
}

/// A job naming a hardware uid never falls back to the machine name. The uid is never printed. Why: #3065.
fn machine_uid_check(uid: Option<&str>) -> Check {
    match uid {
        Some(_) => Check {
            name: "machine uid".into(),
            status: Status::Pass,
            message: "this machine's hardware uid is readable".into(),
            hint: None,
        },
        None => Check {
            name: "machine uid".into(),
            status: Status::Warn,
            message: "this machine's own hardware uid is unreadable, so fleet jobs that name a hardware uid are refused here (misaddressed)".into(),
            hint: Some(
                "The uid is read from the platform (`ioreg` on macOS); check that it runs and reports IOPlatformUUID. Jobs addressed by machine name alone are still accepted.".into(),
            ),
        },
    }
}

const USER_FILE_KEYS_CHECK_NAME: &str = "user file keys";

/// Contract 7: loading ignores an unknown key, so only this and the preflight surface it.
pub fn check_user_file_keys() -> Vec<Check> {
    use darkmux_types::user_files::UserFileKind;
    let problems: Vec<darkmux_types::user_files::FileProblem> =
        UserFileKind::ALL.into_iter().flat_map(user_file_problems).collect();
    let warnings = darkmux_types::user_files::config_json_warnings();
    user_file_key_rows(&problems, &warnings)
}

fn user_file_problems(kind: darkmux_types::user_files::UserFileKind) -> Vec<darkmux_types::user_files::FileProblem> {
    use darkmux_types::user_files::UserFileKind;
    match kind {
        UserFileKind::Config => darkmux_types::user_files::config_json_problems(),
        // The file, not the loaded registry: one the typed load refuses must have every refused shape named. Why: #3002.
        UserFileKind::Profiles => darkmux_profiles::profiles::registry_path(None)
            .and_then(|path| darkmux_profiles::profiles::user_file_problem(&path))
            .into_iter()
            .collect(),
        UserFileKind::Role
        | UserFileKind::Skill
        | UserFileKind::Crew
        | UserFileKind::MissionConfig
        | UserFileKind::Rule => darkmux_crew::user_files::problems(kind, darkmux_types::user_files::Reach::Every),
        UserFileKind::Workload | UserFileKind::LabFixture => {
            darkmux_lab::user_files::problems(kind, darkmux_types::user_files::Reach::Every)
        }
        UserFileKind::WorkspaceSpec => Vec::new(),
    }
}

fn user_file_hint(p: &darkmux_types::user_files::FileProblem) -> String {
    use darkmux_types::user_files::{Issue, Problem};
    let unloaded = unloaded_words(p.kind);
    match &p.problem {
        Problem::Unreadable(_) => format!("make it readable (and under the size cap); until then {unloaded}"),
        Problem::NotJson(_) => format!("fix the JSON syntax; until then {unloaded}"),
        Problem::Newer { .. } => {
            "upgrade darkmux to the version that wrote it; until then every command that starts work refuses it at preflight".to_string()
        }
        Problem::Keys(keys) if keys.iter().any(|k| matches!(k.issue, Issue::Duplicate(_))) => duplicate_key_hint(keys, unloaded),
        Problem::Keys(keys) if keys.iter().any(|k| matches!(k.issue, Issue::WrongType { .. } | Issue::Missing { .. })) => {
            format!("fix each value named and add each missing key; until then {unloaded}")
        }
        Problem::Keys(keys) if keys.iter().any(|k| matches!(k.issue, Issue::Removed(_))) => {
            format!("make each rewrite named (and rename or delete any other key listed); until then {unloaded}")
        }
        Problem::Keys(_) => "rename each key to the valid one named, or delete it; until then it does nothing".to_string(),
    }
}

fn unloaded_words(kind: darkmux_types::user_files::UserFileKind) -> &'static str {
    use darkmux_types::user_files::UserFileKind;
    match kind {
        UserFileKind::Config => "the whole file fails to load, so every setting falls back to its default",
        UserFileKind::Profiles => "the entry is quarantined, or the whole registry fails to load",
        UserFileKind::Role | UserFileKind::Skill | UserFileKind::Crew | UserFileKind::Rule => {
            "the file fails to load and is skipped, so a builtin of the same id runs in its place"
        }
        UserFileKind::MissionConfig | UserFileKind::Workload | UserFileKind::LabFixture | UserFileKind::WorkspaceSpec => {
            "the file fails to load"
        }
    }
}

/// A repeated struct field fails the typed load; a repeated map entry loads, keeping the last copy. Why: #3642.
fn duplicate_key_hint(keys: &[darkmux_types::user_files::KeyIssue], unloaded: &str) -> String {
    use darkmux_types::user_files::{Issue, Repeat};
    let has = |r: Repeat| keys.iter().any(|k| k.issue == Issue::Duplicate(r));
    let meanwhile = match (has(Repeat::Field), has(Repeat::Unjudged)) {
        (true, _) => unloaded,
        (false, true) => "the file may fail to load, or load with only the last copy of each used",
        (false, false) => "the file loads with only the last copy of each used",
    };
    format!("delete all but one copy of each duplicate key; until then {meanwhile}")
}

fn user_file_key_rows(
    problems: &[darkmux_types::user_files::FileProblem],
    warnings: &[darkmux_types::user_files::LeftoverWarning],
) -> Vec<Check> {
    if problems.is_empty() && warnings.is_empty() {
        return vec![Check {
            name: USER_FILE_KEYS_CHECK_NAME.into(),
            status: Status::Pass,
            message: "every user file's keys are known".into(),
            hint: None,
        }];
    }
    problems
        .iter()
        .map(|p| {
            let refused_by: Vec<&str> = p.kind.scopes().iter().map(|s| s.label()).collect();
            let consequence = match (&p.note, refused_by.is_empty()) {
                (Some(_), _) => String::new(),
                (None, true) => ". Nothing that starts work reads this file, so nothing refuses to start over it".to_string(),
                (None, false) => format!(". Refused at preflight by: {}", refused_by.join(", ")),
            };
            Check {
                name: format!(
                    "{USER_FILE_KEYS_CHECK_NAME}: {}",
                    darkmux_types::user_files::escape_text(
                        &p.path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default()
                    )
                ),
                status: Status::Fail,
                // A refusal sentence already ends in a period, and the consequence starts with one.
                message: format!("{}{consequence}", p.to_string().trim_end_matches('.')),
                hint: Some(user_file_hint(p)),
            }
        })
        .chain(warnings.iter().map(leftover_warning_row))
        .collect()
}

/// A Warn, since nothing refuses to start over it. Why: #3057.
fn leftover_warning_row(w: &darkmux_types::user_files::LeftoverWarning) -> Check {
    Check {
        name: format!("{USER_FILE_KEYS_CHECK_NAME}: config.json"),
        status: Status::Warn,
        message: format!("{}. Nothing refuses to start over it", w.to_string().trim_end_matches('.')),
        hint: Some("delete it from config.json; it is safe to remove".to_string()),
    }
}

/// One row per registered setting, with no per-setting code. Why: #2947.
pub fn check_enum_settings() -> Vec<Check> {
    use darkmux_types::config_enum::ENUM_SETTINGS;
    let mut rows = Vec::new();
    for s in ENUM_SETTINGS {
        let bad = darkmux_types::config_access::enum_bad_values(s);
        if bad.is_empty() {
            rows.push(enum_setting_pass_row(s));
            continue;
        }
        for b in bad {
            let name = match &b.set_in {
                darkmux_types::config_enum::SetIn::Config(path) if s.is_per_item() => path.clone(),
                _ => s.key.to_string(),
            };
            rows.push(Check {
                name,
                status: Status::Fail,
                message: match s.no_scope_reason {
                    None => format!(
                        "{}. Refused at preflight by: {} (#2947)",
                        b.summary(),
                        s.scopes.iter().map(|sc| sc.label()).collect::<Vec<_>>().join(", ")
                    ),
                    Some(reason) => format!("{}. Nothing refuses to start over it: {reason} (#2947)", b.summary()),
                },
                hint: Some(format!("{}. {}", b.valid_line(), b.fix())),
            });
        }
    }
    rows
}

/// The accessor reads such a var as unset. Names the kind of value, never the value. Why: #3655.
pub fn check_numeric_env() -> Vec<Check> {
    numeric_env_rows(&darkmux_types::numeric_env::bad_values())
}

fn numeric_env_rows(bad: &[darkmux_types::config_enum::InvalidSetting]) -> Vec<Check> {
    bad.iter()
        .map(|b| Check {
            name: b.set_in.to_string(),
            status: Status::Fail,
            message: format!(
                "{}. Every command that starts work refuses to start over it; any other command reads it as \
                 unset and warns on stderr",
                b.problem
            ),
            hint: Some(format!("valid: {}", b.valid)),
        })
        .collect()
}

fn enum_setting_pass_row(s: &darkmux_types::config_enum::EnumSetting) -> Check {
    if s.is_per_item() {
        return Check {
            name: s.key.into(),
            status: Status::Pass,
            message: "every value set is valid (or none is set)".into(),
            hint: None,
        };
    }
    let (token, source) = darkmux_types::config_access::resolve_enum_token(s)
        .expect("enum_bad_values found no bad value, so the scalar resolves");
    let meaning = s.values.iter().find(|(t, _)| *t == token).map(|(_, m)| *m).unwrap_or("");
    let from = match (source, s.env) {
        (darkmux_types::config_access::Source::Env, Some(var)) => format!("from {var}"),
        (darkmux_types::config_access::Source::Config, _) => "from config.json".to_string(),
        // The platform answers this default, so it is this machine's, not darkmux's everywhere. Why: #3112.
        _ if s.shipped_by_host() => "this machine's default".to_string(),
        _ => "default".to_string(),
    };
    Check { name: s.key.into(), status: Status::Pass, message: format!("`{token}` ({from}): {meaning}"), hint: None }
}

/// Clients append `/v1`, so a base with it and one without compare equal.
fn normalize_openai_base(s: &str) -> String {
    let s = s.trim().trim_end_matches('/');
    let s = s.strip_suffix("/v1").unwrap_or(s);
    s.trim_end_matches('/').to_string()
}

fn classify_openai_base_url(base: Option<&str>, lms_url: &str) -> (Status, String, Option<String>) {
    use darkmux_types::url_authority::redact_url;
    match base {
        None => (
            Status::Pass,
            "OPENAI_BASE_URL unset — downstream agents aren't pinned to a non-darkmux endpoint".into(),
            None,
        ),
        Some(b) if normalize_openai_base(b) == normalize_openai_base(lms_url) => (
            Status::Pass,
            format!("OPENAI_BASE_URL points at darkmux's LMStudio ({}) — darkmux's loaded models reach downstream agents", redact_url(lms_url)),
            None,
        ),
        Some(b) => (
            Status::Warn,
            format!("OPENAI_BASE_URL={} does not point at darkmux's LMStudio ({})", redact_url(b), redact_url(lms_url)),
            Some(
                "darkmux doesn't set or manage OPENAI_BASE_URL — darkmux loads models into the LMStudio at lmstudio_url. OpenAI-compatible agents reading this env var talk to the other endpoint, so they won't see the models darkmux loaded. Point OPENAI_BASE_URL at darkmux's LMStudio (or unset it) if you want those agents to reach darkmux's models. (If it's a reverse proxy fronting the SAME LMStudio, this warning is benign.) (#5)".into(),
            ),
        ),
    }
}

const LMSTUDIO_URL_CHECK_NAME: &str = "lmstudio url";

/// A value with no `scheme://` fails: every entry point refuses it. Why: #3827.
fn check_lmstudio_url() -> Check {
    let (value, source) = darkmux_types::config_access::lmstudio_url_with_source();
    lmstudio_url_row(&value, source)
}

fn lmstudio_url_row(value: &str, source: darkmux_types::config_access::Source) -> Check {
    use darkmux_types::config_access::Source;
    let name = LMSTUDIO_URL_CHECK_NAME.to_string();
    if let Some(problem) = darkmux_types::config_access::lmstudio_url_problem_of(value, source) {
        return Check { name, status: Status::Fail, message: format!("every entry point refuses it: {problem}"), hint: None };
    }
    let from = match source {
        Source::Env => format!("`{}`", darkmux_types::config_access::LMSTUDIO_URL_ENV),
        Source::Config => "`lmstudio_url` in config.json".to_string(),
        Source::BuiltIn => "the built-in default".to_string(),
    };
    Check { name, status: Status::Pass, message: format!("`{}` (from {from}): where darkmux reaches LM Studio", without_userinfo(value)), hint: None }
}

/// Drops the userinfo, a credential, and the path, so the row never prints a secret. Why: #3827.
fn without_userinfo(url: &str) -> String {
    let scheme = url.split_once("://").map_or("", |(s, _)| s);
    darkmux_types::endpoint::url_host(url).map_or_else(String::new, |host| format!("{scheme}://{host}"))
}

/// Downstream agents read the exported var, not darkmux, so it bypasses darkmux's model loading. Why: #5.
fn check_openai_base_url_conflict() -> Check {
    let base = std::env::var("OPENAI_BASE_URL").ok();
    let lms = darkmux_types::config_access::lmstudio_url();
    let (status, message, hint) = classify_openai_base_url(base.as_deref(), &lms);
    Check {
        name: "openai endpoint".into(),
        status,
        message,
        hint,
    }
}

fn redis_streams_summary() -> String {
    use darkmux_types::config_access as c;
    let cap = |n: usize| if n == 0 { "unbounded".to_string() } else { n.to_string() };
    format!(
        "work `{}` (maxlen {}), telemetry `{}` (maxlen {})",
        c::redis_stream(),
        cap(c::redis_maxlen()),
        c::redis_telemetry_stream(),
        cap(c::redis_telemetry_maxlen()),
    )
}

/// A Warn, never a Fail: a trusted local Redis needs no password. Why: #661.
fn check_redis_config() -> Check {
    let name = "redis config";
    let env_url = std::env::var("DARKMUX_REDIS_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .is_some();
    if env_url {
        return Check {
            name: name.into(),
            status: Status::Pass,
            message: format!("Redis via DARKMUX_REDIS_URL · {}", redis_streams_summary()),
            hint: None,
        };
    }
    if !darkmux_types::config_access::redis_enabled() {
        return Check { name: name.into(), status: Status::Pass, message: "config Redis disabled".into(), hint: None };
    }
    match darkmux_types::config_access::redis_host() {
        None => Check {
            name: name.into(),
            status: Status::Warn,
            message: "config.redis.enabled=true but no config.redis.host — Redis can't be assembled".into(),
            hint: Some("Set `config.redis.host` (and `port`) in ~/.darkmux/config.json, or set DARKMUX_REDIS_URL.".into()),
        },
        Some(host) if darkmux_flow::redis_keychain_password_present() => Check {
            name: name.into(),
            status: Status::Pass,
            message: format!("config Redis enabled → {host} (password from Keychain) · {}", redis_streams_summary()),
            hint: None,
        },
        Some(host) => Check {
            name: name.into(),
            status: Status::Warn,
            message: format!("config Redis enabled → {host}, but no password (Keychain item `darkmux-redis` absent, no DARKMUX_REDIS_URL) — connecting password-less"),
            hint: Some("If your Redis requires auth, store the password: `security add-generic-password -a $USER -s darkmux-redis -w` (URL-safe).".into()),
        },
    }
}

fn check_gh_allowlist() -> Check {
    let name = "gh verb allowlist";
    let (enabled, enabled_from) = darkmux_types::config_access::cmd_enabled_with_source();
    let (allowed, allowed_from) = darkmux_types::config_access::cmd_allowed_verbs_with_source();
    let enabled_from = provenance(enabled_from, "DARKMUX_CMD_ENABLED");
    let allowed_from = provenance(allowed_from, "DARKMUX_CMD_ALLOWED");
    if !enabled {
        return Check {
            name: name.into(),
            status: Status::Pass,
            message: format!("disabled ({enabled_from}) — every cmd-declaring panel command refuses to run"),
            hint: None,
        };
    }
    if allowed.is_empty() {
        return Check {
            name: name.into(),
            status: Status::Warn,
            message: "cmd.enabled=true but cmd.allowed is empty — every cmd-declaring panel command still refuses (a verb absent from the list is blocked even with the gate on)".into(),
            hint: Some("`darkmux config set cmd.allowed <comma-separated-verb-list>` — e.g. pr-list,pr-info,pr-approve,pr-merge — matching each config's own `cmd` field.".into()),
        };
    }
    Check {
        name: name.into(),
        status: Status::Pass,
        message: format!("enabled ({enabled_from}) — allowed ({allowed_from}): {}", allowed.join(", ")),
        hint: None,
    }
}

/// Honors `DARKMUX_HOME`: a hint must name the file that holds the key. Why: #2913.
fn resolved_config_path() -> std::path::PathBuf {
    darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser).config
}

/// A leftover `config.json` key belongs to the user-file rows, not this one. Why: #3057.
fn check_renamed_budget_settings() -> Check {
    renamed_settings_status(&|k| std::env::var(k).ok())
}

fn renamed_settings_status(env: &dyn Fn(&str) -> Option<String>) -> Check {
    let name = RETIRED_ENV_CHECK_NAME;
    let leftovers = darkmux_types::config::retired_env_leftovers(env);
    if leftovers.is_empty() {
        return Check { name: name.into(), status: Status::Pass, message: "none present".into(), hint: None };
    }
    // Fails only for a leftover darkmux refuses to start with.
    let refuses = leftovers.iter().any(|l| l.policy == darkmux_types::config::LeftoverPolicy::Refuse);
    Check {
        name: name.into(),
        status: if refuses { Status::Fail } else { Status::Warn },
        message: leftovers.iter().map(|l| l.line.clone()).collect::<Vec<_>>().join("; "),
        hint: Some(
            if refuses {
                "darkmux refuses to start with these set; remove the export from your shell rc."
            } else {
                "Nothing reads these any more and darkmux runs with them set; remove the export from your shell rc to quiet the warning."
            }
            .into(),
        ),
    }
}

/// The crew index skips a dangling link, so this row is where it stays visible. Why: #2912.
fn check_role_skill_references() -> Check {
    let name = "role skill references";
    let refs = match darkmux_crew::index::dangling_skill_refs() {
        Ok(r) => r,
        Err(e) => {
            return Check {
                name: name.into(),
                status: Status::Warn,
                message: format!("could not load the role/skill manifests: {e:#}"),
                hint: None,
            }
        }
    };
    if refs.is_empty() {
        return Check {
            name: name.into(),
            status: Status::Pass,
            message: "every role's skills resolve to a skill manifest".into(),
            hint: None,
        };
    }
    let found: Vec<String> = refs
        .iter()
        .map(|r| match &r.manifest {
            Some(p) => format!(
                "role `{}` ({}) names skill `{}`",
                r.role_id,
                p.display(),
                r.skill_id
            ),
            None => format!("builtin role `{}` names skill `{}`", r.role_id, r.skill_id),
        })
        .collect();
    let steps: Vec<String> = refs
        .iter()
        .map(|r| match &r.manifest {
            Some(p) => format!(
                "remove `{}` from the `skills` list in {} (or delete the file if it is a retired role you \
                 never customized)",
                r.skill_id,
                p.display()
            ),
            None => format!(
                "builtin role `{}` names a skill this binary does not embed; please file an issue",
                r.role_id
            ),
        })
        .collect();
    Check {
        name: name.into(),
        status: Status::Warn,
        message: format!(
            "{}: no skill manifest defines it; the crew index skips that link",
            found.join("; ")
        ),
        hint: Some(steps.join("; ")),
    }
}

/// Where a value a row shows came from.
fn provenance(source: darkmux_types::config_access::Source, env_var: &str) -> String {
    use darkmux_types::config_access::Source;
    match source {
        Source::Env => format!("from {env_var} env"),
        Source::Config => "from config.json".to_string(),
        Source::BuiltIn => "default".to_string(),
    }
}

fn check_step_command_timeout() -> Check {
    let name = "runtime.step_command_timeout_seconds";
    let (seconds, source) = darkmux_types::config_access::step_command_timeout_seconds_with_source();
    let provenance = provenance(source, "DARKMUX_STEP_COMMAND_TIMEOUT_SECONDS");
    if seconds == 0 {
        return Check {
            name: name.into(),
            status: Status::Pass,
            message: format!(
                "0s ({provenance}) — unbounded; a step's shell command (mods.gate's \
                 test_command, procedural.shell) runs until it exits or darkmux is interrupted"
            ),
            hint: None,
        };
    }
    Check {
        name: name.into(),
        status: Status::Pass,
        message: format!(
            "{seconds}s ({provenance}) — a step's shell command (mods.gate's test_command, \
             procedural.shell) is killed at this bound, process group and all"
        ),
        hint: None,
    }
}

fn check_inactivity_timeout() -> Check {
    let name = "runtime.inactivity_timeout_seconds";
    let (seconds, source) = darkmux_types::config_access::inactivity_timeout_seconds_with_source();
    let provenance = provenance(source, "DARKMUX_INACTIVITY_TIMEOUT_SECONDS");
    let message = if seconds == 0 {
        format!(
            "0s ({provenance}) — unbounded; a dispatch runs until it finishes or darkmux is \
             interrupted, and the runtime sends no inactivity warning"
        )
    } else {
        format!(
            "{seconds}s ({provenance}) — a dispatch with no proof-of-work signal for this long \
             is killed by the host watchdog"
        )
    };
    Check { name: name.into(), status: Status::Pass, message, hint: None }
}

/// Not an endpoint's `limits.concurrent_calls`. Why: #2394.
fn check_dispatch_free_concurrency() -> Check {
    let name = "runtime.dispatch_free_concurrency";
    let (n, source) = darkmux_types::config_access::dispatch_free_concurrency_with_source();
    let provenance = provenance(source, "DARKMUX_DISPATCH_FREE_CONCURRENCY");
    Check {
        name: name.into(),
        status: Status::Pass,
        message: format!(
            "{n} ({provenance}): dispatch-free steps (procedural.shell/noop, mods.gate, \
             records.gather, deliver.github_review) run this many at a time, on their own \
             track; an endpoint's limits.concurrent_calls does not govern them"
        ),
        hint: None,
    }
}

/// What `/health` reports as `live.ingest`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DaemonLiveSocket {
    socket_id: String,
    socket_port: u16,
    bound: bool,
}

fn parse_daemon_live_socket(health_body: &str) -> Option<DaemonLiveSocket> {
    let v: serde_json::Value = serde_json::from_str(health_body.split("\r\n\r\n").last()?).ok()?;
    let i = v.get("live")?.get("ingest")?;
    Some(DaemonLiveSocket {
        socket_id: i.get("socket_id")?.as_str()?.to_string(),
        socket_port: u16::try_from(i.get("socket_port")?.as_u64()?).ok()?,
        bound: i.get("bound")?.as_bool()?,
    })
}

/// Warns when dispatches and the daemon do not share one socket, or the cadence was clamped. Why: #2928.
fn check_live_channel() -> Check {
    let c = darkmux_types::config_access::live_cadence();
    let socket = darkmux_flow::live::local_socket_path();
    let state = socket.as_deref().map(darkmux_flow::live::probe_socket);
    let addr = darkmux_types::config_access::serve_client_addr();
    let host = addr.rsplit_once(':').map(|(h, _)| h).unwrap_or("127.0.0.1").to_string();
    let port = darkmux_types::config_access::serve_client_port();
    let daemon = loopback_http_body(&host, port, "/health")
        .as_deref()
        .and_then(parse_daemon_live_socket);
    // `/health` on `serve.port` never sees a daemon started on another `--port`. Why: #2928.
    let elsewhere: Vec<u16> = darkmux_flow::live::sockets_for_home(&darkmux_flow::live::live_home())
        .into_iter()
        .filter(|(p, path)| *p != port && darkmux_flow::live::probe_socket(path) == darkmux_flow::live::SocketState::Listening)
        .map(|(p, _)| p)
        .collect();
    classify_live_channel(c, socket.as_deref(), state, daemon.as_ref(), port, &elsewhere)
}

fn classify_live_channel(
    c: darkmux_types::config_access::LiveCadence,
    socket: Option<&std::path::Path>,
    state: Option<darkmux_flow::live::SocketState>,
    daemon: Option<&DaemonLiveSocket>,
    dispatch_port: u16,
    // Ports of OTHER sockets in this home a daemon is receiving on.
    elsewhere: &[u16],
) -> Check {
    use darkmux_flow::live::SocketState;
    let name = "live channel";
    let provenance = match c.source {
        darkmux_types::config_access::Source::Env => "from DARKMUX_LIVE_SAMPLE_MS env",
        darkmux_types::config_access::Source::Config => "from config.json",
        darkmux_types::config_access::Source::BuiltIn => "default",
    };
    let warn = |message: String, hint: String| Check { name: name.into(), status: Status::Warn, message, hint: Some(hint) };
    if !c.enabled() {
        return Check {
            name: name.into(),
            status: Status::Pass,
            message: format!(
                "off ({provenance}): viewers see model state at the durable heartbeat \
                 cadence (2 s); runtime.live_sample_ms 0 turns the channel off"
            ),
            hint: None,
        };
    }
    let Some(socket) = socket else {
        return warn(
            format!("{} ms ({provenance}), but no private socket path is available: the darkmux home path is too long for a socket and the fallback directory is not private to this user. Viewers see 2 s heartbeats", c.effective_ms),
            "use a shorter DARKMUX_HOME, or set XDG_RUNTIME_DIR to a directory only you can read".into(),
        );
    };
    let listening = match state {
        Some(SocketState::Listening) => "a daemon is receiving",
        Some(SocketState::Stale) => "STALE: a socket file nobody reads",
        _ => "no daemon socket yet (start `darkmux serve`)",
    };
    let base = format!(
        "{} ms ({provenance}): model state and utility jobs reach this machine's viewers at \
         this cadence through the local daemon ({}, {listening}); never written to the flow \
         log, Redis or the audit chain. Durable heartbeats stay at 2 s",
        c.effective_ms,
        socket.display()
    );
    if state == Some(SocketState::Stale) {
        return warn(
            format!("{base}. A daemon was killed without removing its socket; every live sample is dropped"),
            "start `darkmux serve` (it replaces the stale socket), or delete the socket file named above".into(),
        );
    }
    if state != Some(SocketState::Listening) {
        if let Some(other) = elsewhere.first() {
            return warn(
                format!(
                    "{base}. A daemon IS receiving live samples, on a socket keyed to port {other} (it was started with `--port {other}`), but dispatches send to port {dispatch_port} (`serve.port`): its viewers get no live samples"
                ),
                format!(
                    "start the daemon without `--port` (it then uses serve.port {dispatch_port}), or make {other} the configured port: `darkmux config set serve.port {other}`"
                ),
            );
        }
    }
    if let Some(d) = daemon {
        // Same port, different socket: the daemon resolves another darkmux home than this shell. Why: #2928.
        if d.socket_id != darkmux_flow::live::socket_fingerprint(socket) {
            return warn(
                format!(
                    "{base}. The daemon on port {} bound a DIFFERENT socket: it runs with a different darkmux home (DARKMUX_HOME) than this shell, so dispatches from here reach no viewer",
                    d.socket_port
                ),
                "run the daemon and your dispatches with the same DARKMUX_HOME".into(),
            );
        }
        if !d.bound {
            return warn(
                format!("{base}. The daemon lost its socket to another process and receives no live samples"),
                "restart `darkmux serve`; if a second daemon runs on the same port, stop one".into(),
            );
        }
    }
    if c.clamped() {
        return warn(
            format!("{base}. Configured {} ms was clamped to {} ms", c.configured_ms, c.effective_ms),
            format!(
                "set runtime.live_sample_ms between {} and {} (or 0 for off): \
                 `darkmux config set runtime.live_sample_ms 250`",
                darkmux_types::config_access::LIVE_SAMPLE_MS_MIN,
                darkmux_types::config_access::LIVE_SAMPLE_MS_MAX
            ),
        );
    }
    Check { name: name.into(), status: Status::Pass, message: base, hint: None }
}

/// Warns from half the inactivity timeout up, where the runtime clamps the delay. Why: #2094.
fn check_turn_delay() -> Check {
    let name = "runtime.turn_delay_ms";
    // Raw, so a value that did not parse is not credited as the source. Why: #2094.
    let env_raw = std::env::var("DARKMUX_TURN_DELAY_MS")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let env_parses = env_raw.as_deref().is_some_and(|s| s.trim().parse::<u64>().is_ok());
    let cfg_set = darkmux_types::config::DarkmuxConfig::load_resolved()
        .runtime
        .and_then(|r| r.turn_delay_ms)
        .is_some();
    let provenance = if env_parses {
        "from DARKMUX_TURN_DELAY_MS env"
    } else if cfg_set {
        "from config.json"
    } else {
        "default"
    };
    let ms = darkmux_types::config_access::turn_delay_ms();
    let timeout_ms = darkmux_types::config_access::inactivity_timeout_seconds().saturating_mul(1000);
    // A var that did not parse is `check_numeric_env`'s row; this one reports what resolved.
    if ms == 0 {
        return Check {
            name: name.into(),
            status: Status::Pass,
            message: format!("0ms ({provenance}) — no inter-turn rest"),
            hint: None,
        };
    }
    // `0` is no deadline, so there is nothing for a rest to approach. Why: #3074.
    if timeout_ms != 0 && ms.saturating_mul(2) >= timeout_ms {
        let clamped = timeout_ms / 2;
        return Check {
            name: name.into(),
            status: Status::Warn,
            message: format!(
                "{ms}ms ({provenance}) is at or above half the inactivity timeout ({timeout_ms}ms) — \
                 the runtime clamps it to {clamped}ms (half the timeout) rather than honoring it verbatim"
            ),
            hint: Some(
                "Lower `runtime.turn_delay_ms` well below the inactivity timeout, or raise \
                 `runtime.inactivity_timeout_seconds` if the longer rest is intentional."
                    .into(),
            ),
        };
    }
    Check {
        name: name.into(),
        status: Status::Pass,
        message: format!("{ms}ms ({provenance}) — rest between inference turns on every local dispatch"),
        hint: None,
    }
}

fn check_reasoning_checkpoint_interval() -> Check {
    let name = "runtime.reasoning_checkpoint_interval_tokens";
    let (value, source) =
        darkmux_types::config_access::reasoning_checkpoint_interval_tokens_with_source();
    let (shown, provenance) = match value {
        Some(n) => (n, source.as_str()),
        // Mirrors the runtime's `REASONING_CHECKPOINT_INTERVAL`; this crate cannot import it.
        None => (1000, "built-in"),
    };
    Check {
        name: name.into(),
        status: Status::Pass,
        message: format!(
            "{shown} tokens ({provenance}) — how far the model reasons between the \
             runtime's mid-turn check-ins (#1221)"
        ),
        hint: None,
    }
}

fn check_max_stall_recoveries() -> Check {
    let name = "runtime.max_stall_recoveries";
    let (value, source) = darkmux_types::config_access::max_stall_recoveries_with_source();
    let (shown, provenance) = match value {
        Some(n) => (n, source.as_str()),
        // Mirrors the runtime's `MAX_STALL_RECOVERIES`; this crate cannot import it.
        None => (2, "built-in"),
    };
    Check {
        name: name.into(),
        status: Status::Pass,
        message: format!(
            "{shown} recoveries ({provenance}): each useless turn (empty tool_calls, or a \
             runaway-reasoning cut) counts one and each productive turn pays one back; the \
             dispatch escalates out of local-tier when the count reaches this (#2190, #2229)"
        ),
        hint: None,
    }
}

fn check_host_sampler_interval() -> Check {
    let name = "runtime.host_sampler_interval_ms";
    let env_raw = std::env::var("DARKMUX_HOST_SAMPLER_INTERVAL_MS")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let env_parses = env_raw.as_deref().is_some_and(|s| s.trim().parse::<u64>().is_ok());
    let cfg_set = darkmux_types::config::DarkmuxConfig::load_resolved()
        .runtime
        .and_then(|r| r.host_sampler_interval_ms)
        .is_some();
    let provenance = if env_parses {
        "from DARKMUX_HOST_SAMPLER_INTERVAL_MS env"
    } else if cfg_set {
        "from config.json"
    } else {
        "default"
    };
    let ms = darkmux_types::config_access::host_sampler_interval_ms();
    if ms == 0 {
        return Check {
            name: name.into(),
            status: Status::Pass,
            message: format!(
                "0ms ({provenance}) — daemon host sampler disabled; the machine stats drawer \
                 shows live numbers only while a dispatch's own per-dispatch sampler is running"
            ),
            hint: None,
        };
    }
    Check {
        name: name.into(),
        status: Status::Pass,
        message: format!(
            "{ms}ms ({provenance}) — darkmux serve's daemon-side host sampler cadence for the \
             machine stats drawer"
        ),
        hint: None,
    }
}

fn check_liveness_retention() -> Check {
    let name = "liveness retention";
    // One call for the value and its source, so they cannot disagree. Why: #2653.
    let (hours, source) = darkmux_types::config_access::liveness_retention_hours_with_source();
    let provenance = match source {
        darkmux_types::config_access::Source::Env => "from DARKMUX_LIVENESS_RETENTION_HOURS env",
        darkmux_types::config_access::Source::Config => "from config.json",
        darkmux_types::config_access::Source::BuiltIn => "default",
    };
    let dir = darkmux_types::config_access::liveness_dir();
    // The prune pass's own predicate, so this count matches what is pruned. Why: #2653.
    let count = std::fs::read_dir(&dir)
        .map(|entries| {
            entries.filter_map(|e| e.ok()).filter(|e| darkmux_types::dispatch_liveness::is_pid_log_file(&e.path())).count()
        })
        .unwrap_or(0);
    let (status, hint) = if hours == 0 {
        (
            Status::Warn,
            Some(
                "`runtime.liveness_retention_hours: 0` disables pruning (0 means \"off\", the \
                 same convention as `runtime.host_sampler_interval_ms` / `redis.maxlen` — never \
                 \"retain nothing\"), so this directory will grow unbounded. Set a real window \
                 in hours (e.g. 168 for 7 days) or remove the key for the default."
                    .to_string(),
            ),
        )
    } else {
        (Status::Pass, None)
    };
    Check {
        name: name.into(),
        status,
        message: format!(
            "{count} heartbeat file(s) in {} — retention {hours}h / {:.1}d ({provenance}); \
             pruned automatically as new dispatches write markers",
            dir.display(),
            hours as f64 / 24.0
        ),
        hint,
    }
}

fn check_host_sampler() -> Check {
    let name = "host sampler";
    let now_ms = darkmux_crew::host_sampler_lock::epoch_ms_now();
    let Some(state) = darkmux_crew::host_sampler_lock::read_lock() else {
        return Check {
            name: name.into(),
            status: Status::Pass,
            message: "no sampler active yet (no dispatch or daemon has started one on this machine)".into(),
            hint: None,
        };
    };
    let dead = !darkmux_crew::host_sampler_lock::pid_alive(state.pid);
    let stale = dead || darkmux_crew::host_sampler_lock::is_stale(&state, now_ms);
    if stale {
        Check {
            name: name.into(),
            status: Status::Warn,
            message: format!(
                "stale lock: pid {} ({}), last heartbeat {}ms ago (every {}ms), pid {} — will be \
                 reclaimed by the next sampler to start",
                state.pid,
                state.owner,
                now_ms.saturating_sub(state.heartbeat_ts_ms),
                state.interval_ms,
                if dead { "dead" } else { "alive" },
            ),
            hint: None,
        }
    } else {
        Check {
            name: name.into(),
            status: Status::Pass,
            message: format!("one sampler (pid {}, {}, every {}ms)", state.pid, state.owner, state.interval_ms),
            hint: None,
        }
    }
}

/// `0` breaks every dispatch, and at `max_tokens_per_call` or above the check-in never binds (#2171).
/// The silence check describes `--no-stream`, where the interval is still the wire cap (#2836).
fn check_generation_checkpoint_interval() -> Check {
    let name = "runtime.generation_checkpoint_interval_tokens";
    let env_raw = std::env::var("DARKMUX_RUNTIME_GENERATION_CHECKPOINT_INTERVAL")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let env_parses = env_raw.as_deref().is_some_and(|s| s.trim().parse::<u32>().is_ok());
    let cfg_set = darkmux_types::config::DarkmuxConfig::load_resolved()
        .runtime
        .and_then(|r| r.generation_checkpoint_interval_tokens)
        .is_some();
    let provenance = if env_parses {
        "from DARKMUX_RUNTIME_GENERATION_CHECKPOINT_INTERVAL env"
    } else if cfg_set {
        "from config.json"
    } else {
        "default"
    };
    // Mirrors the runtime's `GENERATION_CHECKPOINT_INTERVAL` (4000) and `MAX_TOKENS_PER_CALL` (32000). Why: #3991.
    const RUNTIME_BUILTIN_DEFAULT: u32 = 4000;
    const ANSWER_BOUND_BUILTIN_DEFAULT: u32 = darkmux_types::config_access::DEFAULT_MAX_TOKENS_PER_CALL;
    // A deliberately slow floor: #2171 measured 10 to 20 tok/s on an M1 Max.
    const CONSERVATIVE_TOKENS_PER_SECOND: f64 = 10.0;
    let tokens = darkmux_types::config_access::generation_checkpoint_interval_tokens()
        .unwrap_or(RUNTIME_BUILTIN_DEFAULT);
    if tokens == 0 {
        return Check {
            name: name.into(),
            status: Status::Warn,
            message: format!(
                "{tokens} ({provenance}) is not a valid interval — the runtime CLI rejects a \
                 zero generation-checkpoint interval outright, so every dispatch that reaches \
                 this value exits with code 2 before doing any work"
            ),
            hint: Some(
                "0 is not an off-switch. To disable the generation check-in (fall back to the \
                 raw answer bound), set `runtime.generation_checkpoint_interval_tokens` to a \
                 value at or above `runtime.max_tokens_per_call` instead — e.g. match \
                 `max_tokens_per_call` exactly."
                    .into(),
            ),
        };
    }
    let answer_bound = darkmux_types::config_access::max_tokens_per_call()
        .unwrap_or(ANSWER_BOUND_BUILTIN_DEFAULT);
    if tokens >= answer_bound {
        return Check {
            name: name.into(),
            status: Status::Warn,
            message: format!(
                "{tokens} tokens ({provenance}) is at or above `max_tokens_per_call` \
                 ({answer_bound}) — the generation check-in can never be the tighter cap, so it \
                 is silently disabled and every non-reasoning call reverts to carrying the raw \
                 answer bound with no check-in, the exact shape the #2171 incident fixed"
            ),
            hint: Some(
                "Lower `runtime.generation_checkpoint_interval_tokens` below \
                 `runtime.max_tokens_per_call`, or raise `max_tokens_per_call` if the larger \
                 answer budget is intentional and disabling the check-in is a deliberate choice."
                    .into(),
            ),
        };
    }
    let inactivity_timeout_seconds = darkmux_types::config_access::inactivity_timeout_seconds();
    let seconds_to_generate = tokens as f64 / CONSERVATIVE_TOKENS_PER_SECOND;
    // `0` is unbounded: no budget for a generation to outlast. Why: #3074.
    if inactivity_timeout_seconds != 0 && seconds_to_generate >= inactivity_timeout_seconds as f64 {
        let approx_seconds = seconds_to_generate.round() as u64;
        return Check {
            name: name.into(),
            status: Status::Warn,
            message: format!(
                "{tokens} tokens ({provenance}) at a conservative {CONSERVATIVE_TOKENS_PER_SECOND:.0} \
                 tok/s could take ~{approx_seconds}s to generate — at or above the \
                 {inactivity_timeout_seconds}s inactivity budget (`runtime.\
                 inactivity_timeout_seconds`)"
            ),
            hint: Some(format!(
                "on the non-streaming path a single call may generate silently for \
                 ~{approx_seconds}s against an {inactivity_timeout_seconds}s inactivity \
                 budget; lower the interval or raise runtime.inactivity_timeout_seconds. \
                 (#2836: when streaming — the default — the interval is an observation \
                 cadence and does not bound a call, so this is advisory there)"
            )),
        };
    }
    Check {
        name: name.into(),
        status: Status::Pass,
        message: format!(
            "{tokens} tokens ({provenance}) — the generation check-in bounding every dispatch \
             call that doesn't carry the reasoning check-in"
        ),
        hint: None,
    }
}

/// `None` when `pause_at` or `resume_at` is bad config: its enum-settings row reports it. Why: #2947.
fn check_thermal_governor() -> Option<Check> {
    let name = "runtime.thermal";
    let env_raw = std::env::var("DARKMUX_THERMAL_ENABLED")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let cfg_set = darkmux_types::config::DarkmuxConfig::load_resolved()
        .runtime
        .and_then(|r| r.thermal)
        .and_then(|t| t.enabled)
        .is_some();
    let provenance = if env_raw.is_some() {
        "from DARKMUX_THERMAL_ENABLED env"
    } else if cfg_set {
        "from config.json"
    } else {
        "default"
    };
    let enabled = darkmux_types::config_access::thermal_enabled();
    if !enabled {
        return Some(Check {
            name: name.into(),
            status: Status::Pass,
            message: format!("disabled ({provenance}) — no thermal pausing or breaking"),
            hint: None,
        });
    }
    let (pause_at, resume_at) = match (
        darkmux_types::config_access::thermal_pause_at(),
        darkmux_types::config_access::thermal_resume_at(),
    ) {
        (Ok(p), Ok(r)) => (p.as_str().to_string(), r.as_str().to_string()),
        _ => return None,
    };
    let resume_hold_ms = darkmux_types::config_access::thermal_resume_hold_ms();
    let max_pause_ms = darkmux_types::config_access::thermal_max_pause_ms();
    let min_cpu = darkmux_types::config_access::thermal_min_cpu_speed_limit_pct();
    let speed_limit_hold_samples = darkmux_types::config_access::thermal_speed_limit_hold_samples();
    let duty_delay_ms = darkmux_types::config_access::thermal_duty_delay_ms();
    let ratchet_factor = darkmux_types::config_access::thermal_ratchet_factor();
    let episode_threshold = darkmux_types::config_access::thermal_episode_threshold();
    let tier4_enabled = darkmux_types::config_access::thermal_tier4_enabled();

    // Each knob is described by what it does: at `0` its trigger never fires. Why: #2774.
    let episode_handoff_clause = if max_pause_ms == 0 {
        "never from a pause episode (max_pause_ms=0 — unbounded, rest as long as it takes)"
            .to_string()
    } else {
        format!("after {max_pause_ms}ms of one pause episode")
    };
    let cpu_floor_clause = if min_cpu == 0 {
        "never from the CPU floor (min_cpu_speed_limit_pct=0 — no reading is below 0%)".to_string()
    } else if min_cpu > 100 {
        // A healthy machine reads 100, so a higher floor trips on every sample. Why: #2774.
        format!(
            "on EVERY dispatch of any machine, cold included, after its first \
             {speed_limit_hold_samples} sample(s) (min_cpu_speed_limit_pct={min_cpu} is above the \
             100% ceiling of the reading it is compared against, so no sample can be at or above \
             it)"
        )
    } else {
        format!(
            "after {speed_limit_hold_samples} consecutive samples with cpu_speed_limit_pct < \
             {min_cpu}%"
        )
    };

    // The governor's own `ThermalBands` decides what is armed; doctor never re-derives it. Why: #2774.
    let bands = darkmux_crew::thermal_bands::ThermalBands::resolve(&pause_at, &resume_at);

    // The ratchet only multiplies, so from `0` tier 2 never delays anything. Why: #2774.
    let duty_cycle_clause = if duty_delay_ms == 0 {
        format!(
            "duty-cycle at `{resume_at}` is inert (duty_delay_ms=0 — the ratchet only \
             multiplies, so x{ratchet_factor} of 0 stays 0 for the life of the run; tier 2 adds \
             no delay)"
        )
    } else {
        format!(
            "duty-cycle at `{resume_at}` starts at {duty_delay_ms}ms and ratchets \
             x{ratchet_factor} per `serious` recovery"
        )
    };

    // Breaker checks are collected before the band-disarm branch, so neither verdict hides the other.
    // Why: #2774.
    let speed_limit_hold_samples_raw =
        darkmux_types::config_access::thermal_speed_limit_hold_samples_raw();
    let ratchet_factor_raw = darkmux_types::config_access::thermal_ratchet_factor_raw();
    let mut knob_warnings: Vec<(String, String)> = Vec::new();

    // First because it changes a cold machine: a floor above 100 trips on every dispatch. Why: #2774.
    if min_cpu > 100 {
        knob_warnings.push((
            format!(
                "runtime.thermal.min_cpu_speed_limit_pct is {min_cpu}, above the 100% ceiling of \
                 the reading it is compared against (`cpu_speed_limit_pct`, where 100 means no \
                 cap recorded). Every sample is below this floor, so EVERY dispatch trips the \
                 breaker after its first {speed_limit_hold_samples} samples and drops a \
                 `thermal-critical` STOP file on a cold machine. Use a value in 1..=100, or 0 to \
                 disable the floor and leave the `critical`-state check as the only breaker \
                 trigger."
            ),
            "darkmux config set runtime.thermal.min_cpu_speed_limit_pct 50".to_string(),
        ));
    }

    if speed_limit_hold_samples_raw == 0 {
        knob_warnings.push((
            "runtime.thermal.speed_limit_hold_samples is 0 — coerced to 1 (trips on the first \
             low sample). There is no way to disable this signal via 0; disable the thermal \
             governor overall (runtime.thermal.enabled) if that's the intent."
                .to_string(),
            "darkmux config set runtime.thermal.speed_limit_hold_samples 1".to_string(),
        ));
    }

    if ratchet_factor_raw == 0 {
        knob_warnings.push((
            "runtime.thermal.ratchet_factor is 0 — coerced to 1 (the duty-cycle delay holds \
             steady across a `serious` recovery instead of growing). A literal 0 would zero the \
             delay on the first escalation, which is never the intent; use 1 explicitly if \
             \"don't grow it\" is what you want."
                .to_string(),
            "darkmux config set runtime.thermal.ratchet_factor 1".to_string(),
        ));
    }

    if !bands.disarm_notes().is_empty() || !knob_warnings.is_empty() {
        let mut sentences: Vec<String> = Vec::new();
        // Every fix, not just the first; two notes can share one, so they are deduplicated. Why: #2774.
        let mut remedies: Vec<String> = Vec::new();

        if !bands.disarm_notes().is_empty() {
            sentences.push(format!(
                "{} DISARMED — {} The breaker is unaffected and still runs: an OS-reported \
                 `critical` state (immediate, always), and {cpu_floor_clause}.",
                bands
                    .disarm_notes()
                    .iter()
                    .map(|n| n.tiers)
                    .collect::<Vec<_>>()
                    .join(" and "),
                bands
                    .disarm_notes()
                    .iter()
                    .map(|n| n.why.as_str())
                    .collect::<Vec<_>>()
                    .join(" Also: "),
            ));
            for note in bands.disarm_notes() {
                remedies.push(note.remedy.clone());
            }
        }
        for (sentence, remedy) in &knob_warnings {
            sentences.push(sentence.clone());
            remedies.push(remedy.clone());
        }

        let mut seen: Vec<String> = Vec::new();
        for remedy in remedies {
            if !seen.contains(&remedy) {
                seen.push(remedy);
            }
        }
        return Some(Check {
            name: name.into(),
            status: Status::Warn,
            message: sentences.join(" "),
            hint: Some(seen.join(" ")),
        });
    }

    Some(Check {
        name: name.into(),
        status: Status::Pass,
        message: format!(
            "enabled ({provenance}) — pause at `{pause_at}`, resume at `{resume_at}` held \
             {resume_hold_ms}ms; breaker on an OS-reported `critical` state (immediate, always), \
             {episode_handoff_clause}, and {cpu_floor_clause}; \
             {duty_cycle_clause}; tier 4 (indefinite, operator-gated pause) {}",
            if tier4_enabled {
                if episode_threshold == 0 {
                    "enabled but unbounded (episode_threshold=0 — never escalates)".to_string()
                } else {
                    format!("enabled after {episode_threshold} `serious` episode(s)")
                }
            } else {
                "disabled".to_string()
            }
        ),
        hint: None,
    })
}

/// Always Pass: a quarantined mirror is evidence, and deleting it is the operator's call. Why: #2399.
fn check_quarantined_mirrors() -> Check {
    let workspaces = darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser)
        .root
        .join("workspaces");
    quarantined_mirrors_check_at(&workspaces)
}

fn quarantined_mirrors_check_at(workspaces_root: &std::path::Path) -> Check {
    let name = "workspaces.quarantined-mirrors";
    let mut found: Vec<(std::path::PathBuf, u64)> = Vec::new();
    if let Ok(workspaces) = std::fs::read_dir(workspaces_root) {
        for ws in workspaces.flatten() {
            let Ok(mirrors) = std::fs::read_dir(ws.path().join("mirror")) else { continue };
            for entry in mirrors.flatten() {
                if entry.file_name().to_string_lossy().contains(".corrupt-") {
                    let bytes = dir_size_bytes(&entry.path());
                    found.push((entry.path(), bytes));
                }
            }
        }
    }
    found.sort();

    if found.is_empty() {
        return Check {
            name: name.into(),
            status: Status::Pass,
            message: format!("none under {}", workspaces_root.display()),
            hint: None,
        };
    }
    let total: u64 = found.iter().map(|(_, b)| *b).sum();
    let listing = found
        .iter()
        .map(|(p, b)| format!("{} ({})", p.display(), human_bytes(*b)))
        .collect::<Vec<_>>()
        .join("; ");
    Check {
        name: name.into(),
        status: Status::Pass,
        message: format!(
            "{} quarantined mirror(s), {} total — {listing}",
            found.len(),
            human_bytes(total)
        ),
        hint: Some(
            "each one is a repository that failed `workspace_spec::materialize`'s bare/origin \
             self-check (#2399) and was moved aside rather than deleted. Inspect it \
             (`git -C <path> log -1`, `git -C <path> config --list`) to see what wrote into \
             darkmux's cache, then remove it when you're done with the evidence."
                .into(),
        ),
    }
}

/// Symlinks are never followed.
fn dir_size_bytes(dir: &std::path::Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            total += dir_size_bytes(&entry.path());
        } else if let Ok(meta) = entry.metadata() {
            total += meta.len();
        }
    }
    total
}

fn human_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    let b = bytes as f64;
    if b < KB {
        format!("{bytes} B")
    } else if b < KB * KB {
        format!("{:.1} KB", b / KB)
    } else if b < KB * KB * KB {
        format!("{:.1} MB", b / (KB * KB))
    } else {
        format!("{:.1} GB", b / (KB * KB * KB))
    }
}

fn check_host_probe() -> Check {
    let mut probe = darkmux_crew::host_probe::HostProbe::new();
    let _seed = probe.sample();
    std::thread::sleep(std::time::Duration::from_millis(50));
    let s = probe.sample();
    // Passed in, not read by the renderer: it comes from a process-wide `OnceLock` no test can vary.
    // Why: #2779.
    describe_host_probe(probe.sources(), s.cost_ms, darkmux_crew::host_source::provenance().warning())
}

/// Split out to test "IOReport did not load", which a healthy Mac cannot produce.
fn describe_host_probe(
    src: darkmux_crew::host_probe::HostProbeSources,
    cost_ms: u64,
    // Set when the readings are not this machine's, or a named scenario did not load. Why: #2779.
    simulated_warning: Option<String>,
) -> Check {
    let name = "host probe";
    let all = [
        ("mach", src.mach),
        ("ioreport", src.ioreport),
        ("freq-tables", src.freq_tables),
        ("thermal", src.thermal),
        ("ioreg-gpu", src.ioreg_gpu),
        ("battery", src.battery),
    ];
    // On a scripted run a scenario file supplies these two, not this host. Why: #2779.
    let all: Vec<(&str, bool)> = all
        .iter()
        .map(|(n, ok)| {
            let n = match (src.simulated, *n) {
                (true, "thermal") => "thermal(scenario)",
                (true, "battery") => "battery(scenario)",
                _ => n,
            };
            (n, *ok)
        })
        .collect();
    let resolved: Vec<&str> = all.iter().filter_map(|(n, ok)| ok.then_some(*n)).collect();
    let missing: Vec<&str> = all.iter().filter_map(|(n, ok)| (!ok).then_some(*n)).collect();

    let cost = format!("{cost_ms}ms/sample");
    if resolved.is_empty() {
        return Check {
            name: name.into(),
            status: Status::Warn,
            message: format!(
                "no host sources resolved ({cost}) — cpu/mem/gpu/power/thermal all report null"
            ),
            hint: Some(
                "The host probe is implemented for Apple Silicon macOS. On any other platform \
                 the machine stats drawer and the dispatch envelope's `host` block are \
                 expected to be empty."
                    .into(),
            ),
        };
    }
    let msg = if missing.is_empty() {
        format!("{} ({cost})", resolved.join(" + "))
    } else {
        format!("{} ({cost}); unavailable: {}", resolved.join(" + "), missing.join(", "))
    };
    // Outranks every other verdict: a simulated reading can hide a machine that is overheating. Why: #2779.
    if let Some(warning) = simulated_warning {
        return Check {
            name: name.into(),
            status: Status::Warn,
            message: format!("{warning} (sources: {msg})"),
            hint: Some(
                "Unset DARKMUX_HOST_SOURCE_SCRIPT to read this machine's real thermal and \
                 battery state. The scenario facade exists so the thermal escalation ladder \
                 can be regression-tested against simulated hardware; it is not a runtime \
                 setting."
                    .into(),
            ),
        };
    }
    // Without mach tick counters there is no CPU figure; a missing IOReport is a property of the host. Why: #2108.
    let status = if src.mach { Status::Pass } else { Status::Warn };
    Check {
        name: name.into(),
        status,
        message: msg,
        hint: (!missing.is_empty()).then(|| {
            "Sources are read independently and each degrades to null on its own. `ioreport` \
             and `freq-tables` are Apple-Silicon-only (and IOReport is a private framework \
             whose path has moved between macOS releases); a host without them still reports \
             cpu/mem/gpu."
                .into()
        }),
    }
}

/// Fails on what every dispatching preflight refuses; an unlisted host with no `hardware` only warns.
/// Why: #2902, #3397.
fn check_endpoints() -> Check {
    match profiles::load_registry(None) {
        Ok(l) => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let mut ledger = darkmux_crew::budget::Ledger::new(darkmux_types::config_access::flows_dir());
            let file = format!("`{}`", l.path.display());
            let owners = darkmux_types::config_enum::machine_port_owners();
            endpoints_status(&l.registry, &owners, &mut |b| ledger.window(&b.endpoint_id, now, b.window.period_secs), &file)
        }
        Err(e) => Check {
            name: "endpoints".into(),
            status: Status::Warn,
            message: format!("can't list endpoints (profile registry load failed: {e:#})"),
            hint: None,
        },
    }
}

/// With no loadable registry, only `lmstudio` passes. Why: #316.
fn check_default_engine() -> Check {
    use darkmux_types::default_engine;
    let (raw, source) = darkmux_types::config_access::default_engine_with_source();
    let resolved = match profiles::load_registry(None) {
        Ok(l) => default_engine::resolve(&raw, source, &l.registry),
        Err(e) => default_engine::resolve_without_registry(&raw, source, &format!("{e:#}")),
    };
    let answers = match &resolved {
        Ok(default_engine::EngineChoice::Endpoint(_)) => {
            Some(engine::local().catalog().map(|c| c.len()).map_err(|e| format!("{e:#}")))
        }
        _ => None,
    };
    default_engine_status(resolved, source, answers)
}

fn default_engine_status(
    resolved: Result<darkmux_types::default_engine::EngineChoice, darkmux_types::config_enum::InvalidSetting>,
    source: darkmux_types::config_access::Source,
    answers: Option<Result<usize, String>>,
) -> Check {
    use darkmux_types::config_access::Source;
    use darkmux_types::default_engine::{self, EngineChoice};
    let name = "default engine".to_string();
    let via = match source {
        Source::BuiltIn => " (built-in)".to_string(),
        Source::Config => format!(" (via config.{})", default_engine::KEY),
        Source::Env => format!(" (via {})", default_engine::ENV),
    };
    match resolved {
        Ok(EngineChoice::Lmstudio) => {
            Check { name, status: Status::Pass, message: format!("{}{via}", default_engine::LMSTUDIO), hint: None }
        }
        Ok(EngineChoice::Endpoint(id)) => match answers {
            Some(Ok(n)) => Check {
                name,
                status: Status::Pass,
                message: format!(
                    "endpoint `{id}`{via}: answers, and would serve {n} model(s); it does not report which it holds"
                ),
                hint: None,
            },
            Some(Err(e)) => Check {
                name,
                status: Status::Fail,
                message: format!("endpoint `{id}`{via} does not answer: {}", first_line(&e)),
                hint: Some(format!(
                    "Start the server `{id}` names (darkmux adopts a running engine and never starts one), or set \
                     `{}` to an engine that is running. Every model that names no endpoint is sent there.",
                    default_engine::KEY
                )),
            },
            None => not_applicable(&name, "the default engine was not asked"),
        },
        Err(invalid) => Check {
            name,
            status: Status::Fail,
            message: invalid.to_string(),
            hint: Some(format!(
                "Every dispatch, mission launch and lab run refuses to start until this is fixed: {}. (#316)",
                default_engine::fix(&invalid.set_in)
            )),
        },
    }
}

fn dispatch_cap_note(limits: Option<&darkmux_types::UsageLimits>) -> String {
    let Some(cap) = limits.and_then(|l| l.dispatch_cap()) else { return String::new() };
    let policy = limits.and_then(|l| l.resolved_policy().ok()).unwrap_or(darkmux_types::BudgetPolicy::Off);
    format!("; per-dispatch cap {cap} tokens ({})", if policy.counts() { "warn" } else { "off" })
}

/// An unmanaged endpoint that declares no `concurrent_calls` runs one at a time. Why: #3035.
fn concurrency_note(kind: darkmux_types::EndpointKind, limits: Option<&darkmux_types::UsageLimits>) -> String {
    match (kind.is_managed(), limits.and_then(|l| l.concurrent_calls)) {
        (true, _) => "; parallelism is the scheduler's".to_string(),
        (false, None) => "; calls run one at a time (no limits.concurrent_calls)".to_string(),
        (false, Some(0)) => "; calls run unbounded in parallel (limits.concurrent_calls 0)".to_string(),
        (false, Some(n)) => format!("; up to {n} calls at once"),
    }
}

fn endpoint_budget_note(
    id: &str,
    ep: &darkmux_types::ModelEndpoint,
    spend: &mut dyn FnMut(&darkmux_crew::budget::EndpointBudget) -> darkmux_crew::budget::WindowEntries,
) -> String {
    let Ok(kind) = ep.kind() else { return String::new() };
    let limits = ep.known_limits();
    let mut notes = dispatch_cap_note(limits);
    notes.push_str(&concurrency_note(kind, limits));
    let Some(limits) = limits else { return notes };
    let window_set = limits.window.as_ref().is_some_and(|w| w.is_set());
    let mut named = ep.clone();
    named.source = darkmux_types::EndpointSource::Named(id.to_string());
    notes.push_str(&match darkmux_crew::budget::EndpointBudget::of(&named) {
        Err(_) => String::new(), // the Fail row names it
        Ok(None) => match limits.resolved_policy() {
            Ok(darkmux_types::BudgetPolicy::Off) if window_set => "; window budget off (nothing is counted)".to_string(),
            _ if window_set => "; window budget unusable (its period does not parse)".to_string(),
            _ => "; no window budget".to_string(),
        },
        Ok(Some(b)) => {
            let entries = spend(&b);
            let tokens: u64 = entries.iter().map(|(_, s)| s.known).sum();
            // A call with an unknown spend makes the figure a floor, and the line says so.
            let unmetered = entries.iter().filter(|(_, s)| !s.metered).count();
            let spent = match unmetered {
                0 => format!("spent {tokens} tokens"),
                n => format!("spent at least {tokens} tokens ({n} with an unknown spend)"),
            };
            let policy = darkmux_types::config_enum::ConfigEnum::token(b.policy);
            let warn_at = b.warn_at.map(|f| format!(", early warning at {:.0}%", f * 100.0)).unwrap_or_default();
            format!("; budget {policy}{warn_at}: {spent} in {} calls over the last {}", entries.len(), b.period)
        }
    });
    notes
}

/// `owners` are the ports LM Studio and darkmux's daemon listen on; `spend` reads one budget's window.
fn endpoints_status(
    registry: &darkmux_types::ProfileRegistry,
    owners: &[darkmux_types::config_enum::PortOwner],
    spend: &mut dyn FnMut(&darkmux_crew::budget::EndpointBudget) -> darkmux_crew::budget::WindowEntries,
    file: &str,
) -> Check {
    let name = "endpoints".to_string();
    let mut bad = darkmux_types::config_enum::bad_endpoint_budget_policies(registry);
    bad.extend(darkmux_types::config_enum::bad_endpoint_hardware(registry));
    bad.extend(darkmux_types::config_enum::bad_endpoint_assistant_prefill(registry));
    let limits = darkmux_types::config_enum::invalid_endpoint_limits(registry);
    let mut invalid = limits.clone();
    invalid.extend(darkmux_types::config_enum::invalid_endpoint_hosts(registry));
    invalid.extend(darkmux_types::config_enum::misplaced_endpoint_hardware(registry));
    invalid.extend(darkmux_types::config_enum::invalid_engine_args(registry));
    // An `identifier` that is LM Studio's name for a load made without one.
    invalid.extend(darkmux_types::config_enum::colliding_identifiers(registry));
    invalid.extend(darkmux_types::config_enum::shared_darkmux_identifiers(registry));
    // rec runs one Flint server per machine. Why: #3453.
    invalid.extend(darkmux_types::config_enum::extra_flint_endpoints(registry));
    invalid.extend(darkmux_types::config_enum::engine_port_collisions(registry, owners));
    if !bad.is_empty() || !invalid.is_empty() {
        let mut problems: Vec<String> = bad.iter().map(|b| format!("{}; {}", b.summary(), b.valid_line())).collect();
        problems.extend(invalid.iter().map(|v| format!("{}: {}", v.set_in, v.problem)));
        let mut fixes: Vec<String> = bad.iter().map(|b| b.fix()).collect();
        if let Some(v) = limits.first() {
            fixes.push(format!("write `limits` in the valid shape, {}", v.valid));
        }
        fixes.extend(invalid[limits.len()..].iter().map(|v| format!("{}: valid {}", v.set_in, v.valid)));
        return Check {
            name,
            status: Status::Fail,
            message: problems.join("; "),
            hint: Some(format!(
                "Every dispatch, mission launch and lab run refuses to start until this is fixed: {}. (#2902)",
                fixes.join("; ")
            )),
        };
    }
    let lines: Vec<String> = registry.endpoints.iter().map(|(id, ep)| endpoint_line(id, ep, spend)).collect();
    let listed = if lines.is_empty() {
        "no `endpoints` declared".to_string()
    } else {
        format!("{} endpoint(s): {}", lines.len(), lines.join("; "))
    };
    let c = uncached_claude_check(&name, &listed, registry, file).unwrap_or(Check { name, status: Status::Pass, message: listed, hint: None });
    with_undeclared_hardware(c, registry, file)
}

fn endpoint_line(
    id: &str,
    ep: &darkmux_types::ModelEndpoint,
    spend: &mut dyn FnMut(&darkmux_crew::budget::EndpointBudget) -> darkmux_crew::budget::WindowEntries,
) -> String {
    if ep.unfilled_slot().is_some() {
        return format!("`{id}`: a sample, not filled in");
    }
    let kind = endpoint_kind_label(ep);
    let dialect = ep.resolved_dialect().map(|d| d.as_str()).unwrap_or("?");
    let credential = credential_label(ep);
    let limits = Some(ep.limits_summary())
        .filter(|s| !s.is_empty())
        .map(|s| format!("; limits {s}"))
        .unwrap_or_default();
    let budget = endpoint_budget_note(id, ep, spend);
    format!("`{id}`: {kind}, {dialect}, {credential}{limits}{budget}")
}

fn credential_label(ep: &darkmux_types::ModelEndpoint) -> String {
    let in_url = ep.url_basic_auth().is_some();
    let sent = match ep.auth.as_ref().map(|a| a.credential_source()) {
        None | Some(darkmux_types::CredentialSource::NoHeader) if in_url => "HTTP Basic from its URL".to_string(),
        None | Some(darkmux_types::CredentialSource::NoHeader) => "no auth header".to_string(),
        Some(darkmux_types::CredentialSource::Env(v)) => format!("credential from env `{v}`"),
        Some(darkmux_types::CredentialSource::Keychain(k)) => format!("credential from Keychain `{k}`"),
        Some(darkmux_types::CredentialSource::Missing { .. }) => "credential unresolved".to_string(),
    };
    // Why no warning: a server that takes only Basic leaves nothing to change: #3793.
    let plain = " (the user name and password in its URL are plain text in the file; if the server also takes a bearer \
                 token or an api-key, name a Keychain item in the endpoint's `auth` instead)";
    format!("{sent}{}", if in_url { plain } else { "" })
}

fn endpoint_kind_label(ep: &darkmux_types::ModelEndpoint) -> String {
    match ep.kind() {
        Ok(darkmux_types::EndpointKind::Managed(darkmux_types::ManagedBackend::Lmstudio)) => {
            "managed (lmstudio)".to_string()
        }
        Ok(darkmux_types::EndpointKind::Managed(darkmux_types::ManagedBackend::Tensorfold)) => format!(
            "managed (tensorfold, port {}; darkmux starts its server when a dispatch needs it)",
            ep.port.unwrap_or_default()
        ),
        Ok(darkmux_types::EndpointKind::Managed(darkmux_types::ManagedBackend::Flint)) => format!(
            "managed (flint, port {}; darkmux starts rec's server when a dispatch needs it)",
            ep.port.unwrap_or_default()
        ),
        Ok(darkmux_types::EndpointKind::Unmanaged) => {
            format!("unmanaged, {}{}", ep.host().unwrap_or_else(|| "no host".to_string()), hardware_note(ep))
        }
        Err(e) => format!("unusable: {e}"),
    }
}

fn hardware_note(ep: &darkmux_types::ModelEndpoint) -> String {
    match ep.hardware_basis() {
        darkmux_types::HardwareBasis::Provider(p) => format!(" ({}, hardware unknown)", p.name),
        darkmux_types::HardwareBasis::Declared(h) => format!(", hardware {}", h.as_str()),
        darkmux_types::HardwareBasis::Undeclared => ", hardware undeclared".to_string(),
        darkmux_types::HardwareBasis::UnreadableHost => ", host unreadable".to_string(),
        darkmux_types::HardwareBasis::Managed | darkmux_types::HardwareBasis::Unusable => String::new(),
    }
}

/// darkmux never guesses from the address, and a lab run needs the answer to be submitted. Why: #3397.
fn undeclared_hardware_endpoints(registry: &darkmux_types::ProfileRegistry) -> Vec<String> {
    registry
        .endpoints
        .iter()
        .filter(|(_, ep)| ep.hardware_basis() == darkmux_types::HardwareBasis::Undeclared)
        .map(|(id, _)| id.clone())
        .collect()
}

fn undeclared_hardware_hint(ids: &[String], registry: &str) -> String {
    let named = ids.iter().map(|id| format!("`endpoints.{id}`")).collect::<Vec<_>>().join(", ");
    format!(
        r#"set "hardware": "submitting-machine" (this machine serves it) or "unknown" (another machine does) on {named} in {registry}, so a lab run on it records which machine's figures it carries; `lab submit` refuses a run that cannot say. (#3397)"#
    )
}

fn with_undeclared_hardware(mut c: Check, registry: &darkmux_types::ProfileRegistry, file: &str) -> Check {
    let undeclared = undeclared_hardware_endpoints(registry);
    if undeclared.is_empty() || c.status == Status::Fail {
        return c;
    }
    let named = undeclared.iter().map(|id| format!("`endpoints.{id}`")).collect::<Vec<_>>().join(", ");
    c.status = Status::Warn;
    c.message.push_str(&format!(
        ". Which machine serves {named} is not declared, so a lab run on it cannot be submitted"
    ));
    let hint = undeclared_hardware_hint(&undeclared, file);
    c.hint = Some(match c.hint.take() {
        Some(h) => format!("{h} Also {hint}"),
        None => hint,
    });
    c
}

fn uncached_claude_check(name: &str, listed: &str, registry: &darkmux_types::ProfileRegistry, file: &str) -> Option<Check> {
    let uncached = uncached_claude_endpoints(registry);
    if uncached.is_empty() {
        return None;
    }
    let named = uncached.iter().map(|id| format!("`endpoints.{id}`")).collect::<Vec<_>>().join(", ");
    Some(Check {
        name: name.to_string(),
        status: Status::Warn,
        message: format!(
            "{listed}. A Claude endpoint declared onto the OpenAI-compatible layer does not cache: every \
             turn pays full input price for the whole conversation again ({named})"
        ),
        hint: Some(uncached_claude_hint(&uncached, file)),
    })
}

fn uncached_claude_hint(ids: &[String], registry: &str) -> String {
    let named = ids.iter().map(|id| format!("`endpoints.{id}`")).collect::<Vec<_>>().join(", ");
    format!(
        r#"set "dialect": "messages" on {named} in {registry}, or remove the dialect (a Claude endpoint speaks `messages` by default), so each is sent Anthropic's native Messages API and its prompt caching applies. (#3173)"#
    )
}

/// Anthropic's OpenAI-compatible layer neither caches nor reports caching. Why: #3173.
fn uncached_claude_endpoints(registry: &darkmux_types::ProfileRegistry) -> Vec<String> {
    registry
        .endpoints
        .iter()
        .filter(|(_, ep)| ep.provider().is_some_and(|p| p.default_dialect == Some(darkmux_types::Dialect::Messages)))
        .filter(|(_, ep)| !matches!(ep.resolved_dialect(), Ok(darkmux_types::Dialect::Messages)))
        .map(|(id, _)| id.clone())
        .collect()
}

/// Opt-in, never part of [`run`]: each probe is a real call that a paid endpoint bills. Why: #1177.
pub fn probe_unmanaged_endpoints() -> Vec<Check> {
    const PROBE_TIMEOUT_SECONDS: u32 = 30;
    let registry = match profiles::load_registry(None) {
        Ok(r) => r,
        Err(e) => {
            return vec![Check {
                name: "probe: unmanaged endpoints".into(),
                status: Status::Warn,
                message: format!(
                    "can't probe remote endpoints (profile registry load failed: {e:#})"
                ),
                hint: None,
            }];
        }
    };

    let mut checks = Vec::new();
    let mut seen: std::collections::HashSet<(String, String, String, String)> =
        std::collections::HashSet::new();

    for (profile_name, profile) in &registry.registry.profiles {
        for model in &profile.models {
            let Some(ep) = model.endpoint.as_ref() else {
                continue;
            };
            // An endpoint that does not resolve is the `profile registry` row's finding. Why: #2902.
            if !matches!(ep.kind(), Ok(darkmux_types::EndpointKind::Unmanaged)) {
                continue;
            }
            // Everything a probe would verify: two credentials on one deployment both probe. Why: #1177.
            let key = (
                ep.url.clone().unwrap_or_default(),
                model.id.clone(),
                ep.api_version.clone().unwrap_or_default(),
                ep.auth
                    .as_ref()
                    .and_then(|a| a.keychain.clone())
                    .unwrap_or_default(),
            );
            if !seen.insert(key) {
                continue; // identical endpoint declaration already probed this run
            }
            let name = format!("probe: {profile_name}/{}", model.id);
            match darkmux_crew::dispatch_internal::probe_unmanaged_endpoint(
                ep,
                &model.id,
                PROBE_TIMEOUT_SECONDS,
            ) {
                Ok(r) => {
                    let served = r
                        .served_model
                        .map(|m| format!(" · served by `{m}`"))
                        .unwrap_or_default();
                    let cost = r
                        .total_tokens
                        .map(|t| format!(" · probe cost {t} tokens"))
                        .unwrap_or_default();
                    checks.push(Check {
                        name,
                        status: Status::Pass,
                        message: format!(
                            "{} — round-trip ok in {}ms{served}{cost}",
                            r.label, r.wall_ms
                        ),
                        hint: None,
                    });
                }
                Err(e) => checks.push(Check {
                    name,
                    status: Status::Fail,
                    message: format!("probe failed: {e:#}"),
                    hint: Some(format!(
                        "The endpoint's own error above is the diagnosis: an auth message means \
                         the Keychain credential is wrong or rotated (copy the new key, then \
                         `{}`); a not-found means the \
                         URL / deployment / api-version is off; a timeout means network. Fix \
                         and re-run `darkmux doctor --probe`.",
                        darkmux_types::endpoint::store_key_command("<item>")
                    )),
                }),
            }
        }
    }

    if checks.is_empty() {
        checks.push(Check {
            name: "probe: unmanaged endpoints".into(),
            status: Status::Pass,
            message: "no profile models declare a remote endpoint — nothing to probe".into(),
            hint: None,
        });
    }
    checks
}

fn check_env_masks_config() -> Check {
    env_masks_config_check(&darkmux_types::config::DarkmuxConfig::load_resolved())
}

/// Only Redis: `enabled: true` shows intent, while `init` writes a default for most other fields. Why: #934.
fn env_masks_config_check(cfg: &darkmux_types::config::DarkmuxConfig) -> Check {
    let name = "env vs config";
    let env_set = std::env::var("DARKMUX_REDIS_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .is_some_and(|s| !s.is_empty());
    let masked = env_set && cfg.redis.as_ref().is_some_and(|r| r.enabled == Some(true));
    if !masked {
        Check {
            name: name.into(),
            status: Status::Pass,
            message: "no env var is shadowing an enabled config.json block".into(),
            hint: None,
        }
    } else {
        Check {
            name: name.into(),
            status: Status::Warn,
            message: "DARKMUX_REDIS_URL shadows your enabled config.redis block (env wins live — the config Redis settings are silently ignored)".into(),
            hint: Some(
                "The shell DARKMUX_REDIS_URL wins over config.redis at every access, so your config Redis block is inert. Fix EITHER way (darkmux can't infer intent): unset DARKMUX_REDIS_URL to use config.redis, OR set config.redis.enabled=false and rely on the env URL. `darkmux doctor -v` shows the resolved Redis source.".into(),
            ),
        }
    }
}

/// Compares version numbers only, so two builds of one version pass; so does a failed probe. Why: #934.
fn check_binary_split_brain() -> Check {
    let name = "darkmux binary";
    let pass = |msg: String| Check {
        name: name.into(),
        status: Status::Pass,
        message: msg,
        hint: None,
    };
    let Ok(out) = std::process::Command::new("which").arg("-a").arg("darkmux").output() else {
        return pass("could not enumerate darkmux on PATH (skipped)".into());
    };
    let mut uniq: Vec<String> = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let p = line.trim().to_string();
        if !p.is_empty() && !uniq.contains(&p) {
            uniq.push(p);
        }
    }
    if uniq.len() < 2 {
        return pass(format!(
            "single darkmux on PATH{}",
            uniq.first().map(|p| format!(" ({p})")).unwrap_or_default()
        ));
    }
    let semver = |p: &str| -> String {
        std::process::Command::new(p)
            .arg("--version")
            .output()
            .ok()
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("?")
                    .to_string()
            })
            .unwrap_or_else(|| "?".into())
    };
    let versions: Vec<(String, String)> = uniq.iter().map(|p| (p.clone(), semver(p))).collect();
    let distinct: std::collections::HashSet<&str> =
        versions.iter().map(|(_, v)| v.as_str()).collect();
    if distinct.len() <= 1 {
        return pass(format!("{} darkmux binaries on PATH, same version", uniq.len()));
    }
    let listing = versions
        .iter()
        .map(|(p, v)| format!("{p} = {v}"))
        .collect::<Vec<_>>()
        .join("; ");
    Check {
        name: name.into(),
        status: Status::Warn,
        message: format!(
            "brew/cargo split-brain — {} darkmux binaries at different versions: {}",
            uniq.len(),
            listing
        ),
        hint: Some(
            "An interactive shell and a launchd/service daemon can resolve different darkmux binaries (PATH order differs), so the daemon may serve an older flow-schema than the CLI. Align them: reinstall the stale one (`cargo install --path .` or `brew upgrade darkmux`), or remove the duplicate so one version is on PATH.".into(),
        ),
    }
}

fn check_flow_sink_health() -> Check {
    let status = darkmux_flow::collect_status();
    let composition = status.sinks.composition.clone();
    match status.overall_state {
        darkmux_flow::HealthState::Ok => Check {
            name: "flow sink health".into(),
            status: Status::Pass,
            message: format!(
                "{composition} healthy · schema {} · {} day file(s)",
                status.schema_version, status.disk.day_files
            ),
            hint: None,
        },
        // A state a newer darkmux wrote: neither a pass nor a failure. Why: #3035.
        darkmux_flow::HealthState::Unknown => Check {
            name: "flow sink health".into(),
            status: Status::Warn,
            message: format!("{composition} · the sink health state is one this darkmux does not know"),
            hint: Some("Upgrade darkmux, then run `darkmux flow status` for full detail.".into()),
        },
        darkmux_flow::HealthState::Warn => {
            let reasons = if status.warn_reasons.is_empty() {
                "(no specific warn reasons captured)".to_string()
            } else {
                status.warn_reasons.join(", ")
            };
            Check {
                name: "flow sink health".into(),
                status: Status::Warn,
                message: format!("{composition} · warnings: {reasons}"),
                hint: Some(
                    "Run `darkmux flow status` for full detail. Common fixes: \
                     start Redis (`brew services start redis`) if `redis_unreachable`; \
                     raise `DARKMUX_REDIS_MAXLEN` if `redis_stream_near_maxlen`; \
                     upgrade the lagging writer in the fleet if `schema_skew_detected`."
                        .into(),
                ),
            }
        }
        darkmux_flow::HealthState::Fail => {
            let reasons = if status.fail_reasons.is_empty() {
                "(no specific failure reasons captured)".to_string()
            } else {
                status.fail_reasons.join(", ")
            };
            Check {
                name: "flow sink health".into(),
                status: Status::Fail,
                message: format!("{composition} · failures: {reasons}"),
                hint: Some(
                    "Run `darkmux flow status` for diagnostic detail. Sink configuration is broken — \
                     flow records may be silently dropped."
                        .into(),
                ),
            }
        }
    }
}

/// A dispatch fails when its role has no `.md` prompt; this shows it first. Why: #141.
fn check_crew_role_prompt_coverage() -> Check {
    use darkmux_crew::loader::{builtin_role_prompt_ids, builtin_roles_ids};
    let manifests = builtin_roles_ids();
    let prompts: std::collections::HashSet<&str> = builtin_role_prompt_ids().into_iter().collect();
    let missing: Vec<&str> = manifests
        .into_iter()
        .filter(|id| !prompts.contains(id))
        .collect();
    role_prompt_coverage_status(&missing)
}

fn role_prompt_coverage_status(missing: &[&str]) -> Check {
    if missing.is_empty() {
        Check {
            name: "crew role prompt coverage".into(),
            status: Status::Pass,
            message: "every builtin role manifest has a `.md` prompt".into(),
            hint: None,
        }
    } else {
        let list = missing
            .iter()
            .map(|id| format!("`{id}`"))
            .collect::<Vec<_>>()
            .join(", ");
        Check {
            name: "crew role prompt coverage".into(),
            status: Status::Warn,
            message: format!(
                "{} role manifest(s) ship without `.md` prompts and cannot be dispatched: {list}",
                missing.len()
            ),
            hint: Some(format!(
                "Author the missing prompts at `templates/builtin/roles/<id>.md` and \
                 add them to `BUILTIN_ROLE_PROMPTS` in `crates/darkmux-crew/src/loader.rs`. Operators can \
                 override at `{}/<id>.md`.",
                home_display(&darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser).root.join("roles"))
            )),
        }
    }
}

/// Keeps the account name out of doctor output pasted into an issue. Why: #3081.
fn home_display(path: &std::path::Path) -> String {
    match dirs::home_dir().and_then(|h| path.strip_prefix(&h).ok().map(|r| r.to_path_buf())) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// Every loaded rule: a manifest's own check never sees a rule no manifest names. Why: #1959.
fn check_rules_registry() -> Check {
    let user_dir = darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser)
        .root
        .join("rules");
    build_rules_check(Some(&user_dir))
}

fn build_rules_check(user_dir: Option<&std::path::Path>) -> Check {
    let (embedded_only, _) = darkmux_crew::rules::load_all(None);
    let (map, mut warnings) = darkmux_crew::rules::load_all(user_dir);

    for rule in map.values() {
        warnings.extend(darkmux_crew::rules::thin_rule_warnings(rule));
    }

    let user_file_count = user_dir
        .and_then(|d| std::fs::read_dir(d).ok())
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("json"))
                .count()
        })
        .unwrap_or(0);

    let provenance = match user_dir {
        Some(d) if user_file_count > 0 => format!(
            "{} built-in, {} user-tier file(s) at {}",
            embedded_only.len(),
            user_file_count,
            d.display()
        ),
        _ => format!("{} built-in, no user tier", embedded_only.len()),
    };

    let message = format!("{} rule(s) loaded ({provenance})", map.len());

    if warnings.is_empty() {
        Check { name: "rules".into(), status: Status::Pass, message, hint: None }
    } else {
        Check {
            name: "rules".into(),
            status: Status::Warn,
            message: format!("{message} — {}", warnings.join("; ")),
            hint: Some(
                "Fix the named rule file(s) under `<darkmux root>/rules/`, or drop the empty \
                 `applies_to`/`prefilter` field so the rule actually matches something."
                    .into(),
            ),
        }
    }
}

fn eureka_checks() -> Vec<Check> {
    let ctx = eureka::Context::collect();
    eureka::evaluate_all(&ctx)
        .into_iter()
        .map(|(def, verdict)| match verdict {
            eureka::Verdict::Pass => Check {
                name: format!("eureka: {}", def.id),
                status: Status::Pass,
                message: def.name.clone(),
                hint: None,
            },
            eureka::Verdict::PassWith(message) => Check {
                name: format!("eureka: {}", def.id),
                status: Status::Pass,
                message: format!("{} · {message}", def.name),
                hint: None,
            },
            eureka::Verdict::Fire { severity, message } => Check {
                name: format!("eureka: {}", def.id),
                status: match severity {
                    eureka::Severity::Warn => Status::Warn,
                    eureka::Severity::Fail => Status::Fail,
                },
                message: format!("{}: {message}", def.name),
                hint: Some(def.fix_hint),
            },
            eureka::Verdict::Skipped(reason) => Check {
                name: format!("eureka: {}", def.id),
                status: Status::Pass,
                message: format!("(skipped: {reason})"),
                hint: None,
            },
        })
        .collect()
}


/// Matches `.Web["<host>:<port>"].Handlers["/"].Proxy`. A proxy to the daemon's own `bind` host counts,
/// not just one to loopback. Why: #2782.
fn parse_tailnet_viewer_url(json: &str, bind: &str, port: u16) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let web = v.get("Web")?.as_object()?;
    let want_loopback = format!("http://127.0.0.1:{port}");
    let want_localhost = format!("http://localhost:{port}");
    let want_bind = format!(
        "http://{}",
        darkmux_types::config_access::format_client_addr(bind, port)
    );
    for (hostport, cfg) in web {
        let proxies_to_us = cfg
            .get("Handlers")
            .and_then(|h| h.as_object())
            .map(|handlers| {
                handlers.values().any(|h| {
                    h.get("Proxy")
                        .and_then(|p| p.as_str())
                        .map(|p| p == want_loopback || p == want_localhost || p == want_bind)
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false);
        if proxies_to_us {
            return Some(served_url(&v, hostport));
        }
    }
    None
}

/// `TCP[port].HTTPS` gives the scheme when present, else the port does. Why: #3779.
fn served_url(status: &serde_json::Value, hostport: &str) -> String {
    let (host, port) = hostport.rsplit_once(':').unwrap_or((hostport, "80"));
    let https = status
        .pointer(&format!("/TCP/{port}/HTTPS"))
        .and_then(|h| h.as_bool())
        .unwrap_or(port == "443");
    let (scheme, default_port) = if https { ("https", "443") } else { ("http", "80") };
    if port == default_port {
        format!("{scheme}://{host}/")
    } else {
        format!("{scheme}://{host}:{port}/")
    }
}

/// `None` on any failure: a missing tailnet URL is never an error.
fn tailnet_viewer_url(bind: &str, port: u16) -> Option<String> {
    tailnet_viewer_url_bounded(bind, port, TAILNET_PROBE_TIMEOUT)
}

/// Short: someone is waiting, and the loopback fallback is always correct. Why: #1569.
const TAILNET_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1500);

/// A wedged `tailscaled` blocks the CLI forever, so it is killed at `timeout`. Why: #1569.
fn tailnet_viewer_url_bounded(
    bind: &str,
    port: u16,
    timeout: std::time::Duration,
) -> Option<String> {
    use darkmux_fleet::overlay;
    let (ok, out, _) = overlay::run_bounded(&overlay::tool_path(), &["serve", "status", "--json"], timeout).ok()?;
    if !ok {
        return None;
    }
    parse_tailnet_viewer_url(&String::from_utf8_lossy(&out), bind, port)
}

/// `hub` and `peer` prefer the tailnet: a loopback link clicked over SSH opens the wrong machine's daemon.
/// The direct address honors `serve.bind`. Why: #1569, #2782.
pub fn viewer_link_base(port: u16) -> String {
    let bind = darkmux_types::config_access::serve_bind();
    let direct = format!(
        "http://{}/",
        darkmux_types::config_access::format_client_addr(&bind, port)
    );
    if !darkmux_types::style::colorize_enabled() {
        return direct;
    }
    match darkmux_types::config_access::fleet_mode() {
        Ok(darkmux_types::config::FleetMode::Standalone) => direct,
        Ok(_) => tailnet_viewer_url(&bind, port).unwrap_or(direct),
        // Said aloud, never silently read as `standalone`. Why: #2947.
        Err(bad) => {
            eprintln!("{}", darkmux_types::style::warn(&format!("{bad} (viewer links use the direct address)")));
            direct
        }
    }
}

/// Port and bind resolve separately, so each names its own source. Why: #2765.
fn serve_address_provenance() -> String {
    use darkmux_types::config_access::Source;
    let port_src = match darkmux_types::config_access::serve_port_with_source().1 {
        Source::Env => "port from DARKMUX_SERVE_PORT env",
        Source::Config => "port from config.serve.port",
        Source::BuiltIn => "port default",
    };
    let bind_src = match darkmux_types::config_access::serve_bind_with_source().1 {
        Source::Env => "bind from DARKMUX_SERVE_BIND env",
        Source::Config => "bind from config.serve.bind",
        Source::BuiltIn => "bind default",
    };
    format!("{port_src}, {bind_src}")
}

/// Reads config only, so it answers while the daemon is down (#2765).
/// Prints the listen address, and the client address when it differs (#2782).
fn check_serve_address() -> Check {
    let listen = darkmux_types::config_access::serve_listen_addr();
    let client = darkmux_types::config_access::serve_client_addr();
    let provenance = serve_address_provenance();
    let message = if listen == client {
        format!("{listen} ({provenance})")
    } else {
        format!("{listen} ({provenance}) · clients on this machine probe {client}")
    };
    Check {
        name: "serve address".into(),
        status: Status::Pass,
        message,
        hint: None,
    }
}

fn check_daemon_reachable() -> Check {
    // The resolved address, preferring the running daemon's own record. Why: #2765.
    let endpoint = darkmux_types::config_access::serve_client_endpoint();
    let host = endpoint.addr.rsplit_once(':').map(|(h, _)| h).unwrap_or("127.0.0.1");
    let mut check = check_daemon_reachable_impl(host, endpoint.port);
    check.message = format!("{} · address {}", check.message, endpoint.source.describe());
    check
}

/// `/health` always carries `darkmux_version`. Why: #1665.
fn response_names_darkmux(response: &str) -> bool {
    let Some(body_start) = response.find("\r\n\r\n") else { return false };
    let body = &response[body_start + 4..];
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("darkmux_version").cloned())
        .is_some()
}

fn http_header_end(data: &[u8]) -> Option<usize> {
    data.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

fn http_content_length(headers: &str) -> Option<usize> {
    headers
        .lines()
        .find_map(|l| l.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case("content-length")))
        .and_then(|(_, v)| v.trim().parse().ok())
}

/// Headers and body can arrive in separate reads. Why: #1665.
fn read_full_http_response(stream: &mut std::net::TcpStream) -> Vec<u8> {
    const MAX_RESPONSE_BYTES: usize = 64 * 1024;
    const TOTAL_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);
    let deadline = std::time::Instant::now() + TOTAL_BUDGET;

    let mut data: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        if std::time::Instant::now() >= deadline || data.len() >= MAX_RESPONSE_BYTES {
            break;
        }
        match stream.read(&mut chunk) {
            Ok(0) => break, // peer closed — the normal end for `Connection: close`
            Ok(n) => {
                data.extend_from_slice(&chunk[..n]);
                if let Some(header_end) = http_header_end(&data) {
                    let headers = String::from_utf8_lossy(&data[..header_end]);
                    match http_content_length(&headers) {
                        Some(len) if data.len() >= header_end + len => break,
                        Some(_) => continue, // headers in, body still arriving
                        None => continue,    // no Content-Length — wait for EOF/timeout
                    }
                }
            }
            Err(_) => break, // timeout or error — use whatever arrived so far
        }
    }
    data
}

fn check_daemon_reachable_impl(host: &str, port: u16) -> Check {
    fetch_health(&format!("{host}:{port}"))
        .map_or_else(|unanswered| unanswered, |response| health_answer_row(host, port, &response))
}

fn daemon_reachable_warning(message: String, hint: Option<String>) -> Check {
    Check { name: DAEMON_CHECK_NAME.into(), status: Status::Warn, message, hint }
}

fn start_daemon_hint() -> Option<String> {
    Some("run `darkmux serve` to start the daemon for live viewing features".into())
}

/// The whole `/health` response, or the row saying why there is none.
fn fetch_health(addr: &str) -> std::result::Result<String, Check> {
    let mut stream = connect_to_daemon(addr)?;
    let request = format!("GET /health HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).ok();
    stream.flush().ok();

    let data = read_full_http_response(&mut stream);
    if data.is_empty() {
        return Err(daemon_reachable_warning(
            format!("daemon at {addr} not responding to HTTP"),
            start_daemon_hint(),
        ));
    }
    Ok(String::from_utf8_lossy(&data).into_owned())
}

fn connect_to_daemon(addr: &str) -> std::result::Result<std::net::TcpStream, Check> {
    // `serve.bind` may be a name, so this resolves. Why: #2765.
    let resolved = std::net::ToSocketAddrs::to_socket_addrs(addr).ok().and_then(|mut it| it.next());
    let Some(resolved) = resolved else {
        return Err(daemon_reachable_warning(format!("invalid address {addr}"), None));
    };
    let stream = std::net::TcpStream::connect_timeout(&resolved, std::time::Duration::from_millis(500))
        .map_err(|_| {
            daemon_reachable_warning(
                format!("daemon not reachable at {addr} (connection refused)"),
                start_daemon_hint(),
            )
        })?;
    bound_exchange(&stream).map_err(|_| socket_timeouts_refused_row(addr))?;
    Ok(stream)
}

/// Without these a read could hang. Why: #104.
fn bound_exchange(stream: &std::net::TcpStream) -> std::io::Result<()> {
    let to = Some(std::time::Duration::from_millis(1000));
    stream.set_read_timeout(to)?;
    stream.set_write_timeout(to)
}

fn socket_timeouts_refused_row(addr: &str) -> Check {
    daemon_reachable_warning(
        format!(
            "daemon at {addr} answered TCP but the probe couldn't set socket timeouts — skipping read to avoid hang"
        ),
        Some(
            "system may not support socket timeouts on this socket type; probe will work after daemon restart or OS update"
                .into(),
        ),
    )
}

fn health_answer_row(host: &str, port: u16, response: &str) -> Check {
    let addr = format!("{host}:{port}");
    if !response.starts_with("HTTP/1.1 200") {
        let first_line = response.lines().next().unwrap_or("");
        return daemon_reachable_warning(
            format!("daemon not responding correctly at {addr}: {first_line}"),
            Some(format!(
                "ensure `darkmux serve` is running (port {port} may be held by another process)"
            )),
        );
    }
    // A 200 alone is not identity: any server can hold the port. Why: #1665.
    if !response_names_darkmux(response) {
        return daemon_reachable_warning(
            format!(
                "something answered 200 at {addr}/health but the body doesn't look like \
                 darkmux's — no `darkmux_version` field. Possibly another process holding \
                 this port."
            ),
            Some(format!(
                "run `darkmux serve` on a free port, or check what's already listening on \
                 {port} (`lsof -i :{port}`)"
            )),
        );
    }
    let phone = tailnet_viewer_url(host, port).map(|tn| format!(" · phone {tn}")).unwrap_or_default();
    Check {
        name: DAEMON_CHECK_NAME.into(),
        status: Status::Pass,
        message: format!("reachable · viewer http://{addr}/{phone}"),
        hint: None,
    }
}


/// Staleness rows warn, never fail: an old daemon can be the operator's choice. Why: #1461.
const DAEMON_FRESHNESS_CHECK_NAME: &str = "daemon freshness";

const BINARY_SOURCE_CHECK_NAME: &str = "binary vs source";

const RUNTIME_IMAGE_CHECK_NAME: &str = "runtime image freshness";

/// A Pass that says why, never a warning whose fix cannot fix anything. Why: #1461.
pub(crate) fn not_applicable(name: &str, reason: &str) -> Check {
    Check {
        name: name.into(),
        status: Status::Pass,
        message: format!("(not applicable: {reason})"),
        hint: None,
    }
}

/// `None` on a failed spawn or at `timeout`, so a wedged tool never hangs doctor. Why: #1276.
fn bounded_output(cmd: &mut Command, timeout: std::time::Duration) -> Option<std::process::Output> {
    let mut child = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return child.wait_with_output().ok(),
            Ok(None) => {}
            Err(_) => return None,
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}


/// `None` on any failure: a dead socket means "not running".
fn loopback_http_body(host: &str, port: u16, path: &str) -> Option<String> {
    let addr: std::net::SocketAddr = format!("{host}:{port}").parse().ok()?;
    let mut stream =
        std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(500)).ok()?;
    let to = std::time::Duration::from_millis(1000);
    stream.set_read_timeout(Some(to)).ok()?;
    stream.set_write_timeout(Some(to)).ok()?;

    let request =
        format!("GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).ok()?;
    stream.flush().ok()?;

    // Capped, since anything may hold the port. Why: #1461.
    let mut buf = Vec::new();
    std::io::Read::by_ref(&mut stream)
        .take(64 * 1024)
        .read_to_end(&mut buf)
        .ok()?;
    let response = String::from_utf8_lossy(&buf).into_owned();
    if !response.starts_with("HTTP/1.1 200") {
        return None;
    }
    response.split_once("\r\n\r\n").map(|(_, b)| b.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DaemonBuild {
    /// The package version plus the short SHA.
    build: String,
    /// `None` when the daemon could not stat its own binary.
    binary_mtime: Option<u64>,
}

fn parse_daemon_build(health_body: &str) -> Option<DaemonBuild> {
    let v: serde_json::Value = serde_json::from_str(health_body).ok()?;
    let build = v.get("build").and_then(|b| b.as_str())?;
    Some(DaemonBuild {
        build: build.to_string(),
        binary_mtime: v.get("binary_mtime").and_then(|m| m.as_u64()),
    })
}

/// Seconds since the Unix epoch.
fn installed_binary_mtime() -> Option<u64> {
    let path = env::current_exe().ok()?;
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(
        modified
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs(),
    )
}

/// As `45s`, `12m`, `3h 4m` or `2d 5h`.
fn fmt_age(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86399 => match (secs / 3600, (secs % 3600) / 60) {
            (h, 0) => format!("{h}h"),
            (h, m) => format!("{h}h {m}m"),
        },
        _ => match (secs / 86400, (secs % 86400) / 3600) {
            (d, 0) => format!("{d}d"),
            (d, h) => format!("{d}d {h}h"),
        },
    }
}

fn check_daemon_freshness() -> Check {
    let addr = darkmux_types::config_access::serve_client_addr();
    let host = addr.rsplit_once(':').map(|(h, _)| h).unwrap_or("127.0.0.1").to_string();
    let running = loopback_http_body(&host, darkmux_types::config_access::serve_client_port(), "/health")
        .as_deref()
        .and_then(parse_daemon_build);
    classify_daemon_freshness(
        running,
        &darkmux_types::build_version(),
        installed_binary_mtime(),
    )
}

const DAEMON_DOCKER_CHECK_NAME: &str = "daemon docker";

/// They differ after a `config set` until the daemon restarts. Why: #3112.
fn check_daemon_sandbox() -> Check {
    let addr = darkmux_types::config_access::serve_client_addr();
    let host = addr.rsplit_once(':').map(|(h, _)| h).unwrap_or("127.0.0.1").to_string();
    let health = loopback_http_body(&host, darkmux_types::config_access::serve_client_port(), "/health");
    daemon_sandbox_row(&health.as_deref().map(daemon_reported_sandbox).unwrap_or_default())
}

fn daemon_sandbox_row(reported: &DaemonSandbox) -> Check {
    let name = "daemon sandbox";
    match (&reported.own, &reported.configured) {
        (Some(own), Some(configured)) if own != configured => Check {
            name: name.into(),
            status: Status::Warn,
            message: format!(
                "the running darkmux serve daemon's own work runs in `{own}` (its start-time setting) until it restarts; \
                 `runtime.sandbox` is now `{configured}`, which every process it starts already uses"
            ),
            hint: Some("restart the daemon to bring its own work in line: `brew services restart darkmux`, or restart `darkmux serve`".into()),
        },
        (Some(own), _) => Check { name: name.into(), status: Status::Pass, message: format!("the running darkmux serve daemon runs `{own}`"), hint: None },
        _ => not_applicable(name, "no running darkmux serve daemon reports its sandbox"),
    }
}

/// Doctor's shell is not the daemon's: a brew service can run with launchd's bare PATH. Why: #3423.
fn check_daemon_docker(cli: &Result<darkmux_sandbox::BackendKind, String>) -> Check {
    let addr = darkmux_types::config_access::serve_client_addr();
    let host = addr.rsplit_once(':').map(|(h, _)| h).unwrap_or("127.0.0.1").to_string();
    let health = loopback_http_body(&host, darkmux_types::config_access::serve_client_port(), "/health");
    let reported = health.as_deref().map(daemon_reported_sandbox).unwrap_or_default();
    if let Some(reason) = daemon_docker_gate(&reported, cli) {
        return not_applicable(DAEMON_DOCKER_CHECK_NAME, &reason);
    }
    let (daemon, listener_on) = health.as_deref().map(parse_daemon_docker).unwrap_or((None, false));
    let in_panel = env::var_os("DARKMUX_PANEL").is_some();
    classify_daemon_docker(daemon, darkmux_sandbox::DockerBackend::on_path(), listener_on, in_panel)
}

/// `own` is its start-time setting; `configured` is what a process it starts now runs in. Why: #3112.
#[derive(Debug, Default, Clone, PartialEq)]
struct DaemonSandbox {
    own: Option<String>,
    configured: Option<String>,
}

fn daemon_reported_sandbox(health_body: &str) -> DaemonSandbox {
    let v = serde_json::from_str::<serde_json::Value>(health_body).unwrap_or_default();
    let field = |k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
    DaemonSandbox { own: field("sandbox"), configured: field("sandbox_configured") }
}

#[cfg(test)]
fn daemon_sandbox_other_than_docker(health_body: &str) -> Option<String> {
    daemon_reported_sandbox(health_body).own.filter(|s| s != darkmux_types::config::SandboxKind::Docker.as_str())
}

/// The daemon's reports decide; `cli` counts only when it reports nothing. Why: #3112.
fn daemon_docker_gate(daemon: &DaemonSandbox, cli: &Result<darkmux_sandbox::BackendKind, String>) -> Option<String> {
    let docker = darkmux_types::config::SandboxKind::Docker.as_str();
    let reported: Vec<&str> = [daemon.own.as_deref(), daemon.configured.as_deref()].into_iter().flatten().collect();
    match reported.as_slice() {
        r if r.contains(&docker) => None,
        [other, ..] => Some(format!("the running darkmux serve daemon's sandbox is `{other}`, so it needs no docker")),
        [] => match cli {
            Ok(darkmux_sandbox::BackendKind::Docker) => None,
            Ok(kind) => Some(format!("Docker is not needed: `runtime.sandbox` is `{}`", darkmux_sandbox::setting_value(*kind))),
            Err(_) => Some("no sandbox can run here, so Docker is not asked (see `sandbox`)".to_string()),
        },
    }
}

/// A `waiting` listener retries until it binds, so it counts as on; `not started` is final. Why: #3423.
fn parse_daemon_docker(health_body: &str) -> (Option<bool>, bool) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(health_body) else { return (None, false) };
    let docker = v.get("docker_on_path").and_then(|d| d.as_bool());
    let listener_on = v
        .get("fleet_listener")
        .and_then(|l| l.as_str())
        .is_some_and(|l| ["listening", "starting", "waiting"].iter().any(|on| l.starts_with(on)));
    (docker, listener_on)
}

/// In the viewer's panel doctor is the daemon's child, so `shell` says nothing new. Why: #3423.
fn classify_daemon_docker(daemon: Option<bool>, shell: bool, listener_on: bool, in_panel: bool) -> Check {
    match daemon {
        None => not_applicable(
            DAEMON_DOCKER_CHECK_NAME,
            "no running darkmux serve daemon reports whether it finds `docker`",
        ),
        Some(true) => Check {
            name: DAEMON_DOCKER_CHECK_NAME.into(),
            status: Status::Pass,
            message: "the running darkmux serve daemon finds `docker` on its own PATH".into(),
            hint: None,
        },
        // The `docker runtime` row already says so.
        Some(false) if !shell && !in_panel => not_applicable(
            DAEMON_DOCKER_CHECK_NAME,
            "neither this shell nor the daemon finds `docker` (see `docker runtime`)",
        ),
        Some(false) => daemon_without_docker(listener_on, in_panel),
    }
}

/// Only the listener runs dispatches; without it the daemon loses just its orphan cleanup. Why: #3423.
fn daemon_without_docker(listener_on: bool, in_panel: bool) -> Check {
    let who = if in_panel {
        "the running darkmux serve daemon cannot find `docker` on its own PATH"
    } else {
        "the running darkmux serve daemon cannot find `docker` on its own PATH (this shell can)"
    };
    let (status, effect) = if listener_on {
        (Status::Fail, "so every dispatch it accepts from a fleet peer fails before its container starts")
    } else {
        (
            Status::Warn,
            "so it can't clean up orphaned dispatch containers, and a dispatch would fail once \
             its fleet listener runs",
        )
    };
    let check_first = if in_panel { "if `command -v docker` works in your terminal, the daemon's PATH is the problem: " } else { "" };
    Check {
        name: DAEMON_DOCKER_CHECK_NAME.into(),
        status,
        message: format!("{who}, {effect}"),
        hint: Some(format!(
            "{check_first}as a brew service: `brew upgrade darkmux && brew services restart darkmux` \
             (the formula gives the service a PATH since 5.9.1_1); otherwise restart \
             `darkmux serve` from a shell where `command -v docker` works, or add docker's \
             directory to the PATH its service manager starts it with"
        )),
    }
}

fn restart_daemon_hint() -> Option<String> {
    Some(
        "restart it: stop the running `darkmux serve` (Ctrl-C in its terminal, or \
         `pkill -f 'darkmux serve'`) and start it again"
            .into(),
    )
}

/// The build tag misses a reinstall at the same commit from an uncommitted tree; the mtime catches it.
/// Why: #1461.
fn classify_daemon_freshness(
    running: Option<DaemonBuild>,
    installed_build: &str,
    installed_mtime: Option<u64>,
) -> Check {
    let Some(running) = running else {
        // A daemon too old to report a build lands here too.
        return not_applicable(
            DAEMON_FRESHNESS_CHECK_NAME,
            "no darkmux serve daemon reporting a build id on this machine",
        );
    };
    let warn = |message: String| Check {
        name: DAEMON_FRESHNESS_CHECK_NAME.into(),
        status: Status::Warn,
        message,
        hint: restart_daemon_hint(),
    };
    match running {
        DaemonBuild { build, .. } if build != installed_build => warn(format!(
            "a darkmux serve daemon is running a DIFFERENT build ({build}) than this binary \
             ({installed_build}) — it serves its in-memory code until restarted, so anything you \
             verify against it is testing that build, not this one"
        )),
        DaemonBuild {
            build,
            binary_mtime: Some(daemon_mtime),
        } if installed_mtime.is_some_and(|installed| installed != daemon_mtime) => {
            let installed = installed_mtime.unwrap_or(daemon_mtime);
            if installed > daemon_mtime {
                warn(format!(
                    "a darkmux serve daemon is running the binary as it was {} ago, but the \
                     darkmux on disk was reinstalled since ({build} both times — the build id \
                     cannot tell them apart, the install time can). The daemon serves its \
                     in-memory code until restarted, so anything you verify against it is \
                     testing the PREVIOUS build",
                    fmt_age(installed.saturating_sub(daemon_mtime))
                ))
            } else {
                // A restart would load the older binary on disk, so the fix is to refresh this CLI. Why: #1461.
                Check {
                    name: DAEMON_FRESHNESS_CHECK_NAME.into(),
                    status: Status::Warn,
                    message: format!(
                        "a darkmux serve daemon is running a binary written {} AFTER the darkmux \
                         you just ran ({build} both times) — they are different files, so the \
                         daemon is not serving the code THIS CLI is built from",
                        fmt_age(daemon_mtime.saturating_sub(installed))
                    ),
                    hint: Some(
                        "the daemon is newer than this CLI — rebuild + install this tree if you \
                         meant to catch up to it: `cargo install --path .` (restarting the daemon \
                         would instead load the OLDER on-disk binary)"
                            .into(),
                    ),
                }
            }
        }
        DaemonBuild { build, .. } => Check {
            name: DAEMON_FRESHNESS_CHECK_NAME.into(),
            status: Status::Pass,
            message: format!("running daemon matches this binary ({build})"),
            hint: None,
        },
    }
}


/// Reads `2.0.0 (a1b2c3d)`, `2.0.0 (a1b2c3d✱)` from a dirty tree, and `2.0.0 (release a1b2c3d)`.
/// `None` when the build names no commit. Why: #3373, #3420.
fn built_from_sha(build_version: &str) -> Option<String> {
    let start = build_version.find('(')? + 1;
    let end = build_version.rfind(')')?;
    let tag = build_version.get(start..end)?.trim();
    let tag = tag.strip_prefix("release").map(str::trim).unwrap_or(tag);
    if tag.is_empty() {
        return None;
    }
    Some(tag.trim_end_matches('\u{2731}').to_string())
}

/// Both halves matter: neither another Rust checkout nor a tarball with no `.git` may warn. Why: #1461.
fn find_darkmux_source_root(start: &std::path::Path) -> Option<PathBuf> {
    for dir in start.ancestors() {
        let manifest = dir.join("Cargo.toml");
        if !dir.join(".git").exists() || !manifest.exists() {
            continue;
        }
        let Ok(body) = std::fs::read_to_string(&manifest) else {
            continue;
        };
        if body.contains("[workspace]") && body.contains("darkmux-types") {
            return Some(dir.to_path_buf());
        }
    }
    None
}

fn source_head_sha(root: &std::path::Path) -> Option<String> {
    let out = bounded_output(
        &mut darkmux_types::host_git::HostGit::trusted(root).command(&["rev-parse", "--short", "HEAD"]),
        std::time::Duration::from_secs(5),
    )?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!sha.is_empty()).then_some(sha)
}

fn check_binary_vs_source() -> Check {
    let head = env::current_dir()
        .ok()
        .as_deref()
        .and_then(find_darkmux_source_root)
        .as_deref()
        .and_then(source_head_sha);
    binary_vs_source(&darkmux_types::build_version(), head.as_deref())
}

/// A release binary beside a source clone is normal: never advise installing a second darkmux. Why: #3778.
fn binary_vs_source(build_version: &str, head: Option<&str>) -> Check {
    let built = built_from_sha(build_version);
    let release = build_version.contains("(release");
    if let (true, Some(b), Some(h)) = (release, built.as_deref(), head) {
        if !same_commit(b, h) {
            return classify_binary_vs_source(None, head);
        }
    }
    classify_binary_vs_source(built.as_deref(), head)
}

/// Builds stamp 7 characters; the source tree may give more.
fn same_commit(a: &str, b: &str) -> bool {
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    !short.is_empty() && long.starts_with(short)
}

fn classify_binary_vs_source(built: Option<&str>, head: Option<&str>) -> Check {
    let Some(head) = head else {
        return not_applicable(
            BINARY_SOURCE_CHECK_NAME,
            "not running from a darkmux source tree",
        );
    };
    let Some(built) = built else {
        return not_applicable(
            BINARY_SOURCE_CHECK_NAME,
            "this binary is a packaged build with no source commit to compare",
        );
    };
    if same_commit(built, head) {
        return Check {
            name: BINARY_SOURCE_CHECK_NAME.into(),
            status: Status::Pass,
            message: format!("running binary was built from this tree's HEAD ({head})"),
            hint: None,
        };
    }
    Check {
        name: BINARY_SOURCE_CHECK_NAME.into(),
        status: Status::Warn,
        message: format!(
            "the darkmux you are running was built from {built}, but this source tree's HEAD is \
             {head} — your latest code is NOT in the binary under test"
        ),
        hint: Some("rebuild + install it: `cargo install --path .`".into()),
    }
}


#[derive(Debug, Clone, PartialEq, Eq)]
struct LocalRuntimeTag {
    tag: String,
    label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RuntimeImageProbe {
    /// Never a warning: doctor does not require Docker.
    NotApplicable(String),
    Tags(Vec<LocalRuntimeTag>),
}

fn probe_runtime_image() -> RuntimeImageProbe {
    use darkmux_crew::runtime_image::RUNTIME_IMAGE_REPO;
    let timeout = std::time::Duration::from_secs(5);
    let Some(list) = bounded_output(&mut runtime_image_list_command(), timeout) else {
        return RuntimeImageProbe::NotApplicable("`docker` not available".into());
    };
    if !list.status.success() {
        return RuntimeImageProbe::NotApplicable("the Docker daemon did not answer".into());
    }
    let tags = parse_runtime_image_tags(&String::from_utf8_lossy(&list.stdout));
    if tags.is_empty() {
        return RuntimeImageProbe::NotApplicable(format!("no local `{RUNTIME_IMAGE_REPO}` image"));
    }
    let Some(out) = bounded_output(&mut runtime_image_labels_command(&tags), timeout) else {
        return RuntimeImageProbe::NotApplicable("`docker image inspect` did not answer".into());
    };
    match pair_runtime_image_labels(&tags, &String::from_utf8_lossy(&out.stdout)) {
        Some(paired) if out.status.success() => RuntimeImageProbe::Tags(paired),
        _ => RuntimeImageProbe::NotApplicable("could not read the local images' labels".into()),
    }
}

fn runtime_image_list_command() -> std::process::Command {
    darkmux_sandbox::DockerBackend::images(darkmux_crew::runtime_image::RUNTIME_IMAGE_REPO, "{{.Repository}}:{{.Tag}}")
}

/// One label per line, in the order of `tags`.
fn runtime_image_labels_command(tags: &[String]) -> std::process::Command {
    let label = darkmux_crew::runtime_image::RUNTIME_IMAGE_VERSION_LABEL;
    let format = format!("{{{{index .Config.Labels \"{label}\"}}}}");
    darkmux_sandbox::DockerBackend::image_inspect(&format, &tags.iter().map(String::as_str).collect::<Vec<_>>())
}

/// Dangling `<none>` entries have no tag to run.
fn parse_runtime_image_tags(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.contains("<none>"))
        .map(String::from)
        .collect()
}

/// `None` on a line-count mismatch, so a label never lands on the wrong tag. Why: #2923.
fn pair_runtime_image_labels(tags: &[String], inspect_stdout: &str) -> Option<Vec<LocalRuntimeTag>> {
    let lines: Vec<&str> = inspect_stdout.lines().collect();
    (lines.len() == tags.len()).then(|| {
        tags.iter()
            .zip(lines)
            .map(|(tag, line)| LocalRuntimeTag {
                tag: tag.clone(),
                label: darkmux_crew::runtime_image::parse_version_label(line),
            })
            .collect()
    })
}

fn check_runtime_image_freshness() -> Check {
    // Unit tests never reach the host's Docker. Why: #2923.
    if cfg!(test) {
        return not_applicable(RUNTIME_IMAGE_CHECK_NAME, "Docker is not probed from unit tests");
    }
    classify_runtime_image_freshness(probe_runtime_image(), env!("CARGO_PKG_VERSION"))
}

/// Only a mismatched `:latest` warns: an older darkmux beside this one would still run it. Why: #2923.
fn classify_runtime_image_freshness(probe: RuntimeImageProbe, installed: &str) -> Check {
    use darkmux_crew::runtime_image::{
        describe_non_match, image_verdict, pinned_runtime_image, rebuild_command, ImageVerdict,
        RUNTIME_IMAGE,
    };
    let tags = match probe {
        RuntimeImageProbe::NotApplicable(reason) => {
            return not_applicable(RUNTIME_IMAGE_CHECK_NAME, &reason);
        }
        RuntimeImageProbe::Tags(tags) => tags,
    };
    let pinned = pinned_runtime_image(installed);
    let unlabeled_others: Vec<&str> = tags
        .iter()
        .filter(|t| t.tag != RUNTIME_IMAGE && t.label.is_none())
        .map(|t| t.tag.as_str())
        .collect();
    let others_note = match unlabeled_others.len() {
        0 => String::new(),
        n => {
            let shown: Vec<&str> = unlabeled_others.iter().take(3).copied().collect();
            format!(
                " · {n} other local tag(s) carry no version label ({}{}); `--image` naming one \
                 is refused",
                shown.join(", "),
                if n > 3 { ", …" } else { "" }
            )
        }
    };
    let latest = tags.iter().find(|t| t.tag == RUNTIME_IMAGE);
    match latest.map(|t| image_verdict(RUNTIME_IMAGE, t.label.as_deref(), installed)) {
        None => Check {
            name: RUNTIME_IMAGE_CHECK_NAME.into(),
            status: Status::Pass,
            message: format!(
                "no local `{RUNTIME_IMAGE}`: dispatch uses the version-pinned `{pinned}`{others_note}"
            ),
            hint: None,
        },
        Some(ImageVerdict::Matches) => Check {
            name: RUNTIME_IMAGE_CHECK_NAME.into(),
            status: Status::Pass,
            message: format!("local `{RUNTIME_IMAGE}` matches this binary ({installed}){others_note}"),
            hint: None,
        },
        Some(verdict) => Check {
            name: RUNTIME_IMAGE_CHECK_NAME.into(),
            status: Status::Warn,
            message: format!(
                "local {}; this binary is {installed}: dispatch skips it and runs \
                 `{pinned}` (pulling it if absent); a darkmux older than this fix still runs it, \
                 and `--image {RUNTIME_IMAGE}` is refused{others_note}",
                describe_non_match(RUNTIME_IMAGE, &verdict)
            ),
            hint: Some(format!(
                "rebuild it from a darkmux {installed} source checkout: `{}`: or remove it \
                 (`docker rmi {RUNTIME_IMAGE}`) so nothing can pick it up",
                rebuild_command(RUNTIME_IMAGE, installed)
            )),
        },
    }
}

const RUNTIME_BINARY_CACHE_CHECK_NAME: &str = "runtime binary cache";

/// A stale cached runtime fails each `dispatch --image` with an unknown flag. Why: #2386.
fn check_runtime_binary_cache() -> Check {
    let dir = darkmux_types::config_access::runtime_cache_dir();
    classify_runtime_binary_cache(
        darkmux_crew::dispatch_internal::runtime_binary_file_exists_at(&dir),
        darkmux_crew::dispatch_internal::cached_runtime_binary_stamp_at(&dir),
        &darkmux_types::build_version(),
    )
}

/// A binary with no stamp predates stamping, which is not "nothing cached". Why: #2386.
fn classify_runtime_binary_cache(
    binary_exists: bool,
    stamp: Option<darkmux_crew::dispatch_internal::RuntimeBinaryStamp>,
    installed: &str,
) -> Check {
    match (binary_exists, stamp) {
        (false, _) => Check {
            name: RUNTIME_BINARY_CACHE_CHECK_NAME.into(),
            status: Status::Pass,
            message: "no cached runtime binary — the next `dispatch --image` extracts one".into(),
            hint: None,
        },
        (true, None) => Check {
            name: RUNTIME_BINARY_CACHE_CHECK_NAME.into(),
            status: Status::Pass,
            message: "a cached runtime binary predates version stamping — the next \
                      `dispatch --image` re-extracts it"
                .into(),
            hint: None,
        },
        (true, Some(s)) if s.version == installed => Check {
            name: RUNTIME_BINARY_CACHE_CHECK_NAME.into(),
            status: Status::Pass,
            message: match s.image_id {
                Some(id) => format!(
                    "cached runtime binary matches this binary ({installed}), extracted from \
                     image {id}"
                ),
                None => format!(
                    "cached runtime binary matches this binary ({installed}); source image id \
                     unknown (`docker image inspect` was unavailable at extraction)"
                ),
            },
            hint: None,
        },
        (true, Some(s)) => Check {
            name: RUNTIME_BINARY_CACHE_CHECK_NAME.into(),
            status: Status::Warn,
            message: format!(
                "cached runtime binary was extracted for darkmux {}, but this binary is \
                 {installed} — it is injected into every `dispatch --image <your image>`",
                s.version
            ),
            hint: Some(
                "the next such dispatch re-extracts it automatically — no manual `rm` needed"
                    .into(),
            ),
        },
    }
}

fn check_profile_registry() -> Check {
    match profiles::load_registry(None) {
        Ok(loaded) => {
            let n = loaded.registry.profiles.len();

            // Quarantined entries (#1282), then every error `ProfileRegistry::validate` finds (#2902).
            let mut findings: Vec<String> = loaded
                .registry
                .quarantined
                .iter()
                .map(|q| format!("quarantined {} \"{}\": {}", q.kind, q.name, q.error))
                .collect();
            findings.extend(loaded.registry.validate());

            if findings.is_empty() {
                Check {
                    name: "profile registry".into(),
                    status: Status::Pass,
                    message: format!("{} profile(s) at {}", n, loaded.path.display()),
                    hint: None,
                }
            } else {
                Check {
                    name: "profile registry".into(),
                    status: Status::Warn,
                    message: format!(
                        "{} profile(s) at {}; {}",
                        n,
                        loaded.path.display(),
                        findings.join("; ")
                    ),
                    hint: Some(
                        "fix the named entries in the registry file — healthy entries keep \
                         working; a quarantined or n_ctx-less local entry fails at use with \
                         the same error (#1282)"
                            .into(),
                    ),
                }
            }
        }
        Err(e) => profile_registry_load_failure(&e),
    }
}

/// Advises `darkmux init` only when there is no file to fix. Why: #3002.
fn profile_registry_load_failure(e: &anyhow::Error) -> Check {
    let present = profiles::registry_path(None).is_some_and(|p| p.exists());
    let hint = if present {
        format!(
            "fix what the message names; the `{USER_FILE_KEYS_CHECK_NAME}: profiles.json` row lists every \
             other shape in the file this release refuses"
        )
    } else {
        "run `darkmux init` to create one".to_string()
    };
    Check {
        name: "profile registry".into(),
        status: Status::Fail,
        message: format!("{e:#}"),
        hint: Some(hint),
    }
}

/// A round number, not tuned: live out-dirs stay quiet, thousands do not. Why: #2707.
const TEMP_RESIDUE_WARN_AT: usize = 100;

/// The temp root is not darkmux's to walk without bound; a cut-short scan says so. Why: #2707.
const TEMP_RESIDUE_SCAN_CAP: usize = 50_000;

#[derive(Debug, Default, PartialEq, Eq)]
struct TempResidue {
    total: usize,
    families: Vec<(String, usize)>,
    truncated: bool,
    /// Resume records and execution locks whose out-dir is gone. Why: #2972.
    orphaned_records: usize,
}

/// Drops numeric segments, so one call site's directories count as one family. Why: #2707.
fn temp_residue_family(name: &str) -> String {
    let kept: Vec<&str> = name
        .split('-')
        .filter(|seg| !seg.is_empty() && !seg.bytes().all(|b| b.is_ascii_digit()))
        .collect();
    if kept.is_empty() {
        name.to_string()
    } else {
        kept.join("-")
    }
}

/// Only `darkmux-*` and `dmx-*` directories: the rest of the temp root is not darkmux's. Why: #2707.
fn summarize_temp_residue(dir: &std::path::Path) -> TempResidue {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return TempResidue::default();
    };
    let mut counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    let mut total = 0usize;
    let mut orphaned_records = 0usize;
    let mut seen = 0usize;
    let mut truncated = false;
    for entry in entries.flatten() {
        seen += 1;
        if seen > TEMP_RESIDUE_SCAN_CAP {
            truncated = true;
            break;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with("darkmux-") && !name.starts_with("dmx-") {
            continue;
        }
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        if !is_dir {
            if darkmux_types::paths::is_orphaned_resume_origin(dir, name) {
                orphaned_records += 1;
            }
            continue;
        }
        total += 1;
        *counts.entry(temp_residue_family(name)).or_default() += 1;
    }
    let mut families: Vec<(String, usize)> = counts.into_iter().collect();
    families.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    TempResidue { total, families, truncated, orphaned_records }
}

/// Never removes: a dispatch's out-dir is kept on purpose. Never recurses: a live process's state is not
/// residue. Why: #2707, #2777.
fn check_temp_residue() -> Check {
    let tmp = std::env::temp_dir();
    let residue = summarize_temp_residue(&tmp);
    let name = "temp residue".to_string();

    let orphans = match residue.orphaned_records {
        0 => String::new(),
        n => format!(", {n} orphaned resume record(s)"),
    };
    if residue.total + residue.orphaned_records < TEMP_RESIDUE_WARN_AT {
        return Check {
            name,
            status: Status::Pass,
            message: format!("{} darkmux director(ies) under {}{orphans}", residue.total, tmp.display()),
            hint: None,
        };
    }

    let breakdown = residue
        .families
        .iter()
        .take(5)
        .map(|(family, n)| format!("{family} x{n}"))
        .collect::<Vec<_>>()
        .join(", ");
    let scope = if residue.truncated { "at least " } else { "" };

    Check {
        name,
        status: Status::Warn,
        message: format!(
            "{scope}{} darkmux director(ies) under {} ({breakdown}){orphans}",
            residue.total,
            tmp.display()
        ),
        hint: Some(format!(
            "each one is a directory darkmux created and left. `darkmux-out-*` and \
             `darkmux-dispatch-*` are a dispatch's out-dir and workspace: they hold that \
             run's prompt, trajectory and checkpoint, so they are kept deliberately and \
             removing one discards that run's record. The rest are test scratch, which a \
             test process now collects on its own (#2707); any still here predate that. \
             Each `darkmux-out-*` dir has siblings `<dir>.resume_origin.json` and \
             `<dir>.execution.lock`: delete them together, and delete any sibling whose dir \
             is already gone (an orphan). \
             Nothing here is removed for you: review {} and delete what you are done with.",
            tmp.display()
        )),
    }
}

fn parse_major_minor(v: &str) -> Option<(u32, u32)> {
    let mut parts = v.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    Some((major, minor))
}

enum SchemaDrift {
    /// Also for an unparseable version, which the validate pass reports.
    None,
    OlderMajor { doc_major: u32 },
    /// The number is stale; the document is fine.
    OlderMinor(String),
}

fn user_schema_drift(declared: Option<&str>) -> SchemaDrift {
    let Some((doc_major, doc_minor)) = declared.and_then(parse_major_minor) else {
        return SchemaDrift::None;
    };
    let (bin_major, bin_minor) = parse_major_minor(darkmux_crew::mission_config::MISSION_CONFIG_SCHEMA)
        .expect("MISSION_CONFIG_SCHEMA is a valid MAJOR.MINOR constant");
    if doc_major < bin_major {
        return SchemaDrift::OlderMajor { doc_major };
    }
    if doc_major != bin_major {
        return SchemaDrift::None;
    }
    // A newer minor is refused by the user-file gate, which owns that message. Why: #3035.
    if doc_minor < bin_minor {
        SchemaDrift::OlderMinor(format!(
            "declares schema {doc_major}.{doc_minor}, older than this binary's \
             {bin_major}.{bin_minor}: every field it names is one this build understands, so \
             the number alone is stale, not broken"
        ))
    } else {
        SchemaDrift::None
    }
}

fn schema_drift_notes(older_major: &[(String, u32)], minor_drift: &[(String, String)]) -> String {
    let mut notes = String::new();
    let bin_major = parse_major_minor(darkmux_crew::mission_config::MISSION_CONFIG_SCHEMA)
        .expect("MISSION_CONFIG_SCHEMA is a valid MAJOR.MINOR constant")
        .0;
    for (file, doc_major) in older_major {
        notes.push_str(&format!(
            "; {file}: schema major ({doc_major}) is older than this darkmux's ({bin_major}); \
             check it for keys this release refuses (a `panel` block) or step config it now \
             validates"
        ));
    }
    if !minor_drift.is_empty() {
        notes.push_str(&format!(
            "; {} declare a same-major schema_version OLDER than this binary's, naming only \
             fields this build understands (informational: the number is stale, and this \
             check has not inspected the documents' contents beyond validation): {}",
            minor_drift.len(),
            minor_drift
                .iter()
                .map(|(id, note)| format!("\"{id}\": {note}"))
                .collect::<Vec<_>>()
                .join(" | ")
        ));
    }
    notes
}

/// A built-in has no file to name.
fn naming_user_file(message: String, loaded: &darkmux_crew::mission_config::LoadedMissionConfig) -> String {
    match loaded.source {
        darkmux_crew::mission_config::MissionConfigSource::User => {
            format!("{message} (file: {})", loaded.manifest_path.display())
        }
        _ => message,
    }
}

/// The caller supplies `catalog`: some kinds live in the root crate, which this one cannot depend on.
/// A kind it does not know stays informational. Why: #2312.
pub fn check_mission_config_registry(catalog: &darkmux_crew::mission_config::KindCatalog) -> Check {
    use darkmux_crew::mission_config::{self, FindingSeverity};

    let ids = mission_config::list_ids();
    if ids.is_empty() {
        return Check {
            name: "mission config registry".into(),
            status: Status::Pass,
            message: "no mission configs registered".into(),
            hint: None,
        };
    }


    let mut summary_lines: Vec<String> = Vec::new();
    let mut blocking: Vec<(String, String)> = Vec::new();
    let mut kind_warning_ids: Vec<String> = Vec::new();
    let mut minor_drift: Vec<(String, String)> = Vec::new();
    let mut older_major: Vec<(String, u32)> = Vec::new();

    for id in &ids {
        match mission_config::load(id) {
            Ok(loaded) => {
                let findings = loaded.config.validate_with(catalog);
                let errors: Vec<_> =
                    findings.iter().filter(|f| f.severity == FindingSeverity::Error).collect();
                // The user-file gate refuses these and reports them once. Why: #3035.
                let is_newer = loaded.config.schema_version.as_deref().is_some_and(|v| {
                    darkmux_types::data_version::is_newer(
                        &serde_json::Value::String(v.to_string()),
                        mission_config::MISSION_CONFIG_SCHEMA,
                    )
                });
                let version_drift: Vec<_> = findings
                    .iter()
                    .filter(|f| !is_newer && f.severity == FindingSeverity::Warning && f.path == "schema_version")
                    .collect();
                let kind_warnings: Vec<_> = findings
                    .iter()
                    .filter(|f| f.severity == FindingSeverity::Warning && f.path.ends_with(".kind"))
                    .collect();

                let version = loaded.config.schema_version.as_deref().unwrap_or("(unset)");
                summary_lines.push(format!("{id} ({}, schema {version})", loaded.source.label()));

                if !errors.is_empty() {
                    let joined = errors.iter().map(|f| f.to_string()).collect::<Vec<_>>().join("; ");
                    blocking.push((id.clone(), naming_user_file(joined, &loaded)));
                }
                if !version_drift.is_empty() {
                    let joined =
                        version_drift.iter().map(|f| f.to_string()).collect::<Vec<_>>().join("; ");
                    blocking.push((id.clone(), joined));
                }
                // An older minor still loads, so it is informational, never an issue. Why: #2428.
                if loaded.source == mission_config::MissionConfigSource::User {
                    match user_schema_drift(loaded.config.schema_version.as_deref()) {
                        SchemaDrift::None => {}
                        SchemaDrift::OlderMajor { doc_major } => {
                            let file = loaded
                                .manifest_path
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_else(|| id.clone());
                            older_major.push((file, doc_major));
                        }
                        SchemaDrift::OlderMinor(note) => minor_drift.push((id.clone(), note)),
                    }
                }
                if !kind_warnings.is_empty() {
                    kind_warning_ids.push(id.clone());
                }
            }
            Err(e) => blocking.push((id.clone(), format!("failed to parse — {e}"))),
        }
    }

    // Notes show whether or not another config has a blocking finding. Why: #2502.
    let mut notes = String::new();
    if !kind_warning_ids.is_empty() {
        notes.push_str(&format!(
            "; {} reference step kinds outside this process's Tier 1 registry (expected — \
             Tier 3 kinds register at composition time, so this check can't see them): {}",
            kind_warning_ids.len(),
            kind_warning_ids.join(", ")
        ));
    }
    notes.push_str(&schema_drift_notes(&older_major, &minor_drift));

    if blocking.is_empty() {
        let mut message =
            format!("{} mission config(s) registered: {}", ids.len(), summary_lines.join(", "));
        message.push_str(&notes);
        Check {
            name: "mission config registry".into(),
            status: Status::Pass,
            message,
            hint: None,
        }
    } else {
        let mut message = summarize_findings(ids.len(), &blocking);
        message.push_str(&notes);
        Check {
            name: "mission config registry".into(),
            status: Status::Warn,
            // One entry per finding group, so the count says issues, not configs. Why: #1284.
            message,
            hint: Some(
                "fix the named document(s) under `~/.darkmux/mission-configs/<id>.json` (or, for \
                 an operator-pointed `DARKMUX_TEMPLATES_DIR`/`config.dirs.templates` override, its \
                 `templates/builtin/mission-configs/<id>.json`): a \
                 dangling depends_on, an empty id, or a schema_version your darkmux build \
                 doesn't recognize. (A document declaring a schema_version NEWER than this \
                 binary's is refused at preflight and reported by the user-file check, not \
                 here.) These documents DO execute: `darkmux mission launch <id>` runs any config whose \
                 graph names step kinds this build can construct, so a finding here is a config \
                 that MAY fail at launch, not a dormant one: an Error-tier finding bails the \
                 launch, a Warning-tier one (a schema_version drift, say) only prints."
                    .into(),
            ),
        }
    }
}

fn lmstudio_unneeded_check(name: &str) -> Check {
    Check {
        name: name.into(),
        status: Status::Pass,
        message: "not checked: nothing in the profile registry needs LM Studio (every model and the utility \
                  binding are on endpoints darkmux does not manage)"
            .into(),
        hint: None,
    }
}

/// `false` when the registry does not load. Why: #3207.
fn lmstudio_unneeded() -> bool {
    // Quiet, since the `profile registry` row already announces a quarantine. Why: #316.
    darkmux_profiles::profiles::load_registry_quiet(None).is_ok_and(|l| !l.registry.needs_lmstudio())
}

fn check_lms_binary() -> Check {
    lms_binary_status(lmstudio_unneeded())
}

fn lms_binary_status(lmstudio_unneeded: bool) -> Check {
    // Through the engine facade, so `config.lms_bin` counts as well as the env var. Why: #2149.
    let (bin, source) = darkmux_profiles::engine::lmstudio()
        .binary()
        .expect("the local engine is reached through a binary until stage 4 of #316");
    let via = match source {
        darkmux_types::config_access::Source::Env => " (via DARKMUX_LMS_BIN)",
        darkmux_types::config_access::Source::Config => " (via config.lms_bin)",
        darkmux_types::config_access::Source::BuiltIn => "",
    };
    // A value with a slash is a path, not a name to search PATH for. Why: #2149.
    let (found, how) = if bin.contains('/') {
        let p = std::path::Path::new(&bin);
        (p.is_file() && is_executable(p), "at that path")
    } else {
        (which(&bin).is_some(), "on PATH")
    };
    if found {
        Check {
            name: "lms binary".into(),
            status: Status::Pass,
            message: format!("found `{bin}` {how}{via}"),
            hint: None,
        }
    } else if lmstudio_unneeded {
        Check {
            name: "lms binary".into(),
            status: Status::Pass,
            message: format!(
                "`{bin}`{via} not found {how}, and nothing in the profile registry needs LM Studio (every model \
                 and the utility binding are on endpoints darkmux does not manage)"
            ),
            hint: None,
        }
    } else {
        Check {
            name: "lms binary".into(),
            status: Status::Fail,
            message: format!("`{bin}`{via} not found {how}"),
            hint: Some(
                "install LMStudio (https://lmstudio.ai/), then run `darkmux config set \
                 lms_bin <path>` — the durable mechanism, visible in `~/.darkmux/config.json`; \
                 DARKMUX_LMS_BIN overrides it for one shell"
                    .into(),
            ),
        }
    }
}

fn check_models_loaded() -> Check {
    let registry = darkmux_profiles::profiles::load_registry_quiet(None).ok().map(|l| l.registry);
    models_loaded_status(engine::local().loaded(), registry.as_ref())
}

/// Contract 4: copies the operator loaded are never dispatched to, so on their own they warn.
fn models_loaded_status(
    loaded: anyhow::Result<Vec<darkmux_types::LoadedModel>>,
    registry: Option<&darkmux_types::ProfileRegistry>,
) -> Check {
    match loaded {
        Ok(models) if !models.is_empty() && !models.iter().any(|m| darkmux_loaded(m, registry)) => Check {
            name: "models loaded".into(),
            status: Status::Warn,
            message: format!(
                "{} model(s) loaded, none of them by darkmux, which never dispatches to a copy it did not load: {}",
                models.len(),
                models.iter().map(|m| m.identifier.as_str()).collect::<Vec<_>>().join(", ")
            ),
            hint: Some(models_load_hint(registry)),
        },
        Ok(models) if !models.is_empty() => Check {
            name: "models loaded".into(),
            status: Status::Pass,
            message: format!(
                "{} model(s) loaded: {}",
                models.len(),
                models
                    .iter()
                    .map(|m| m.identifier.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            hint: None,
        },
        Ok(_) => Check {
            name: "models loaded".into(),
            status: Status::Warn,
            message: "no models loaded in LMStudio".into(),
            hint: Some(models_load_hint(registry)),
        },
        // An engine with no residency report is not a failure, and never "nothing loaded". Why: #316.
        Err(e) if engine::is_not_reported(&e) => not_applicable("models loaded", &e.to_string()),
        Err(e) => Check {
            name: "models loaded".into(),
            status: Status::Warn,
            message: format!("could not query the engine: {}", first_line(&e.to_string())),
            hint: Some("ensure LMStudio is running and reachable".into()),
        },
    }
}

/// An explicit `identifier` in a profile is the namespace opt-out, and still darkmux's load. Why: #3648.
fn darkmux_loaded(m: &darkmux_types::LoadedModel, registry: Option<&darkmux_types::ProfileRegistry>) -> bool {
    darkmux_profiles::ownership::is_darkmux_owned(&m.identifier)
        || registry.is_some_and(|r| {
            r.profiles.values().flat_map(|p| &p.models).any(|pm| pm.identifier.as_deref() == Some(m.identifier.as_str()))
        })
}

fn models_load_hint(registry: Option<&darkmux_types::ProfileRegistry>) -> String {
    let by_hand = default_lmstudio_model(registry).map_or_else(
        || "`lms load <model-key> --context-length <its n_ctx> --identifier darkmux:<model-key>`".to_string(),
        |(name, pm)| format!("`{}` (profile `{name}`'s default model)", profile_model_load_command(pm)),
    );
    format!(
        "just dispatch: a `darkmux dispatch` / `mission launch` loads what its staffing needs under the `darkmux:` \
         namespace, within the resident budget. To load one by hand, keep the namespace and the window: {by_hand}; a \
         bare `lms load` makes a copy darkmux never uses. (contract 4)"
    )
}

/// Only LM Studio runs `lms load`. Why: #3648.
fn default_lmstudio_model(
    registry: Option<&darkmux_types::ProfileRegistry>,
) -> Option<(&str, &darkmux_types::ProfileModel)> {
    let (name, profile) = registry?.resolve_active(None)?;
    let pm = profile_default_model(profile)?;
    let lmstudio = darkmux_types::EndpointKind::Managed(darkmux_types::ManagedBackend::Lmstudio);
    (pm.endpoint_kind().ok() == Some(lmstudio)).then_some((name, pm))
}

/// Not a dispatch's model choice, which is `target::resolve_in`. Why: #590.
fn profile_default_model(profile: &darkmux_types::Profile) -> Option<&darkmux_types::ProfileModel> {
    let id = profile.default_model_id()?;
    profile.models.iter().find(|m| m.id == id)
}

fn check_profile_loaded_match() -> Check {
    if lmstudio_unneeded() {
        return lmstudio_unneeded_check("profile match");
    }
    let registry = match profiles::load_registry(None) {
        Ok(r) => r,
        Err(_) => {
            return Check {
                name: "profile match".into(),
                status: Status::Warn,
                message: "the profile registry did not load (see the `profile registry` row): can't check match".into(),
                hint: None,
            };
        }
    };
    let loaded = match engine::lmstudio().loaded() {
        Ok(l) => l,
        Err(_) => {
            return Check {
                name: "profile match".into(),
                status: Status::Warn,
                message: "could not enumerate loaded models".into(),
                hint: None,
            };
        }
    };

    if loaded.is_empty() {
        return Check {
            name: "profile match".into(),
            status: Status::Warn,
            message: "no models loaded — nothing to match against".into(),
            hint: None,
        };
    }

    profile_match_status(&registry.registry, &loaded)
}

/// Contract 4: a profile matches only when a dispatch would use its resident default model as it is.
fn profile_match_status(registry: &darkmux_types::ProfileRegistry, loaded: &[darkmux_types::LoadedModel]) -> Check {
    let mut matching: Vec<&str> = Vec::new();
    let mut near: Vec<(String, String)> = Vec::new();
    for (name, profile) in &registry.profiles {
        let Some(pm) = profile_default_model(profile) else { continue };
        match standing(name, pm, loaded) {
            Standing::Usable => matching.push(name),
            Standing::Unusable { why, fix } => near.push((why, fix)),
            Standing::Absent => {}
        }
    }
    if !matching.is_empty() {
        return Check {
            name: "profile match".into(),
            status: Status::Pass,
            message: format!("loaded state matches profile(s): {}", matching.join(", ")),
            hint: None,
        };
    }
    no_profile_match(&near)
}

enum Standing {
    /// A dispatch would use a resident instance as it is.
    Usable,
    Absent,
    Unusable { why: String, fix: String },
}

fn standing(name: &str, pm: &darkmux_types::ProfileModel, loaded: &[darkmux_types::LoadedModel]) -> Standing {
    use darkmux_crew::dispatch_internal::PreflightDecision;
    let load = profile_model_load_command(pm);
    match preflight_for(pm, loaded) {
        PreflightDecision::Reuse { .. } => Standing::Usable,
        PreflightDecision::Reload { stale_identifier, stale_ctx } => Standing::Unusable {
            why: format!(
                "profile `{name}`'s default model `{}` is loaded as `{stale_identifier}` at {}, below its n_ctx {}: a \
                 dispatch unloads it and loads it again",
                pm.id,
                reported_ctx(stale_ctx),
                pm.n_ctx.unwrap_or(0)
            ),
            fix: format!("`lms unload {stale_identifier}`, then `{load}`"),
        },
        PreflightDecision::LoadFresh { foreign_identifier: Some(foreign) } => Standing::Unusable {
            why: format!(
                "profile `{name}`'s default model `{}` is loaded only as `{foreign}`, a copy darkmux did not load and \
                 never uses: a dispatch loads `{}` beside it",
                pm.id,
                darkmux_profiles::ownership::namespaced_identifier(pm)
            ),
            fix: format!("`{load}`"),
        },
        PreflightDecision::LoadFresh { foreign_identifier: None } => Standing::Absent,
    }
}

fn no_profile_match(near: &[(String, String)]) -> Check {
    if near.is_empty() {
        return Check {
            name: "profile match".into(),
            status: Status::Warn,
            message: "loaded models don't match any profile".into(),
            hint: Some(
                "edit ~/.darkmux/profiles.json so a profile's primary model id matches what \
                 LMStudio is serving (compare `darkmux machine status` and `darkmux profile list`)"
                    .into(),
            ),
        };
    }
    let whys: Vec<&str> = near.iter().map(|(why, _)| why.as_str()).collect();
    let fixes: Vec<&str> = near.iter().map(|(_, fix)| fix.as_str()).collect();
    Check {
        name: "profile match".into(),
        status: Status::Warn,
        message: format!("loaded models don't match any profile: {}", whys.join("; ")),
        hint: Some(format!(
            "No action needed: a dispatch loads darkmux's own instance at the profile's n_ctx itself. To load it now: \
             {}. (contract 4)",
            fixes.join("; ")
        )),
    }
}

/// A Warn, not a Fail: an operator who has not dispatched yet may not need Docker. Why: #680.
fn check_docker_runtime() -> Check {
    // Unit tests never reach the host's Docker. Why: #2923.
    if cfg!(test) {
        return not_applicable("docker runtime", "Docker is not probed from unit tests");
    }
    docker_status_to_check(darkmux_crew::dispatch_internal::docker_runtime_status())
}

fn docker_status_to_check(status: darkmux_crew::dispatch_internal::DockerRuntimeStatus) -> Check {
    use darkmux_crew::dispatch_internal::{
        ghcr_runtime_image, DockerRuntimeStatus as S, RUNTIME_IMAGE,
    };
    let name = "docker runtime".to_string();
    match status {
        S::Ready => Check {
            name,
            status: Status::Pass,
            message: "Docker daemon up · darkmux runtime image present — internal runtime ready"
                .to_string(),
            hint: None,
        },
        S::BinaryMissing => Check {
            name,
            status: Status::Warn,
            message: "`docker` not on PATH: `runtime.sandbox` is `docker`, so no dispatch can run"
                .into(),
            hint: Some(
                "Install Docker Desktop (https://www.docker.com/products/docker-desktop) to run \
                 isolated work in Docker containers."
                    .into(),
            ),
        },
        S::DaemonUnreachable(_) => Check {
            name,
            status: Status::Warn,
            message:
                "Docker is installed but the daemon isn't reachable: `runtime.sandbox` is `docker`, \
                 so no dispatch can run"
                    .into(),
            hint: Some("Start Docker Desktop, then re-run `darkmux doctor`.".into()),
        },
        S::ImageMissing => Check {
            name,
            status: Status::Warn,
            message: format!(
                "Docker is up; no local runtime image built for this darkmux ({}): darkmux \
                 will pull it on the first dispatch",
                env!("CARGO_PKG_VERSION")
            ),
            hint: Some(format!(
                "darkmux pulls `{}` from GHCR on demand (#759). Pre-pull now with \
                 `docker pull {}`, or build locally from the root of a darkmux {version} \
                 source checkout: `{}`.",
                ghcr_runtime_image(),
                ghcr_runtime_image(),
                darkmux_crew::runtime_image::rebuild_command(RUNTIME_IMAGE, env!("CARGO_PKG_VERSION")),
                version = env!("CARGO_PKG_VERSION"),
            )),
        },
        S::ProbeError(e) => Check {
            name,
            status: Status::Warn,
            message: format!("couldn't probe the Docker runtime image: {e}"),
            hint: None,
        },
        // Dispatch refuses this image rather than pull it, so doctor says the same. Why: #2923.
        S::ImageRefused(refusal) => Check {
            name,
            status: Status::Warn,
            message: "Docker is up, but the runtime image dispatch would use does not match this \
                      darkmux: dispatches will be refused"
                .to_string(),
            hint: Some(refusal),
        },
    }
}


const DARKMUX_RELEASES_URL: &str =
    "https://api.github.com/repos/kstrat2001/darkmux/releases/latest";
/// Short, so a flaky network does not stall doctor.
const DARKMUX_RELEASE_FETCH_TIMEOUT_SECS: &str = "5";

/// A major version behind fails, since a schema may have changed; offline or unreadable passes. Why: #13.
fn check_darkmux_version_vs_latest_release() -> Check {
    const NAME: &str = "darkmux version vs latest release";
    let skip = |reason: &str| Check {
        name: NAME.into(),
        status: Status::Pass,
        message: format!("(skipped: {reason})"),
        hint: None,
    };
    let installed = env!("CARGO_PKG_VERSION");

    if !darkmux_types::config_access::check_updates() {
        return skip("update check disabled (DARKMUX_CHECK_UPDATES / config)");
    }

    match latest_release_tag_cached(&release_check_cache_path(), unix_now_ms(), installed, fetch_latest_release_tag) {
        Ok(latest) => classify_version_vs_latest(installed, &latest, NAME),
        Err(reason) => skip(&reason),
    }
}

/// Unauthenticated, GitHub allows 60 requests an hour per IP. Why: #1603.
const RELEASE_CHECK_CACHE_MS: u64 = 60 * 60 * 1000;

fn release_check_cache_path() -> PathBuf {
    darkmux_types::paths::user_root_guarded().join("run").join("release-check.json")
}

fn unix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// An upgrade asks again, and a failed fetch is never cached. Why: #1603.
fn latest_release_tag_cached(
    cache: &std::path::Path,
    now_ms: u64,
    installed: &str,
    fetch: impl FnOnce() -> Result<String, String>,
) -> Result<String, String> {
    if let Some(tag) = std::fs::read_to_string(cache).ok().and_then(|t| fresh_cached_tag(&t, now_ms, installed)) {
        return Ok(tag);
    }
    let tag = fetch()?;
    let _ = write_release_check_cache(cache, &tag, now_ms, installed);
    Ok(tag)
}

/// A stamp after `now_ms` (the clock went back) is not fresh.
fn fresh_cached_tag(text: &str, now_ms: u64, installed: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    if v.get("installed")?.as_str()? != installed {
        return None;
    }
    let at = v.get("fetched_at_ms")?.as_u64()?;
    let tag = v.get("tag")?.as_str()?;
    let age = now_ms.checked_sub(at)?;
    (age < RELEASE_CHECK_CACHE_MS).then(|| tag.to_string())
}

fn write_release_check_cache(cache: &std::path::Path, tag: &str, now_ms: u64, installed: &str) -> std::io::Result<()> {
    if let Some(dir) = cache.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(cache, serde_json::json!({"tag": tag, "fetched_at_ms": now_ms, "installed": installed}).to_string())
}

/// `curl` rather than an HTTP dependency for one GET.
fn fetch_latest_release_tag() -> Result<String, String> {
    let output = Command::new("curl")
        .args([
            "-q",
            "-sL",
            "--max-time",
            DARKMUX_RELEASE_FETCH_TIMEOUT_SECS,
            "-H",
            "User-Agent: darkmux-doctor",
            "-H",
            "Accept: application/vnd.github+json",
            DARKMUX_RELEASES_URL,
        ])
        .output()
        .map_err(|e| format!("couldn't invoke `curl`: {e}"))?;
    if !output.status.success() {
        return Err(format!("curl exit {}", output.status.code().unwrap_or(-1)));
    }
    let body = String::from_utf8_lossy(&output.stdout);
    if body.trim().is_empty() {
        return Err("offline / empty response".into());
    }
    let json: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("response parse: {e}"))?;
    // GitHub's reply for a repository with no releases.
    if let Some(msg) = json.get("message").and_then(|v| v.as_str()) {
        if msg.eq_ignore_ascii_case("not found") {
            return Err("no releases tagged yet".into());
        }
        return Err(format!("github api: {msg}"));
    }
    let tag = json
        .get("tag_name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "missing `tag_name` in response".to_string())?;
    Ok(tag.trim_start_matches('v').to_string())
}

/// `installed` and `latest` carry no `v` prefix.
fn classify_version_vs_latest(installed: &str, latest: &str, name: &str) -> Check {
    let (Some(inst), Some(lat)) = (parse_semver(installed), parse_semver(latest)) else {
        return Check {
            name: name.into(),
            status: Status::Pass,
            message: format!(
                "(skipped: couldn't parse semver — installed={installed}, latest={latest})"
            ),
            hint: None,
        };
    };
    match inst.cmp(&lat) {
        std::cmp::Ordering::Equal | std::cmp::Ordering::Greater => Check {
            name: name.into(),
            status: Status::Pass,
            message: format!("v{installed} (latest released: v{latest})"),
            hint: None,
        },
        std::cmp::Ordering::Less => {
            let major_behind = inst.0 < lat.0;
            let (status, label) = if major_behind {
                (Status::Fail, "major version behind — schema break possible")
            } else {
                (Status::Warn, "minor/patch behind")
            };
            Check {
                name: name.into(),
                status,
                message: format!("v{installed} → v{latest} ({label})"),
                hint: Some(
                    "Installed with Homebrew: `brew upgrade darkmux`. Built from a checkout: `git pull && cargo \
                     install --path . --force` in it. Otherwise: \
                     https://github.com/kstrat2001/darkmux/releases/latest. \
                     (Set DARKMUX_CHECK_UPDATES=0 to silence this check.)"
                        .to_string(),
                ),
            }
        }
    }
}

/// Drops a `v` prefix and any suffix: `0.4.0-beta.1` reads as `(0, 4, 0)`.
fn parse_semver(s: &str) -> Option<(u32, u32, u32)> {
    let s = s.trim().trim_start_matches('v');
    let mut parts = s.splitn(3, '.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch_seg = parts.next()?;
    let patch_digits: String = patch_seg
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    let patch = patch_digits.parse().ok()?;
    Some((major, minor, patch))
}

/// For macOS and light background processes, which take 1 to 2 GB on an idle Apple Silicon Mac.
const RAM_SAFETY_MARGIN_GB: u64 = 2;
const RAM_PASS_THRESHOLD_GB: u64 = 25;
const RAM_WARN_THRESHOLD_GB: u64 = 10;

fn check_ram_headroom() -> Check {
    let reclaimable_gb = match read_reclaimable_gb() {
        Some(g) => g,
        None => {
            return Check {
                name: "RAM headroom".into(),
                status: Status::Warn,
                message: "could not read reclaimable memory on this machine".into(),
                hint: None,
            };
        }
    };

    // Memory a loaded model holds is already spent on AI, so it counts toward the budget. Why: #67.
    let loaded_models_size_gb = engine::local().loaded()
        .map(|models| {
            models
                .iter()
                .filter_map(|m| darkmux_types::size::parse_size_gb(&m.size))
                .sum::<f64>()
        })
        .unwrap_or(0.0);

    classify_ram_headroom(reclaimable_gb, loaded_models_size_gb, RAM_SAFETY_MARGIN_GB)
}

fn classify_ram_headroom(
    reclaimable_gb: u64,
    loaded_models_size_gb: f64,
    safety_margin_gb: u64,
) -> Check {
    let real_headroom_f =
        (reclaimable_gb as f64) + loaded_models_size_gb - (safety_margin_gb as f64);
    let real_headroom_gb = real_headroom_f.max(0.0).round() as u64;
    let resident_round = loaded_models_size_gb.round() as u64;

    let breakdown = if loaded_models_size_gb >= 0.5 {
        format!(
            "{real_headroom_gb} GB available for AI ({reclaimable_gb} GB reclaimable + ~{resident_round} GB resident − {safety_margin_gb} GB safety)"
        )
    } else {
        format!(
            "{real_headroom_gb} GB available for AI ({reclaimable_gb} GB reclaimable − {safety_margin_gb} GB safety, no model resident)"
        )
    };

    if real_headroom_gb >= RAM_PASS_THRESHOLD_GB {
        Check {
            name: "RAM headroom".into(),
            status: Status::Pass,
            message: breakdown,
            hint: None,
        }
    } else if real_headroom_gb >= RAM_WARN_THRESHOLD_GB {
        Check {
            name: "RAM headroom".into(),
            status: Status::Warn,
            message: breakdown,
            hint: Some("close apps or shrink ctx before measurement-grade lab runs".into()),
        }
    } else {
        Check {
            name: "RAM headroom".into(),
            status: Status::Fail,
            message: format!("{breakdown} — model may swap"),
            hint: Some(
                "free memory or unload models before running darkmux lab; \
                 swap pollutes wall-clock"
                    .into(),
            ),
        }
    }
}

/// Says before a load whether the rest of the active profile fits. Why: #70.
fn check_load_projection() -> Check {
    if lmstudio_unneeded() {
        return lmstudio_unneeded_check("RAM headroom (load projection)");
    }
    check_ram_headroom_load_projection(darkmux_platform::current())
}

fn check_ram_headroom_load_projection(platform: &dyn darkmux_platform::Platform) -> Check {
    const NAME: &str = "RAM headroom (load projection)";
    let skip = |reason: &str| Check {
        name: NAME.into(),
        status: Status::Pass,
        message: format!("(skipped: {reason})"),
        hint: None,
    };

    let registry = match profiles::load_registry(None) {
        Ok(r) => r,
        Err(_) => return skip("the profile registry did not load (see the `profile registry` row)"),
    };
    let loaded = match engine::lmstudio().loaded() {
        Ok(l) => l,
        Err(_) => return skip("could not query lms"),
    };
    if loaded.is_empty() {
        return skip("no models loaded — nothing to project against");
    }

    let Some((profile_name, profile)) = pick_active_profile(&registry, &loaded) else {
        return skip("no profile matches loaded state");
    };

    let unloaded: Vec<&darkmux_types::ProfileModel> = profile
        .models
        .iter()
        // Contract 4: a dispatch loads its own instance, so any other copy is still to load.
        .filter(|pm| !darkmux_reuses(pm, &loaded))
        .collect();
    if unloaded.is_empty() {
        return Check {
            name: NAME.into(),
            status: Status::Pass,
            message: format!("active profile `{profile_name}` fully resident"),
            hint: None,
        };
    }

    // Best effort: a model with no catalog size is reported as unknown.
    let catalog = engine::lmstudio().catalog().unwrap_or_default();
    let mut total_unloaded_gb = 0.0_f64;
    let mut freed_gb = 0.0_f64;
    let mut pending: Vec<String> = Vec::new();
    let mut unsized_count = 0;
    for pm in &unloaded {
        let (size_gb, freed, entry) = pending_load(pm, &catalog, &loaded);
        total_unloaded_gb += size_gb;
        freed_gb += freed;
        unsized_count += usize::from(size_gb <= 0.0);
        pending.push(entry);
    }

    let reclaimable_gb = match reclaimable_gb_from(platform) {
        Some(g) => g as f64,
        None => return skip("could not read reclaimable memory on this machine"),
    };

    // A reload unloads the undersized instance first, so its memory counts as free. Why: #3648.
    load_projection_verdict(reclaimable_gb + freed_gb, total_unloaded_gb, &pending, profile_name, unsized_count)
}

/// A model with no known size counts as 0 GB, so a Pass on that total becomes a Warn. Why: #3780.
fn load_projection_verdict(
    reclaimable_gb: f64,
    total_unloaded_gb: f64,
    pending: &[String],
    profile_name: &str,
    unsized_count: usize,
) -> Check {
    let check = classify_load_projection(reclaimable_gb, total_unloaded_gb, pending, profile_name);
    if unsized_count == 0 || check.status != Status::Pass {
        return check;
    }
    let models = if unsized_count == 1 { "model" } else { "models" };
    Check {
        status: Status::Warn,
        message: format!(
            "{} — could not size {unsized_count} {models}, so the projection is a lower bound",
            check.message
        ),
        hint: Some(
            "LM Studio's model list did not give a size for every model this profile \
             loads (it could not be read, or a profile id is not its model key); \
             the load may need more memory than shown"
                .into(),
        ),
        ..check
    }
}

/// Its size in GB (0 when unknown), the GB its load frees first, and its name in the summary.
fn pending_load(
    pm: &darkmux_types::ProfileModel,
    catalog: &[darkmux_profiles::engine::ModelMeta],
    loaded: &[darkmux_types::LoadedModel],
) -> (f64, f64, String) {
    let size_gb = catalog
        .iter()
        .find(|m| m.model_key == pm.id)
        .map_or(0.0, |m| m.size_bytes as f64 / 1_000_000_000.0);
    let named = if size_gb > 0.0 { format!("{} ~{size_gb:.1} GB", pm.id) } else { format!("{} (size unknown)", pm.id) };
    let darkmux_crew::dispatch_internal::PreflightDecision::Reload { stale_identifier, .. } = preflight_for(pm, loaded)
    else {
        return (size_gb, 0.0, named);
    };
    let held = loaded
        .iter()
        .find(|m| m.identifier == stale_identifier)
        .and_then(|m| darkmux_types::size::parse_size_gb(&m.size))
        .unwrap_or(0.0);
    (size_gb, held, format!("{named}, reloads `{stale_identifier}`, freeing ~{held:.1} GB"))
}

/// Inside the margin the load fits but leaves no room for the KV cache to grow, so it warns. Why: #70.
fn classify_load_projection(
    reclaimable_gb: f64,
    total_unloaded_gb: f64,
    pending: &[String],
    profile_name: &str,
) -> Check {
    const NAME: &str = "RAM headroom (load projection)";
    let safety = RAM_SAFETY_MARGIN_GB as f64;
    let post_load_reclaimable = reclaimable_gb - total_unloaded_gb;
    let summary = format!(
        "loading rest of profile `{profile_name}` would consume ~{:.1} GB \
         ({}); leaves ~{:.1} GB reclaimable",
        total_unloaded_gb,
        pending.join(", "),
        post_load_reclaimable.max(0.0)
    );

    if post_load_reclaimable < 0.0 {
        Check {
            name: NAME.into(),
            status: Status::Fail,
            message: format!("{summary} — load would swap or OOM"),
            hint: Some(
                "active profile demands more memory than is currently free; \
                 close apps, unload other models, or pick a profile with \
                 a smaller compactor / lower n_ctx"
                    .into(),
            ),
        }
    } else if post_load_reclaimable < safety {
        Check {
            name: NAME.into(),
            status: Status::Warn,
            message: format!("{summary} — within {RAM_SAFETY_MARGIN_GB} GB safety margin"),
            hint: Some(
                "load will likely succeed but leaves little headroom for KV \
                 cache growth; watch for swap during long-context dispatches"
                    .into(),
            ),
        }
    } else {
        Check {
            name: NAME.into(),
            status: Status::Pass,
            message: summary,
            hint: None,
        }
    }
}

/// [`profile_match_status`] matches by the same rule, so both agree on which profile is active. Why: #3648.
fn pick_active_profile<'a>(
    registry: &'a darkmux_profiles::profiles::LoadedRegistry,
    loaded: &[darkmux_types::LoadedModel],
) -> Option<(&'a str, &'a darkmux_types::Profile)> {
    let matches: Vec<(&str, &darkmux_types::Profile)> = registry
        .registry
        .profiles
        .iter()
        .filter(|(_, p)| profile_default_model(p).is_some_and(|pm| darkmux_reuses(pm, loaded)))
        .map(|(name, p)| (name.as_str(), p))
        .collect();
    if matches.is_empty() {
        return None;
    }
    if let Some(default) = registry.registry.default_profile.as_deref() {
        if let Some(m) = matches.iter().find(|(n, _)| *n == default) {
            return Some(*m);
        }
    }
    Some(matches[0])
}

fn platform_and_provider_status(hw: &hardware::HardwareSpec) -> Check {
    let provider = heuristics::active_provider(hw);
    let summary = hw.one_line_summary();
    // Only the generic provider matched: its suggestions are unvalidated on this hardware.
    if provider.is_generic() {
        Check {
            name: "platform / heuristics".into(),
            status: Status::Warn,
            message: format!("{summary} → provider=`generic` (unvalidated)"),
            hint: Some(
                "darkmux ships rules for Apple Silicon at 32GB, 64GB and 128GB+ (the \
                 128GB tier is measured; 32GB and 64GB are extrapolated from it). Your \
                 hardware doesn't match any of them; profile draft suggestions will use \
                 conservative defaults. Consider opening a PR with measured rules for \
                 your platform: see crates/darkmux-heuristics/ for the trait + existing \
                 examples."
                    .into(),
            ),
        }
    } else {
        Check {
            name: "platform / heuristics".into(),
            status: Status::Pass,
            message: format!("{summary} → provider=`{}`", provider.id()),
            hint: None,
        }
    }
}

fn check_platform_and_provider() -> Check {
    platform_and_provider_status(&hardware::detect())
}

fn power_state_status(source: Option<PowerSource>, is_macos: bool) -> Check {
    match source {
        Some(PowerSource::Ac) => Check {
            name: "power state".into(),
            status: Status::Pass,
            message: "AC power".into(),
            hint: None,
        },
        Some(PowerSource::Battery) => Check {
            name: "power state".into(),
            status: Status::Warn,
            message: "on battery".into(),
            hint: Some(
                "Apple Silicon throttles CPU/GPU/ANE on battery; identical dispatches can \
                 vary 2-4× depending on power state. Plug in for measurement-grade runs."
                    .into(),
            ),
        },
        None => {
            if is_macos {
                Check {
                    name: "power state".into(),
                    status: Status::Warn,
                    message: "could not read power source (`pmset -g batt` returned no status)".into(),
                    hint: Some("Check pmset permissions or power management daemon.".into()),
                }
            } else {
                Check {
                    name: "power state".into(),
                    status: Status::Pass,
                    message: "n/a (non-Apple Silicon? skipping)".into(),
                    hint: None,
                }
            }
        }
    }
}

fn check_power_state() -> Check {
    power_state_status(read_power_source(), cfg!(target_os = "macos"))
}

const MISSION_ENVELOPE_READABILITY_CHECK_NAME: &str = "mission envelope readability";

/// Scans every mission directory, so an aborted mission's envelope can be named too. Why: #1881.
fn check_mission_envelope_readability() -> Check {
    let missions_root = darkmux_crew::loader::missions_dir();
    // Includes an unknown `status`: the dashboard shows both as unparseable.
    let mut unparseable: Vec<String> = Vec::new();
    // The dashboard row is right; only the `outcome` detail is unknown.
    let mut outcome_drift: Vec<String> = Vec::new();
    let mut readable_count = 0u32;
    if let Ok(entries) = std::fs::read_dir(&missions_root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(mission_id) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            match darkmux_crew::lifecycle::load_envelope(mission_id) {
                Ok(Some(envelope)) if envelope.status == darkmux_crew::envelope::MissionOutcomeStatus::Unknown => {
                    unparseable.push(format!("{mission_id} (unrecognized status)"));
                }
                Ok(Some(envelope)) => {
                    readable_count += 1;
                    if envelope.outcome.as_ref().is_some_and(|o| o.is_unknown()) {
                        outcome_drift.push(mission_id.to_string());
                    }
                }
                Ok(None) => {}
                Err(e) => unparseable.push(format!("{mission_id} ({e})")),
            }
        }
    }
    if unparseable.is_empty() && outcome_drift.is_empty() {
        return Check {
            name: MISSION_ENVELOPE_READABILITY_CHECK_NAME.into(),
            status: Status::Pass,
            message: format!("{readable_count} mission envelope(s) parsed cleanly"),
            hint: None,
        };
    }
    let mut parts: Vec<String> = vec![format!("{readable_count} fully clean")];
    if !unparseable.is_empty() {
        parts.push(format!(
            "{} this binary could not resolve a status for: {}",
            unparseable.len(),
            unparseable.join(", ")
        ));
    }
    if !outcome_drift.is_empty() {
        parts.push(format!(
            "{} render correctly but carry an unrecognized outcome detail: {}",
            outcome_drift.len(),
            outcome_drift.join(", ")
        ));
    }
    Check {
        name: MISSION_ENVELOPE_READABILITY_CHECK_NAME.into(),
        status: Status::Warn,
        message: parts.join("; "),
        hint: Some(
            "Likely schema drift between fleet machines — a newer darkmux wrote a \
             status/outcome value this binary's release doesn't recognize yet. A run with an \
             unrecognized STATUS renders \"unparseable\" on the dashboard, never a false \
             completed/green run; a run with only an unrecognized OUTCOME detail still renders \
             correctly by its known status — only the docket-coverage detail is unreadable. \
             Compare `darkmux --version` here against the machine that wrote the envelope, and \
             upgrade this machine if it's behind."
                .into(),
        ),
    }
}


fn which(cmd: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    for dir in env::split_paths(&path) {
        let full = dir.join(cmd);
        if full.is_file() && is_executable(&full) {
            return Some(full);
        }
    }
    None
}

fn is_executable(p: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        match std::fs::metadata(p) {
            Ok(md) => md.permissions().mode() & 0o111 != 0,
            Err(_) => false,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = p;
        true
    }
}

/// For `serve`'s /machine/specs. Why: #275.
pub fn reclaimable_gb_for_specs() -> Option<u64> {
    read_reclaimable_gb()
}

/// Lets callers compute the same headroom. Why: #275.
pub const RAM_SAFETY_MARGIN_GB_FOR_SPECS: u64 = RAM_SAFETY_MARGIN_GB;

/// Floored at 0; `None` when reclaimable memory cannot be read. `serve` and `init` share it. Why: #3020.
pub fn ai_headroom_bytes() -> Option<u64> {
    ai_headroom_bytes_with(&engine::local().loaded().unwrap_or_default())
}

/// Spares a caller that holds a listing another `lms ps`; pass an unknown listing as empty. Why: #3428.
pub fn ai_headroom_bytes_with(resident: &[darkmux_types::LoadedModel]) -> Option<u64> {
    let resident_gb = resident.iter().filter_map(|m| darkmux_types::size::parse_size_gb(&m.size)).sum::<f64>();
    headroom_bytes_from(read_reclaimable_gb(), resident_gb, RAM_SAFETY_MARGIN_GB)
}

fn headroom_bytes_from(reclaimable_gb: Option<u64>, resident_gb: f64, safety_gb: u64) -> Option<u64> {
    let real_gb = (reclaimable_gb? as f64) + resident_gb - (safety_gb as f64);
    // A float-to-int `as` cast saturates, so a negative figure becomes 0.
    Some((real_gb * 1024.0 * 1024.0 * 1024.0).round() as u64)
}

/// In whole GiB. The one figure every memory decision reads, never an OS check here. Why: #3511.
fn read_reclaimable_gb() -> Option<u64> {
    reclaimable_gb_from(darkmux_platform::current())
}

fn reclaimable_gb_from(platform: &dyn darkmux_platform::Platform) -> Option<u64> {
    darkmux_types::residency_lock::reclaimable_bytes_on(platform).map(|bytes| bytes / (1024 * 1024 * 1024))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PowerSource {
    Ac,
    Battery,
}

fn read_power_source() -> Option<PowerSource> {
    let out = Command::new("pmset").args(["-g", "batt"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    if text.contains("AC Power") {
        Some(PowerSource::Ac)
    } else if text.contains("Battery Power") {
        Some(PowerSource::Battery)
    } else {
        None
    }
}

fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or("")
}


/// Prints each distinct explanation once, with every document it covers; the count stays per document.
/// Why: #2003.
fn summarize_findings(registered: usize, findings: &[(String, String)]) -> String {
    let mut order: Vec<&str> = Vec::new();
    let mut groups: std::collections::HashMap<&str, Vec<&str>> = std::collections::HashMap::new();
    for (id, text) in findings {
        let entry = groups.entry(text.as_str()).or_insert_with(|| {
            order.push(text.as_str());
            Vec::new()
        });
        entry.push(id.as_str());
    }

    let rendered: Vec<String> = order
        .iter()
        .map(|text| {
            let ids = &groups[*text];
            match ids.len() {
                1 => format!("\"{}\": {text}", ids[0]),
                n => format!("{text} — affects {n} config(s): {}", ids.join(", ")),
            }
        })
        .collect();

    format!(
        "{registered} mission config(s) registered, {} issue(s): {}",
        findings.len(),
        rendered.join(" | ")
    )
}

/// The serve panel sets `COLUMNS` to the client's width. The floor is 40 because the marker and name
/// take 27. Why: #1995.
fn output_width() -> usize {
    std::env::var("COLUMNS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .map(|w| w.clamp(40, 200))
        .unwrap_or(100)
}

/// For raw text only: ANSI escapes would count toward the width. A word too long is never broken. Why: #1995.
fn wrap_hanging(text: &str, width: usize, indent: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();

    for word in text.split_whitespace() {
        // The caller has already paid for the first line's prefix.
        let budget = if out.is_empty() { width } else { width.saturating_sub(indent) };
        if cur.is_empty() {
            cur.push_str(word);
        } else if cur.chars().count() + 1 + word.chars().count() <= budget {
            cur.push(' ');
            cur.push_str(word);
        } else {
            out.push(std::mem::take(&mut cur));
            cur.push_str(word);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    if out.is_empty() {
        return vec![String::new()];
    }

    let pad = " ".repeat(indent);
    out.into_iter()
        .enumerate()
        .map(|(i, l)| if i == 0 { l } else { format!("{pad}{l}") })
        .collect()
}

fn render_check_block(c: &Check, width: usize) -> Vec<String> {
    const NAME_COL: usize = 22;
    let marker = match c.status {
        Status::Pass => darkmux_types::style::success("✓"),
        Status::Warn => darkmux_types::style::warn("⚠"),
        Status::Fail => darkmux_types::style::error("✗"),
    };
    // The name's real length, so a long one moves the wrap column instead of overflowing.
    let head = 2 + 1 + 1 + c.name.chars().count().max(NAME_COL) + 1;
    let body = width.saturating_sub(head).max(20);

    let mut lines = Vec::new();
    let msg = wrap_hanging(&c.message, body, 0);
    lines.push(format!("  {} {:<NAME_COL$} {}", marker, c.name, msg[0]));
    for cont in &msg[1..] {
        lines.push(format!("{}{}", " ".repeat(head), cont));
    }

    if let Some(hint) = c.hint.as_ref() {
        push_hint_lines(&mut lines, hint, width);
    }
    lines
}

/// The user pastes the block out of the terminal, so it renders verbatim.
const PASTE_BLOCK_OPEN: &str = "bash <<'";

/// A paste block stays verbatim at column zero: wrapping or the gutter would break the paste. Why: #3003.
fn push_hint_lines(lines: &mut Vec<String>, hint: &str, width: usize) {
    // Eight spaces, the arrow, a space.
    const HINT_HEAD: usize = 10;
    let mut terminator: Option<String> = None;
    for raw in hint.lines() {
        if let Some(end) = terminator.as_deref() {
            let done = raw == end;
            lines.push(raw.to_string());
            if done {
                terminator = None;
            }
            continue;
        }
        if let Some(rest) = raw.strip_prefix(PASTE_BLOCK_OPEN) {
            terminator = rest.split('\'').next().map(str::to_string);
            lines.push(raw.to_string());
            continue;
        }
        let wrapped = wrap_hanging(raw, width.saturating_sub(HINT_HEAD).max(20), 0);
        lines.push(format!("        → {}", darkmux_types::style::dim(&wrapped[0])));
        for cont in &wrapped[1..] {
            lines.push(format!("{}{}", " ".repeat(HINT_HEAD), darkmux_types::style::dim(cont)));
        }
    }
}

fn print_check_line(c: &Check) {
    for line in render_check_block(c, output_width()) {
        println!("{line}");
    }
}

/// Quotes the first Fail, else the first Warn. Why: #934.
fn verdict_banner(r: &DoctorReport) -> String {
    verdict_banner_at(r, output_width())
}

/// Wrapped before styling: ANSI escapes would count toward the width. Why: #1995.
fn verdict_banner_at(r: &DoctorReport, width: usize) -> String {
    let headline =
        |s: Status| r.checks.iter().find(|c| c.status == s).map(|c| format!("{}: {}", c.name, c.message));
    // One line only: messages are unbounded, and the check's own block prints this one in full. Why: #2002.
    let render = |text: String| {
        let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if flat.chars().count() <= width {
            return flat;
        }
        // One column short, to leave room for the ellipsis.
        let first = wrap_hanging(&flat, width.saturating_sub(1).max(20), 0)
            .into_iter()
            .next()
            .unwrap_or_default();
        format!("{first}…")
    };
    match r.worst_status() {
        Status::Pass => darkmux_types::style::success("● ok — every check passed"),
        Status::Warn => darkmux_types::style::warn(&render(format!(
            "● needs attention — {}",
            headline(Status::Warn).unwrap_or_else(|| "see the warnings below".into())
        ))),
        Status::Fail => darkmux_types::style::error(&render(format!(
            "● broken — {}",
            headline(Status::Fail).unwrap_or_else(|| "see the failures below".into())
        ))),
    }
}

const UPGRADE_SKILL_URL: &str = "https://github.com/kstrat2001/darkmux/blob/main/docs/upgrade/darkmux-upgrade/SKILL.md";

fn upgrade_skill_pointer(r: &DoctorReport) -> Option<String> {
    let found = r.checks.iter().any(|c| {
        c.status != Status::Pass
            && (c.name.starts_with(USER_FILE_KEYS_CHECK_NAME)
                || c.name == RETIRED_ENV_CHECK_NAME)
    });
    found.then(|| {
        format!(
            "retired config keys or env vars found: an agent can apply the fixes by following the optional, \
             one-time upgrade skill at {UPGRADE_SKILL_URL}"
        )
    })
}

/// Shaped before the renderer wraps, so no withheld value is split across a line. Execution-surface rows
/// lose their detail whole; every other row loses only the values in `w`. Why: #3157.
pub fn shape_for_remote(r: &mut DoctorReport, w: &darkmux_types::panel_audience::Withheld) {
    use darkmux_types::panel_audience::WITHHELD;
    for c in &mut r.checks {
        c.message = if fleet_submission::EXECUTION_SURFACE_ROWS.contains(&c.name.as_str()) {
            WITHHELD.to_string()
        } else {
            w.scrub(&c.message)
        };
        c.hint = c.hint.as_deref().map(|h| w.scrub(h));
    }
}

/// Prints only problems unless `verbose`; passing checks collapse to a count. Why: #1130.
pub fn print_report(r: &DoctorReport, verbose: bool) -> Result<()> {
    println!("{}", darkmux_types::style::header(&format!("darkmux doctor — {} checks", r.checks.len())));
    println!();
    println!("{}", verdict_banner(r));
    println!();
    if verbose {
        for c in &r.checks {
            print_check_line(c);
        }
    } else {
        // Shown even when passing: which build this is, and where the viewer is.
        let always_show = |c: &&Check| {
            c.name == BUILD_CHECK_NAME || (c.name == DAEMON_CHECK_NAME && c.status == Status::Pass)
        };
        for c in r.checks.iter().filter(always_show) {
            print_check_line(c);
        }
        let collapsed = r
            .checks
            .iter()
            .filter(|c| c.status == Status::Pass && !always_show(c))
            .count();
        if collapsed > 0 {
            println!(
                "  {} {}",
                darkmux_types::style::success("✓"),
                darkmux_types::style::dim(&format!("{collapsed} more checks passed — `-v` for detail")),
            );
        }
        for c in r.checks.iter().filter(|c| c.status != Status::Pass) {
            print_check_line(c);
        }
    }
    println!();
    let summary = match r.worst_status() {
        Status::Pass => darkmux_types::style::success(&format!(
            "all {} checks passed{}",
            r.pass_count(),
            if r.warn_count() > 0 {
                format!(" ({} warning(s))", r.warn_count())
            } else {
                "".into()
            }
        )),
        Status::Warn => darkmux_types::style::warn(&format!(
            "{} pass, {} warn — workable but worth a look",
            r.pass_count(),
            r.warn_count()
        )),
        Status::Fail => darkmux_types::style::error(&format!(
            "{} pass, {} warn, {} fail — fix failures before running darkmux end-to-end",
            r.pass_count(),
            r.warn_count(),
            r.fail_count()
        )),
    };
    println!("{summary}");
    if let Some(pointer) = upgrade_skill_pointer(r) {
        println!("{pointer}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {


    const T0: u64 = 1_800_000_000_000;

    #[test]
    fn a_fresh_cached_tag_is_reused_without_a_fetch() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("run").join("release-check.json");
        let first = super::latest_release_tag_cached(&cache, T0, "5.12.0", || Ok("5.12.0".into()));
        assert_eq!(first.as_deref(), Ok("5.12.0"));
        let again = super::latest_release_tag_cached(&cache, T0 + super::RELEASE_CHECK_CACHE_MS - 1, "5.12.0", || panic!("a fresh tag needs no fetch"));
        assert_eq!(again.as_deref(), Ok("5.12.0"));
    }

    #[test]
    fn a_stale_or_future_stamped_tag_is_fetched_again() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("release-check.json");
        super::latest_release_tag_cached(&cache, T0, "5.12.0", || Ok("5.12.0".into())).unwrap();
        let stale = super::latest_release_tag_cached(&cache, T0 + super::RELEASE_CHECK_CACHE_MS, "5.12.0", || Ok("5.13.0".into()));
        assert_eq!(stale.as_deref(), Ok("5.13.0"), "a stale tag is refetched and recached");
        let back = super::latest_release_tag_cached(&cache, T0 - 1, "5.12.0", || Ok("5.12.1".into()));
        assert_eq!(back.as_deref(), Ok("5.12.1"), "a clock that went back refetches");
    }

    /// Why: #3701.
    #[test]
    fn a_cached_tag_older_than_the_installed_version_is_fetched_again() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("release-check.json");
        super::latest_release_tag_cached(&cache, T0, "5.12.0", || Ok("5.12.0".into())).unwrap();
        let upgraded = super::latest_release_tag_cached(&cache, T0 + 1, "5.13.0", || Ok("5.13.0".into()));
        assert_eq!(upgraded.as_deref(), Ok("5.13.0"));
        let same = super::latest_release_tag_cached(&cache, T0 + 2, "5.13.0", || panic!("current: no fetch"));
        assert_eq!(same.as_deref(), Ok("5.13.0"));
    }

    /// Why: #3701.
    #[test]
    fn a_build_ahead_of_the_latest_release_fetches_once_an_hour() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("release-check.json");
        let fetches = std::cell::Cell::new(0);
        for i in 0..5 {
            let tag = super::latest_release_tag_cached(&cache, T0 + i, "5.13.0", || {
                fetches.set(fetches.get() + 1);
                Ok("5.12.0".into())
            });
            assert_eq!(tag.as_deref(), Ok("5.12.0"));
        }
        assert_eq!(fetches.get(), 1);
    }

    #[test]
    fn a_failed_fetch_is_not_cached_and_garbage_is_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("release-check.json");
        assert!(super::latest_release_tag_cached(&cache, T0, "5.12.0", || Err("offline".into())).is_err());
        assert!(!cache.exists(), "nothing is cached on a failure");
        std::fs::write(&cache, "not json").unwrap();
        let fetched = super::latest_release_tag_cached(&cache, T0, "5.12.0", || Ok("5.12.0".into()));
        assert_eq!(fetched.as_deref(), Ok("5.12.0"));
    }


    #[test]
    fn ai_headroom_is_reclaimable_plus_resident_minus_safety_in_bytes() {
        const GIB: u64 = 1024 * 1024 * 1024;
        // Never a 0, which would read as "full".
        assert_eq!(headroom_bytes_from(None, 4.0, 2), None);
        assert_eq!(headroom_bytes_from(Some(1), 0.0, 2), Some(0));
        assert_eq!(headroom_bytes_from(Some(0), 0.0, 2), Some(0));
        assert_eq!(headroom_bytes_from(Some(3), 0.5, 2), Some(GIB + GIB / 2));
        assert_eq!(headroom_bytes_from(Some(60), 17.25, 2), Some(75 * GIB + GIB / 4));
        // Rounds rather than truncates.
        assert_eq!(headroom_bytes_from(Some(2), 1.0 / (GIB as f64) * 0.6, 2), Some(1));
    }


    #[test]
    fn reclaimable_gb_is_the_platforms_answer_in_whole_gib() {
        use darkmux_platform::FakePlatform;
        const GIB: u64 = 1024 * 1024 * 1024;
        let platform = |bytes| FakePlatform { reclaimable_memory_bytes: bytes, ..FakePlatform::default() };
        assert_eq!(reclaimable_gb_from(&platform(Some(40 * GIB + GIB / 2))), Some(40));
        assert_eq!(reclaimable_gb_from(&platform(None)), None);
        assert_eq!(
            headroom_bytes_from(reclaimable_gb_from(&platform(Some(40 * GIB))), 4.0, 2),
            Some(42 * GIB)
        );
    }
    /// ANSI escapes would count toward a width assertion.
    pub(crate) fn strip_ansi(s: &str) -> String {
        let mut out = String::new();
        let mut chars = s.chars();
        while let Some(ch) = chars.next() {
            if ch == '\u{1b}' {
                for c in chars.by_ref() {
                    if c == 'm' {
                        break;
                    }
                }
            } else {
                out.push(ch);
            }
        }
        out
    }


    #[test]
    fn a_remote_viewer_keeps_every_row_and_remedy_and_loses_the_execution_surface() {
        use darkmux_types::panel_audience::{Withheld, WITHHELD};
        let row = |name: &str, status, message: &str, hint: Option<&str>| Check {
            name: name.into(),
            status,
            message: message.into(),
            hint: hint.map(str::to_string),
        };
        let full = DoctorReport {
            checks: vec![
                row("fleet listener", Status::Pass, "listening on 100.64.0.2:8766; fleet.busy_policy `queue`", None),
                row("fleet identity", Status::Pass, "tailscale: this machine is `studio` at 100.64.0.2", None),
                row("fleet trust", Status::Warn, "laptop may run fast (roles: coder; images: img:1)", Some("`darkmux machine untrust laptop`")),
                row("lms binary", Status::Fail, "`/opt/fake/bin/lms` not found", Some("set `lms_bin` (now /opt/fake/bin/lms)")),
                row("models loaded", Status::Pass, "2 resident", None),
            ],
        };
        let mut shown = full.clone();
        shape_for_remote(&mut shown, &Withheld::from_values(["/opt/fake/bin/lms".to_string()]));
        let by_name = |name: &str| shown.checks.iter().find(|c| c.name == name).unwrap();
        for name in fleet_submission::EXECUTION_SURFACE_ROWS {
            assert_eq!(by_name(name).message, WITHHELD, "{name}");
        }
        assert_eq!(by_name("fleet trust").hint.as_deref(), Some("`darkmux machine untrust laptop`"), "the remedy stays");
        assert_eq!(by_name("lms binary").message, format!("`{WITHHELD}` not found"));
        assert_eq!(by_name("lms binary").hint.as_deref(), Some(format!("set `lms_bin` (now {WITHHELD})").as_str()));
        assert_eq!(by_name("models loaded").message, "2 resident");
        let summary = |r: &DoctorReport| r.checks.iter().map(|c| (c.name.clone(), c.status)).collect::<Vec<_>>();
        assert_eq!(summary(&shown), summary(&full), "every row and status stays");
    }


    fn temp_root_with(dirs: &[&str], files: &[&str]) -> tempfile::TempDir {
        let root = tempfile::TempDir::new().unwrap();
        for d in dirs {
            std::fs::create_dir_all(root.path().join(d)).unwrap();
        }
        for f in files {
            std::fs::write(root.path().join(f), b"x").unwrap();
        }
        root
    }

    /// Why: #2972.
    #[test]
    fn the_scan_counts_an_orphaned_resume_record() {
        let root = temp_root_with(
            &["darkmux-out-coder-1"],
            &["darkmux-out-coder-1.resume_origin.json", "darkmux-out-coder-2.resume_origin.json"],
        );
        let residue = summarize_temp_residue(root.path());
        assert_eq!(residue.total, 1);
        assert_eq!(residue.orphaned_records, 1, "only the record whose dir is gone is an orphan");
    }

    #[test]
    fn the_scan_counts_only_darkmux_namespaced_directories() {
        let root = temp_root_with(
            &[
                "darkmux-flow-test-1",
                "darkmux-flow-test-2",
                "dmx-dialectic-test-3",
                // Another tool's, and the operator's own.
                "tmp.AbCdEf",
                "com.apple.something",
                "my-darkmux-notes",
            ],
            // darkmux's temp files do not outlive one call.
            &["darkmux-remote-1-0.curl"],
        );

        let residue = summarize_temp_residue(root.path());

        assert_eq!(residue.total, 3, "only the three darkmux directories: {residue:?}");
        assert_eq!(
            residue.families,
            vec![("darkmux-flow-test".to_string(), 2), ("dmx-dialectic-test".to_string(), 1)],
            "families collapse the numeric segments and sort largest-first"
        );
        assert!(!residue.truncated);
    }

    #[test]
    fn a_family_is_the_name_with_its_numeric_segments_dropped() {
        assert_eq!(temp_residue_family("darkmux-flow-test-8261"), "darkmux-flow-test");
        assert_eq!(
            temp_residue_family("darkmux-out-pr-reviewer-1725000000000000"),
            "darkmux-out-pr-reviewer"
        );
        assert_eq!(
            temp_residue_family("darkmux-runtime-test-out-412-99-3"),
            "darkmux-runtime-test-out"
        );
        assert_eq!(
            temp_residue_family("darkmux-412-99-review"),
            "darkmux-review",
            "a numeric segment in the MIDDLE collapses too — acp_panel's name puts the pid \
             and the nanos before the word"
        );
        assert_eq!(
            temp_residue_family("darkmux-test-isolated"),
            "darkmux-test-isolated",
            "a name with no numeric segment is its own family, unchanged"
        );
    }

    #[test]
    fn the_check_stays_quiet_below_the_threshold_and_names_the_families_above_it() {
        let quiet: Vec<String> =
            (0..3).map(|n| format!("darkmux-out-coder-{n}")).collect();
        let quiet: Vec<&str> = quiet.iter().map(|s| s.as_str()).collect();
        let root = temp_root_with(&quiet, &[]);
        let residue = summarize_temp_residue(root.path());
        assert!(
            residue.total < TEMP_RESIDUE_WARN_AT,
            "sanity: three dirs must be under the threshold"
        );

        let many: Vec<String> = (0..TEMP_RESIDUE_WARN_AT)
            .map(|n| format!("darkmux-flow-test-{n}"))
            .collect();
        let many: Vec<&str> = many.iter().map(|s| s.as_str()).collect();
        let root = temp_root_with(&many, &[]);
        let residue = summarize_temp_residue(root.path());
        assert_eq!(residue.total, TEMP_RESIDUE_WARN_AT);
        assert_eq!(residue.families, vec![("darkmux-flow-test".to_string(), TEMP_RESIDUE_WARN_AT)]);
    }

    /// One sibling directory per pid, not a shared parent. Why: #2782.
    #[test]
    fn per_pid_test_isolated_roots_count_separately_and_share_one_family() {
        let names = [
            "darkmux-test-isolated-111",
            "darkmux-test-isolated-222",
            "darkmux-test-isolated-333",
        ];
        let root = temp_root_with(&names, &[]);
        let residue = summarize_temp_residue(root.path());
        assert_eq!(
            residue.total, 3,
            "each per-pid root is its own directory under the temp root"
        );
        assert_eq!(
            residue.families,
            vec![(darkmux_types::paths::TEST_ISOLATED_DIR_NAME.to_string(), 3)],
            "…and they all report under the one family, so the breakdown stays \
             one line however many processes have run"
        );
    }

    #[test]
    fn an_unreadable_temp_root_reports_nothing() {
        let residue = summarize_temp_residue(std::path::Path::new("/nonexistent-temp-root-2707"));
        assert_eq!(residue, TempResidue::default());
    }

    #[test]
    fn the_live_check_describes_rather_than_adjudicates() {
        let check = check_temp_residue();
        assert_ne!(check.status, Status::Fail, "temp residue is a fact, never a failure");
        assert!(
            check.message.contains(&std::env::temp_dir().display().to_string()),
            "the message must name the directory the count came from: {}",
            check.message
        );
    }

    #[test]
    fn the_verdict_banner_is_one_line_however_long_the_worst_message_is() {
        let huge = std::iter::repeat_n("some very wordy finding text about a config", 200)
            .collect::<Vec<_>>()
            .join(" | ");
        let r = DoctorReport {
            checks: vec![Check {
                name: "mission config registry".into(),
                status: Status::Warn,
                message: huge,
                hint: None,
            }],
        };
        for width in [56usize, 80, 100, 200] {
            let banner = strip_ansi(&verdict_banner_at(&r, width));
            assert_eq!(banner.lines().count(), 1, "width {width}: banner must be ONE line");
            assert!(
                banner.chars().count() <= width,
                "width {width}: banner is {} chars: {banner:?}",
                banner.chars().count()
            );
            assert!(banner.ends_with('…'), "a truncated banner must say so: {banner:?}");
        }
    }

    #[test]
    fn a_short_verdict_banner_is_not_truncated() {
        let r = DoctorReport {
            checks: vec![Check {
                name: "daemon".into(),
                status: Status::Warn,
                message: "not reachable".into(),
                hint: None,
            }],
        };
        let banner = strip_ansi(&verdict_banner_at(&r, 100));
        assert_eq!(banner, "● needs attention — daemon: not reachable");
        assert!(!banner.ends_with('…'), "nothing was cut, so nothing may claim it was");
    }


    #[test]
    fn identical_findings_state_their_explanation_once() {
        // Why: #2003.
        let text = "user-tier copy declares schema 2.2, but this binary's is 2.3 — \
                    a long shared explanation that is identical for every document";
        let findings: Vec<(String, String)> = ["p5-gate-coder", "pr-approve", "pr-list"]
            .iter()
            .map(|id| ((*id).to_string(), text.to_string()))
            .collect();
        let out = summarize_findings(17, &findings);

        assert_eq!(
            out.matches("a long shared explanation").count(),
            1,
            "the shared explanation must appear exactly once: {out}"
        );
        for id in ["p5-gate-coder", "pr-approve", "pr-list"] {
            assert!(out.contains(id), "every affected id must still be named: {out}");
        }
        assert!(out.contains("17 mission config(s) registered"), "{out}");
        assert!(out.contains("3 issue(s)"), "the issue count is per document, not per group: {out}");
    }

    #[test]
    fn distinct_findings_are_each_reported_with_their_own_id() {
        let findings = vec![
            ("alpha".to_string(), "a dangling depends_on".to_string()),
            ("bravo".to_string(), "an empty id".to_string()),
        ];
        let out = summarize_findings(2, &findings);
        assert!(out.contains("alpha") && out.contains("a dangling depends_on"), "{out}");
        assert!(out.contains("bravo") && out.contains("an empty id"), "{out}");
        assert!(out.contains("2 issue(s)"), "{out}");
    }

    #[test]
    fn grouping_collapses_length_not_information() {
        let text = "x".repeat(600);
        let many: Vec<(String, String)> =
            (0..15).map(|i| (format!("cfg-{i}"), text.clone())).collect();
        let grouped = summarize_findings(17, &many);
        let ungrouped: usize = many.iter().map(|(i, t)| i.len() + t.len() + 6).sum();
        assert!(
            grouped.len() < ungrouped / 5,
            "grouping must actually shorten the message: {} vs {ungrouped}",
            grouped.len()
        );
        for i in 0..15 {
            assert!(grouped.contains(&format!("cfg-{i}")), "id cfg-{i} was lost");
        }
    }


    #[test]
    fn wrap_hanging_leaves_a_short_line_alone() {
        let out = wrap_hanging("already short", 40, 4);
        assert_eq!(out, vec!["already short".to_string()]);
    }

    #[test]
    fn wrap_hanging_never_exceeds_the_width() {
        let long = "a darkmux serve daemon is running a DIFFERENT build than this binary \
                    so anything you verify against it is testing that build, not this one";
        for width in [40usize, 60, 80, 100, 200] {
            for line in wrap_hanging(long, width, 8) {
                assert!(
                    line.chars().count() <= width,
                    "width {width}: line of {} chars exceeds it: {line:?}",
                    line.chars().count()
                );
            }
        }
    }

    #[test]
    fn wrap_hanging_indents_continuations_but_not_the_first_line() {
        let out = wrap_hanging("one two three four five six seven eight nine", 20, 6);
        assert!(out.len() > 1, "expected a wrap at width 20: {out:?}");
        assert!(!out[0].starts_with(' '), "first line must not be indented: {:?}", out[0]);
        for cont in &out[1..] {
            assert!(cont.starts_with("      "), "continuation must carry the indent: {cont:?}");
        }
    }

    #[test]
    fn wrap_hanging_keeps_every_word_and_their_order() {
        let text = "alpha bravo charlie delta echo foxtrot golf hotel india juliet";
        let joined = wrap_hanging(text, 24, 3)
            .join(" ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(joined, text, "wrapping must not drop, duplicate or reorder words");
    }

    #[test]
    fn wrap_hanging_emits_an_overlong_word_rather_than_looping() {
        // It may exceed the width; it may not vanish.
        let word = "darkmux:qwen3.6-35b-a3b-turboquant-mlx-with-a-very-long-suffix";
        let out = wrap_hanging(&format!("see {word} now"), 20, 2);
        assert!(out.iter().any(|l| l.contains(word)), "the long word must survive: {out:?}");
        assert!(out.len() < 12, "must not fragment endlessly: {out:?}");
    }

    #[test]
    #[serial_test::serial]
    fn output_width_reads_columns_and_clamps_it() {
        let prev = std::env::var("COLUMNS").ok();
        std::env::set_var("COLUMNS", "72");
        assert_eq!(output_width(), 72, "an explicit COLUMNS must be honored");
        std::env::set_var("COLUMNS", "5");
        assert!(output_width() >= 40, "a nonsense-narrow COLUMNS must clamp up");
        std::env::set_var("COLUMNS", "100000");
        assert!(output_width() <= 200, "a nonsense-wide COLUMNS must clamp down");
        std::env::set_var("COLUMNS", "not-a-number");
        assert_eq!(output_width(), 100, "an unparsable COLUMNS falls back to the default");
        std::env::remove_var("COLUMNS");
        assert_eq!(output_width(), 100, "no COLUMNS falls back to the default");
        if let Some(v) = prev {
            std::env::set_var("COLUMNS", v);
        }
    }

    #[test]
    #[serial_test::serial]
    fn a_doctor_message_the_length_of_the_real_one_is_wrapped() {
        // Why: #1995.
        let prev = std::env::var("COLUMNS").ok();
        std::env::set_var("COLUMNS", "100");
        let c = Check {
            name: "daemon freshness".into(),
            status: Status::Warn,
            message: "a darkmux serve daemon is running a DIFFERENT build (2.11.0) than this \
                      binary (2.12.0) — it serves its in-memory code until restarted, so \
                      anything you verify against it is testing that build, not this one"
                .into(),
            hint: Some(
                "restart it: stop the running `darkmux serve` (Ctrl-C in its terminal, or \
                 `pkill -f 'darkmux serve'`) and start it again"
                    .into(),
            ),
        };
        for line in render_check_block(&c, output_width()) {
            let visible = strip_ansi(&line).chars().count();
            assert!(visible <= 100, "line of {visible} visible chars exceeds COLUMNS=100: {line:?}");
        }
        std::env::remove_var("COLUMNS");
        if let Some(v) = prev {
            std::env::set_var("COLUMNS", v);
        }
    }

    use super::*;


    #[serial_test::serial]
    #[test]
    fn check_gh_allowlist_disabled_by_default_is_pass() {
        let prev_e = std::env::var("DARKMUX_CMD_ENABLED").ok();
        let prev_a = std::env::var("DARKMUX_CMD_ALLOWED").ok();
        unsafe {
            std::env::remove_var("DARKMUX_CMD_ENABLED");
            std::env::remove_var("DARKMUX_CMD_ALLOWED");
        }
        let check = check_gh_allowlist();
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.contains("disabled"), "{}", check.message);
        unsafe {
            match prev_e {
                Some(v) => std::env::set_var("DARKMUX_CMD_ENABLED", v),
                None => std::env::remove_var("DARKMUX_CMD_ENABLED"),
            }
            match prev_a {
                Some(v) => std::env::set_var("DARKMUX_CMD_ALLOWED", v),
                None => std::env::remove_var("DARKMUX_CMD_ALLOWED"),
            }
        }
    }

    /// Why: #3726.
    #[serial_test::serial]
    #[test]
    fn check_gh_allowlist_names_the_source_of_each_value() {
        let message = |cfg: serde_json::Value, env: Option<&str>| {
            let _guard = darkmux_types::config_access::set_config_for_test(serde_json::from_value(cfg).unwrap());
            if let Some(v) = env {
                unsafe { std::env::set_var("DARKMUX_CMD_ENABLED", v) };
            }
            let message = check_gh_allowlist().message;
            unsafe { std::env::remove_var("DARKMUX_CMD_ENABLED") };
            message
        };
        let both = serde_json::json!({"schema_version": "1.21", "cmd": {"enabled": true, "allowed": ["pr-list"]}});
        let none = serde_json::json!({"schema_version": "1.21"});
        let split = message(both.clone(), Some("true"));
        assert!(split.contains("enabled (from DARKMUX_CMD_ENABLED env)"), "{split}");
        assert!(split.contains("allowed (from config.json): pr-list"), "{split}");
        assert!(message(both, None).contains("enabled (from config.json)"));
        assert!(message(none, None).contains("disabled (default)"), "neither tier sets it");
    }

    #[serial_test::serial]
    #[test]
    fn check_gh_allowlist_enabled_with_empty_list_warns() {
        let prev_e = std::env::var("DARKMUX_CMD_ENABLED").ok();
        let prev_a = std::env::var("DARKMUX_CMD_ALLOWED").ok();
        unsafe {
            std::env::set_var("DARKMUX_CMD_ENABLED", "true");
            std::env::remove_var("DARKMUX_CMD_ALLOWED");
        }
        let check = check_gh_allowlist();
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.message.contains("empty"), "{}", check.message);
        assert!(check.hint.is_some());
        unsafe {
            match prev_e {
                Some(v) => std::env::set_var("DARKMUX_CMD_ENABLED", v),
                None => std::env::remove_var("DARKMUX_CMD_ENABLED"),
            }
            match prev_a {
                Some(v) => std::env::set_var("DARKMUX_CMD_ALLOWED", v),
                None => std::env::remove_var("DARKMUX_CMD_ALLOWED"),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn check_gh_allowlist_enabled_with_verbs_is_pass_and_names_them() {
        let prev_e = std::env::var("DARKMUX_CMD_ENABLED").ok();
        let prev_a = std::env::var("DARKMUX_CMD_ALLOWED").ok();
        unsafe {
            std::env::set_var("DARKMUX_CMD_ENABLED", "true");
            std::env::set_var("DARKMUX_CMD_ALLOWED", "pr-list,pr-merge");
        }
        let check = check_gh_allowlist();
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.contains("pr-list"), "{}", check.message);
        assert!(check.message.contains("pr-merge"), "{}", check.message);
        assert!(check.message.contains("env"), "provenance named: {}", check.message);
        unsafe {
            match prev_e {
                Some(v) => std::env::set_var("DARKMUX_CMD_ENABLED", v),
                None => std::env::remove_var("DARKMUX_CMD_ENABLED"),
            }
            match prev_a {
                Some(v) => std::env::set_var("DARKMUX_CMD_ALLOWED", v),
                None => std::env::remove_var("DARKMUX_CMD_ALLOWED"),
            }
        }
    }


    #[serial_test::serial]
    /// A new setting is covered by registering it. Why: #2947.
    #[serial_test::serial]
    #[test]
    fn every_registered_enum_setting_fails_doctor_on_an_unknown_value() {
        use darkmux_types::config_enum::ENUM_SETTINGS;
        let row = |key: &str| -> Check {
            check_enum_settings().into_iter().find(|c| c.name == key).expect("a row for the setting")
        };
        assert_eq!(check_enum_settings().len(), ENUM_SETTINGS.len());
        for s in ENUM_SETTINGS {
            let prev = s.env.map(|v| (v, std::env::var(v).ok()));
            if let Some(v) = s.env {
                unsafe { std::env::remove_var(v) };
            }
            assert_eq!(row(s.key).status, Status::Pass, "{}: {:?}", s.key, row(s.key));

            {
                let _g = darkmux_types::config_access::set_config_for_test(
                    darkmux_types::config_enum::config_with_value(s, "zz-unknown"),
                );
                let path = darkmux_types::config_enum::config_path_of(s);
                let fails: Vec<Check> =
                    check_enum_settings().into_iter().filter(|c| c.status == Status::Fail).collect();
                assert_eq!(fails.len(), 1, "{}: one Fail row per bad value: {fails:?}", s.key);
                let c = fails.into_iter().next().unwrap();
                assert!(c.message.contains("`zz-unknown`") && c.message.contains(&path), "{c:?}");
                assert!(c.message.contains("config.json"), "names where it was set: {c:?}");
                // The row names the entry points that refuse, or the registry's reason none do: #2947.
                match s.no_scope_reason {
                    None => {
                        for sc in s.scopes {
                            assert!(c.message.contains(sc.label()), "{}: row omits `{}`: {c:?}", s.key, sc.label());
                        }
                    }
                    Some(reason) => {
                        assert!(c.message.contains(reason), "{}: row omits the no-scope reason: {c:?}", s.key);
                        assert!(!c.message.contains("Refused at preflight"), "{}: claims a refusal: {c:?}", s.key);
                    }
                }
                let hint = c.hint.clone().unwrap_or_default();
                for (t, _) in s.values {
                    assert!(hint.contains(t), "{}: valid value `{t}` missing from {hint}", s.key);
                }
            }
            if let Some(v) = s.env {
                unsafe { std::env::set_var(v, "zz-unknown-env") };
                let c = row(s.key);
                unsafe { std::env::remove_var(v) };
                assert_eq!(c.status, Status::Fail, "{}: {c:?}", s.key);
                assert!(c.message.contains("`zz-unknown-env`") && c.message.contains(v), "{c:?}");
            }
            if let Some((v, Some(old))) = prev {
                unsafe { std::env::set_var(v, old) };
            }
        }
    }


    #[serial_test::serial]
    #[test]
    fn check_turn_delay_zero_by_default_is_pass() {
        let prev = std::env::var("DARKMUX_TURN_DELAY_MS").ok();
        unsafe { std::env::remove_var("DARKMUX_TURN_DELAY_MS") };
        let check = check_turn_delay();
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.contains("0ms"), "{}", check.message);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_TURN_DELAY_MS", v),
                None => std::env::remove_var("DARKMUX_TURN_DELAY_MS"),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn check_turn_delay_below_timeout_is_pass_and_names_provenance() {
        let prev_d = std::env::var("DARKMUX_TURN_DELAY_MS").ok();
        let prev_t = std::env::var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS").ok();
        unsafe {
            std::env::set_var("DARKMUX_TURN_DELAY_MS", "3000");
            std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS");
        }
        let check = check_turn_delay();
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.contains("3000ms"), "{}", check.message);
        assert!(check.message.contains("env"), "provenance named: {}", check.message);
        unsafe {
            match prev_d {
                Some(v) => std::env::set_var("DARKMUX_TURN_DELAY_MS", v),
                None => std::env::remove_var("DARKMUX_TURN_DELAY_MS"),
            }
            match prev_t {
                Some(v) => std::env::set_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", v),
                None => std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS"),
            }
        }
    }

    /// Only the numeric-env row reports it, and never quotes the value. Why: #2094.
    #[serial_test::serial]
    #[test]
    fn an_unparseable_knob_env_var_gets_one_fail_row_and_its_value_is_never_quoted() {
        type Case = (&'static str, &'static str, fn() -> Check);
        let cases: [Case; 3] = [
            ("DARKMUX_TURN_DELAY_MS", "3s", check_turn_delay),
            ("DARKMUX_HOST_SAMPLER_INTERVAL_MS", "5s", check_host_sampler_interval),
            ("DARKMUX_RUNTIME_GENERATION_CHECKPOINT_INTERVAL", "4k", check_generation_checkpoint_interval),
        ];
        for (var, garbage, check) in cases {
            let _bad = EnvGuard::set(var, garbage);
            let row = check();
            assert_eq!(row.status, Status::Pass, "{var}: the knob row reports the resolved value: {}", row.message);
            assert!(!row.message.contains(garbage), "{var}: never the value: {}", row.message);
            assert!(!row.message.contains(&format!("from {var} env")), "{var}: not env provenance: {}", row.message);
            let fails: Vec<Check> = check_numeric_env().into_iter().filter(|c| c.name.contains(var)).collect();
            assert_eq!(fails.len(), 1, "{var}: one Fail row: {fails:?}");
            assert_eq!(fails[0].status, Status::Fail);
        }
    }

    #[serial_test::serial]
    #[test]
    fn check_turn_delay_at_or_above_timeout_warns_and_names_the_clamp() {
        let prev_d = std::env::var("DARKMUX_TURN_DELAY_MS").ok();
        let prev_t = std::env::var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS").ok();
        unsafe {
            std::env::set_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", "10");
            std::env::set_var("DARKMUX_TURN_DELAY_MS", "10000");
        }
        let check = check_turn_delay();
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.message.contains("10000ms"), "{}", check.message);
        assert!(check.message.contains("5000ms"), "names the clamped half: {}", check.message);
        assert!(check.hint.is_some());
        unsafe {
            match prev_d {
                Some(v) => std::env::set_var("DARKMUX_TURN_DELAY_MS", v),
                None => std::env::remove_var("DARKMUX_TURN_DELAY_MS"),
            }
            match prev_t {
                Some(v) => std::env::set_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", v),
                None => std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS"),
            }
        }
    }

    /// The runtime's clamp band, which doctor must match. Why: #2094.
    #[serial_test::serial]
    #[test]
    fn check_turn_delay_at_half_the_timeout_warns_though_well_below_the_full_timeout() {
        let prev_d = std::env::var("DARKMUX_TURN_DELAY_MS").ok();
        let prev_t = std::env::var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS").ok();
        unsafe {
            // 6000 ms is over half of the 10 s timeout and well below all of it.
            std::env::set_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", "10");
            std::env::set_var("DARKMUX_TURN_DELAY_MS", "6000");
        }
        let check = check_turn_delay();
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.message.contains("6000ms"), "{}", check.message);
        assert!(check.message.contains("5000ms"), "names the clamped half: {}", check.message);
        assert!(check.hint.is_some());
        unsafe {
            match prev_d {
                Some(v) => std::env::set_var("DARKMUX_TURN_DELAY_MS", v),
                None => std::env::remove_var("DARKMUX_TURN_DELAY_MS"),
            }
            match prev_t {
                Some(v) => std::env::set_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", v),
                None => std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS"),
            }
        }
    }


    #[serial_test::serial]
    #[test]
    fn check_reasoning_checkpoint_interval_unset_is_pass_and_names_built_in() {
        let prev = std::env::var("DARKMUX_RUNTIME_REASONING_CHECKPOINT_INTERVAL").ok();
        unsafe { std::env::remove_var("DARKMUX_RUNTIME_REASONING_CHECKPOINT_INTERVAL") };
        let check = check_reasoning_checkpoint_interval();
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.contains("1000 tokens"), "{}", check.message);
        assert!(check.message.contains("built-in"), "{}", check.message);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_RUNTIME_REASONING_CHECKPOINT_INTERVAL", v),
                None => std::env::remove_var("DARKMUX_RUNTIME_REASONING_CHECKPOINT_INTERVAL"),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn check_reasoning_checkpoint_interval_env_override_names_the_value_and_env() {
        let prev = std::env::var("DARKMUX_RUNTIME_REASONING_CHECKPOINT_INTERVAL").ok();
        unsafe { std::env::set_var("DARKMUX_RUNTIME_REASONING_CHECKPOINT_INTERVAL", "500") };
        let check = check_reasoning_checkpoint_interval();
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.contains("500 tokens"), "{}", check.message);
        assert!(check.message.contains("env"), "provenance named: {}", check.message);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_RUNTIME_REASONING_CHECKPOINT_INTERVAL", v),
                None => std::env::remove_var("DARKMUX_RUNTIME_REASONING_CHECKPOINT_INTERVAL"),
            }
        }
    }


    #[serial_test::serial]
    #[test]
    fn check_max_stall_recoveries_unset_is_pass_and_names_built_in() {
        let prev = std::env::var("DARKMUX_RUNTIME_MAX_STALL_RECOVERIES").ok();
        unsafe { std::env::remove_var("DARKMUX_RUNTIME_MAX_STALL_RECOVERIES") };
        let check = check_max_stall_recoveries();
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.contains("2 recoveries"), "{}", check.message);
        assert!(check.message.contains("built-in"), "{}", check.message);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_RUNTIME_MAX_STALL_RECOVERIES", v),
                None => std::env::remove_var("DARKMUX_RUNTIME_MAX_STALL_RECOVERIES"),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn check_max_stall_recoveries_env_override_names_the_value_and_env() {
        let prev = std::env::var("DARKMUX_RUNTIME_MAX_STALL_RECOVERIES").ok();
        unsafe { std::env::set_var("DARKMUX_RUNTIME_MAX_STALL_RECOVERIES", "4") };
        let check = check_max_stall_recoveries();
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.contains("4 recoveries"), "{}", check.message);
        assert!(check.message.contains("env"), "provenance named: {}", check.message);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_RUNTIME_MAX_STALL_RECOVERIES", v),
                None => std::env::remove_var("DARKMUX_RUNTIME_MAX_STALL_RECOVERIES"),
            }
        }
    }


    /// The IOReport asserts need `DARKMUX_EXPECT_IOREPORT=1`: a hosted runner's VM has none. Why: #2108.
    #[test]
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[serial_test::serial]
    fn check_host_probe_names_the_resolved_sources_and_the_measured_cost() {
        let check = check_host_probe();
        assert_eq!(check.name, "host probe");
        assert_eq!(
            check.status,
            Status::Pass,
            "mach counters are always available on macOS: {}",
            check.message
        );
        assert!(
            check.message.contains("mach"),
            "the operator must be able to tell WHICH sources resolved: {}",
            check.message
        );
        assert!(
            check.message.contains("thermal"),
            "ProcessInfo.thermalState resolves in CI too: {}",
            check.message
        );
        assert!(
            check.message.contains("ms/sample"),
            "the observer's own cost is part of the report: {}",
            check.message
        );
        if std::env::var("DARKMUX_EXPECT_IOREPORT").as_deref() == Ok("1") {
            // A source that silently stops resolving must fail here; a bare name match would also hit the
            // `unavailable:` clause. If this fires, see `host_probe::ioreport::IOREPORT_PATHS`: #2108.
            assert!(
                !check.message.contains("unavailable"),
                "every host source is expected to resolve on Apple Silicon: {}",
                check.message
            );
            for src in ["ioreport", "freq-tables", "ioreg-gpu"] {
                assert!(
                    check.message.contains(src),
                    "`{src}` must be named among the resolved sources: {}",
                    check.message
                );
            }
        }
    }

    // A simulated source is never silent. Why: #2779.
    #[test]
    fn describe_host_probe_warns_loudly_when_the_readings_are_simulated() {
        // Otherwise healthy, so only the simulated branch can make this warn.
        let src = darkmux_crew::host_probe::HostProbeSources {
            simulated: true,
            mach: true,
            ioreport: true,
            freq_tables: true,
            thermal: true,
            ioreg_gpu: true,
            battery: true,
        };
        let warning = darkmux_crew::host_source::Provenance::Scripted {
            path: "/tmp/hot.jsonl".into(),
            frames: 4,
            span_ms: 600_000,
        }
        .warning();
        let check = describe_host_probe(src, 7, warning);
        assert_eq!(
            check.status,
            Status::Warn,
            "a machine reporting `nominal` while it actually cooks is worse than no governor \
             at all — a simulated source must never read as a healthy Pass: {}",
            check.message
        );
        assert!(check.message.contains("SIMULATED"), "{}", check.message);
        assert!(
            check.message.contains("/tmp/hot.jsonl"),
            "the check must NAME the file, or the operator cannot find what is lying to them: {}",
            check.message
        );
        assert!(
            check.hint.as_deref().is_some_and(|h| h.contains("DARKMUX_HOST_SOURCE_SCRIPT")),
            "and the hint must name the knob that turns it off: {:?}",
            check.hint
        );
        assert!(
            check.message.contains("thermal(scenario)") && check.message.contains("battery(scenario)"),
            "the source list must mark WHICH sources are scripted — on a host with no thermal \
             sensor and no battery, an unqualified `thermal + battery` in this line is a \
             claim about the HARDWARE that is simply false: {}",
            check.message
        );
        assert!(
            !check.message.contains("mach(scenario)"),
            "and must mark only the two the facade actually supplies — CPU, memory, GPU and \
             power still come from the real probe: {}",
            check.message
        );
    }

    #[test]
    fn describe_host_probe_reports_a_scenario_that_could_not_be_loaded() {
        // Real readings are in use, which an operator expecting a scenario must be told: #2779.
        let src = darkmux_crew::host_probe::HostProbeSources {
            simulated: false,
            mach: true,
            ioreport: true,
            freq_tables: true,
            thermal: true,
            ioreg_gpu: true,
            battery: true,
        };
        let warning = darkmux_crew::host_source::Provenance::ScriptedUnavailable {
            path: "/nope.jsonl".into(),
            error: "No such file or directory (os error 2)".into(),
        }
        .warning();
        let check = describe_host_probe(src, 7, warning);
        assert_eq!(check.status, Status::Warn);
        assert!(check.message.contains("/nope.jsonl"), "{}", check.message);
        assert!(
            check.message.contains("REAL hardware"),
            "it must say which way the fallback went: {}",
            check.message
        );
    }

    #[test]
    fn describe_host_probe_names_a_missing_ioreport_rather_than_hiding_it() {
        let src = darkmux_crew::host_probe::HostProbeSources { simulated: false,
            mach: true,
            ioreport: false,
            freq_tables: false,
            thermal: true,
            ioreg_gpu: true,
            battery: true,
        };
        let check = describe_host_probe(src, 3, None);
        assert_eq!(
            check.status,
            Status::Pass,
            "a host without IOReport still reports cpu/mem/gpu"
        );
        assert!(
            check.message.contains("unavailable: ioreport, freq-tables"),
            "the operator must be able to tell 'this Mac has no IOReport' from 'darkmux forgot \
             to read it': {}",
            check.message
        );
        assert!(check.message.contains("mach"), "{}", check.message);
        assert!(check.hint.is_some(), "a missing source comes with an explanation");
    }

    #[test]
    fn describe_host_probe_names_a_desktops_absent_battery_without_calling_it_a_fault() {
        // No battery is a property of the host, not a gap: named, never a downgrade. Why: #2705.
        let src = darkmux_crew::host_probe::HostProbeSources { simulated: false,
            mach: true,
            ioreport: true,
            freq_tables: true,
            thermal: true,
            ioreg_gpu: true,
            battery: false,
        };
        let check = describe_host_probe(src, 7, None);
        assert_eq!(check.status, Status::Pass, "a desktop is healthy: {}", check.message);
        assert!(
            check.message.contains("unavailable: battery"),
            "the absence must be named, not silently omitted: {}",
            check.message
        );
    }

    #[test]
    fn describe_host_probe_warns_when_nothing_resolved() {
        let check = describe_host_probe(darkmux_crew::host_probe::HostProbeSources::default(), 0, None);
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.message.contains("no host sources resolved"), "{}", check.message);
    }

    #[test]
    fn describe_host_probe_warns_when_mach_itself_is_missing() {
        // Without tick counters there is no CPU figure.
        let src = darkmux_crew::host_probe::HostProbeSources { simulated: false,
            mach: false,
            ioreport: true,
            freq_tables: true,
            thermal: true,
            ioreg_gpu: true,
            battery: true,
        };
        let check = describe_host_probe(src, 4, None);
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.message.contains("unavailable: mach"), "{}", check.message);
    }

    #[test]
    fn describe_host_probe_omits_the_unavailable_clause_when_all_resolved() {
        let src = darkmux_crew::host_probe::HostProbeSources { simulated: false,
            mach: true,
            ioreport: true,
            freq_tables: true,
            thermal: true,
            ioreg_gpu: true,
            battery: true,
        };
        let check = describe_host_probe(src, 9, None);
        assert_eq!(check.status, Status::Pass);
        assert!(!check.message.contains("unavailable"), "{}", check.message);
        assert!(check.message.contains("9ms/sample"), "{}", check.message);
        assert!(check.hint.is_none(), "nothing missing ⇒ nothing to explain");
    }


    #[serial_test::serial]
    #[test]
    fn check_host_sampler_interval_default_is_pass_and_names_5000ms() {
        let prev = std::env::var("DARKMUX_HOST_SAMPLER_INTERVAL_MS").ok();
        unsafe { std::env::remove_var("DARKMUX_HOST_SAMPLER_INTERVAL_MS") };
        let check = check_host_sampler_interval();
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.contains("5000ms"), "{}", check.message);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOST_SAMPLER_INTERVAL_MS", v),
                None => std::env::remove_var("DARKMUX_HOST_SAMPLER_INTERVAL_MS"),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn check_host_sampler_interval_zero_is_pass_and_says_disabled() {
        let prev = std::env::var("DARKMUX_HOST_SAMPLER_INTERVAL_MS").ok();
        unsafe { std::env::set_var("DARKMUX_HOST_SAMPLER_INTERVAL_MS", "0") };
        let check = check_host_sampler_interval();
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.contains("disabled"), "{}", check.message);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOST_SAMPLER_INTERVAL_MS", v),
                None => std::env::remove_var("DARKMUX_HOST_SAMPLER_INTERVAL_MS"),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn check_host_sampler_interval_env_override_names_provenance() {
        let prev = std::env::var("DARKMUX_HOST_SAMPLER_INTERVAL_MS").ok();
        unsafe { std::env::set_var("DARKMUX_HOST_SAMPLER_INTERVAL_MS", "2000") };
        let check = check_host_sampler_interval();
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.contains("2000ms"), "{}", check.message);
        assert!(check.message.contains("env"), "provenance named: {}", check.message);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOST_SAMPLER_INTERVAL_MS", v),
                None => std::env::remove_var("DARKMUX_HOST_SAMPLER_INTERVAL_MS"),
            }
        }
    }


    fn step_command_timeout_check_with(env: Option<&str>) -> Check {
        let k = "DARKMUX_STEP_COMMAND_TIMEOUT_SECONDS";
        let prev = std::env::var(k).ok();
        unsafe {
            match env {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
        let check = check_step_command_timeout();
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
        check
    }

    #[serial_test::serial]
    #[test]
    fn check_step_command_timeout_default_is_pass_and_names_600s() {
        let check = step_command_timeout_check_with(None);
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.contains("600s"), "{}", check.message);
        assert!(check.message.contains("default"), "provenance named: {}", check.message);
    }

    #[serial_test::serial]
    #[test]
    fn check_step_command_timeout_env_override_names_the_value_and_its_provenance() {
        let check = step_command_timeout_check_with(Some("30"));
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.contains("30s"), "{}", check.message);
        assert!(check.message.contains("env"), "provenance named: {}", check.message);
    }

    /// `0` is unbounded. Why: #2310.
    #[serial_test::serial]
    #[test]
    fn check_step_command_timeout_zero_is_pass_and_says_unbounded() {
        let check = step_command_timeout_check_with(Some("0"));
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.contains("unbounded"), "{}", check.message);
        assert!(!check.message.contains("killed at this bound"), "the old reading must be gone: {}", check.message);
    }


    fn with_inactivity_env<T>(inactivity: Option<&str>, other: Option<(&str, &str)>, f: impl FnOnce() -> T) -> T {
        let k = "DARKMUX_INACTIVITY_TIMEOUT_SECONDS";
        let prev = std::env::var(k).ok();
        let prev_other = other.map(|(name, _)| (name, std::env::var(name).ok()));
        unsafe {
            match inactivity {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
            if let Some((name, v)) = other {
                std::env::set_var(name, v);
            }
        }
        let out = f();
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
            if let Some((name, prev)) = prev_other {
                match prev {
                    Some(v) => std::env::set_var(name, v),
                    None => std::env::remove_var(name),
                }
            }
        }
        out
    }

    #[serial_test::serial]
    #[test]
    fn check_inactivity_timeout_zero_is_pass_and_says_unbounded() {
        let check = with_inactivity_env(Some("0"), None, check_inactivity_timeout);
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.contains("unbounded") && check.message.contains("env"), "{}", check.message);
    }

    #[serial_test::serial]
    #[test]
    fn check_inactivity_timeout_names_the_value_and_its_provenance() {
        let default = with_inactivity_env(None, None, check_inactivity_timeout);
        assert!(default.message.contains("600s") && default.message.contains("default"), "{}", default.message);
        let env = with_inactivity_env(Some("45"), None, check_inactivity_timeout);
        assert!(env.message.contains("45s") && env.message.contains("env"), "{}", env.message);
    }

    #[serial_test::serial]
    #[test]
    fn check_turn_delay_does_not_warn_against_an_unbounded_inactivity_timeout() {
        let check = with_inactivity_env(Some("0"), Some(("DARKMUX_TURN_DELAY_MS", "3000")), check_turn_delay);
        unsafe { std::env::remove_var("DARKMUX_TURN_DELAY_MS") };
        assert_eq!(check.status, Status::Pass, "{}", check.message);
    }

    #[serial_test::serial]
    #[test]
    fn check_generation_checkpoint_interval_does_not_warn_against_an_unbounded_inactivity_timeout() {
        let check = with_inactivity_env(
            Some("0"),
            Some(("DARKMUX_RUNTIME_GENERATION_CHECKPOINT_INTERVAL", "6000")),
            check_generation_checkpoint_interval,
        );
        unsafe { std::env::remove_var("DARKMUX_RUNTIME_GENERATION_CHECKPOINT_INTERVAL") };
        assert_ne!(check.status, Status::Warn, "{}", check.message);
    }

    /// The value shown came from a lower tier, so the row names that one. Why: #3726.
    #[serial_test::serial]
    #[test]
    fn an_env_value_that_does_not_read_is_not_credited_as_the_source() {
        let cfg = serde_json::json!({"schema_version": "1.21", "runtime": {"step_command_timeout_seconds": 45, "dispatch_free_concurrency": 3}});
        let _guard = darkmux_types::config_access::set_config_for_test(serde_json::from_value(cfg).unwrap());
        let step = step_command_timeout_check_with(Some("10m")).message;
        assert!(step.starts_with("45s (from config.json)"), "{step}");
        let free = dispatch_free_concurrency_check_with(Some("many")).message;
        assert!(free.starts_with("3 (from config.json)"), "{free}");
    }

    #[serial_test::serial]
    #[test]
    fn check_step_command_timeout_reads_config_json_when_env_is_unset() {
        let cfg = serde_json::json!({"schema_version": "1.21", "runtime": {"step_command_timeout_seconds": 45}});
        let _guard = darkmux_types::config_access::set_config_for_test(serde_json::from_value(cfg).unwrap());
        let check = step_command_timeout_check_with(None);
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.contains("from config.json"), "provenance named: {}", check.message);
        assert!(!check.message.contains("env"), "the env tier is absent here: {}", check.message);
    }


    fn live_channel_check_with(env: Option<&str>) -> Check {
        let k = "DARKMUX_LIVE_SAMPLE_MS";
        let prev = std::env::var(k).ok();
        unsafe {
            match env {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
        let check = check_live_channel();
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
        check
    }

    #[serial_test::serial]
    #[test]
    fn check_live_channel_names_the_cadence_the_clamp_and_off() {
        let d = live_channel_check_with(None);
        assert_eq!(d.status, Status::Pass, "{}", d.message);
        assert!(d.message.starts_with("250 ms (default)"), "{}", d.message);
        assert!(d.message.contains("never written to the flow log"), "{}", d.message);
        let e = live_channel_check_with(Some("500"));
        assert!(e.message.starts_with("500 ms (from DARKMUX_LIVE_SAMPLE_MS env)"), "{}", e.message);
        let clamped = live_channel_check_with(Some("20"));
        assert_eq!(clamped.status, Status::Warn, "a clamp is reported, never silent");
        assert!(clamped.message.contains("Configured 20 ms was clamped to 100 ms"), "{}", clamped.message);
        assert!(clamped.hint.as_deref().unwrap_or("").contains("runtime.live_sample_ms"));
        let off = live_channel_check_with(Some("0"));
        assert_eq!(off.status, Status::Pass);
        assert!(off.message.starts_with("off (from DARKMUX_LIVE_SAMPLE_MS env)"), "{}", off.message);
    }

    #[test]
    fn classify_live_channel_names_stale_mismatch_and_loss() {
        use darkmux_flow::live::{socket_fingerprint, SocketState};
        use darkmux_types::config_access::{LiveCadence, Source};
        let c = LiveCadence { configured_ms: 250, effective_ms: 250, source: Source::BuiltIn };
        let sock = std::path::Path::new("/h/run/live-8765.sock");
        let ours = DaemonLiveSocket { socket_id: socket_fingerprint(sock), socket_port: 8765, bound: true };
        let ok = classify_live_channel(c, Some(sock), Some(SocketState::Listening), Some(&ours), 8765, &[19491]);
        assert_eq!(ok.status, Status::Pass, "{}", ok.message);
        assert!(ok.message.contains("a daemon is receiving"));
        let stale = classify_live_channel(c, Some(sock), Some(SocketState::Stale), None, 8765, &[]);
        assert_eq!(stale.status, Status::Warn);
        assert!(stale.message.contains("killed without removing its socket"), "{}", stale.message);
        // The daemon runs with `--port 19491`; it is found by listing the home's sockets: #2928.
        let port = classify_live_channel(c, Some(sock), Some(SocketState::Absent), None, 8765, &[19491]);
        assert_eq!(port.status, Status::Warn);
        assert!(port.message.contains("port 19491") && port.message.contains("port 8765"), "{}", port.message);
        assert!(port.hint.as_deref().unwrap_or("").contains("serve.port 19491"), "{:?}", port.hint);
        // A daemon on the configured port answering for a different home.
        let other_home = DaemonLiveSocket { socket_id: socket_fingerprint(std::path::Path::new("/other/run/live-8765.sock")), socket_port: 8765, bound: true };
        let mm = classify_live_channel(c, Some(sock), Some(SocketState::Absent), Some(&other_home), 8765, &[]);
        assert_eq!(mm.status, Status::Warn);
        assert!(mm.message.contains("DARKMUX_HOME"), "{}", mm.message);
        let lost = DaemonLiveSocket { bound: false, ..ours.clone() };
        let l = classify_live_channel(c, Some(sock), Some(SocketState::Listening), Some(&lost), 8765, &[]);
        assert!(l.message.contains("lost its socket"), "{}", l.message);
        let none = classify_live_channel(c, None, None, None, 8765, &[]);
        assert!(none.message.contains("no private socket path"), "{}", none.message);
        assert_eq!(
            parse_daemon_live_socket(r#"{"live":{"ingest":{"socket_id":"ab","socket_port":8765,"bound":true}}}"#),
            Some(DaemonLiveSocket { socket_id: "ab".into(), socket_port: 8765, bound: true })
        );
        assert_eq!(parse_daemon_live_socket(r#"{"live":{"ingest":null}}"#), None, "an older daemon says nothing");
    }


    fn dispatch_free_concurrency_check_with(env: Option<&str>) -> Check {
        let k = "DARKMUX_DISPATCH_FREE_CONCURRENCY";
        let prev = std::env::var(k).ok();
        unsafe {
            match env {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
        let check = check_dispatch_free_concurrency();
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
        check
    }

    #[serial_test::serial]
    #[test]
    fn check_dispatch_free_concurrency_default_is_pass_and_names_8() {
        let check = dispatch_free_concurrency_check_with(None);
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.contains('8'), "{}", check.message);
        assert!(check.message.contains("default"), "provenance named: {}", check.message);
        assert!(
            check.message.contains("limits.concurrent_calls"),
            "the message must say WHICH cap does not govern these steps — that confusion IS \
             the #2394 bug: {}",
            check.message
        );
    }

    #[serial_test::serial]
    #[test]
    fn check_dispatch_free_concurrency_env_override_names_the_value_and_its_provenance() {
        let check = dispatch_free_concurrency_check_with(Some("3"));
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.contains('3'), "{}", check.message);
        assert!(check.message.contains("env"), "provenance named: {}", check.message);
    }

    #[serial_test::serial]
    #[test]
    fn check_dispatch_free_concurrency_reads_config_json_when_env_is_unset() {
        let cfg = serde_json::json!({"schema_version": "1.21", "runtime": {"dispatch_free_concurrency": 3}});
        let _guard = darkmux_types::config_access::set_config_for_test(serde_json::from_value(cfg).unwrap());
        let check = dispatch_free_concurrency_check_with(None);
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.contains("from config.json"), "provenance named: {}", check.message);
        assert!(!check.message.contains("env"), "the env tier is absent here: {}", check.message);
    }


    /// A pure config read: it must answer with no daemon running. Why: #2765.
    #[serial_test::serial]
    #[test]
    fn check_serve_address_names_the_resolved_address_and_its_provenance() {
        let prev = std::env::var("DARKMUX_SERVE_PORT").ok();
        unsafe { std::env::remove_var("DARKMUX_SERVE_PORT") };
        let check = check_serve_address();
        assert_eq!(check.status, Status::Pass);
        assert!(check.message.contains("127.0.0.1:8765"), "{}", check.message);
        assert!(check.message.contains("port default"), "{}", check.message);

        unsafe { std::env::set_var("DARKMUX_SERVE_PORT", "8799") };
        let check = check_serve_address();
        assert!(
            check.message.contains("127.0.0.1:8799"),
            "must report the RESOLVED port, not the built-in: {}",
            check.message
        );
        assert!(
            check.message.contains("DARKMUX_SERVE_PORT"),
            "must name the tier that won, so the operator never wonders \
             where the value came from: {}",
            check.message
        );

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_SERVE_PORT", v),
                None => std::env::remove_var("DARKMUX_SERVE_PORT"),
            }
        }
    }

    /// The row prints the address its label describes. Why: #2782.
    #[serial_test::serial]
    #[test]
    fn check_serve_address_prints_the_bind_it_names_and_the_probe_address_too() {
        let prev_bind = std::env::var("DARKMUX_SERVE_BIND").ok();
        let prev_port = std::env::var("DARKMUX_SERVE_PORT").ok();
        unsafe {
            std::env::set_var("DARKMUX_SERVE_BIND", "0.0.0.0");
            std::env::remove_var("DARKMUX_SERVE_PORT");
        }

        let check = check_serve_address();
        assert!(
            check.message.contains("0.0.0.0:8765"),
            "the row names DARKMUX_SERVE_BIND as the source, so the value from \
             it has to be what is printed: {}",
            check.message
        );
        assert!(
            check.message.contains("DARKMUX_SERVE_BIND"),
            "provenance still named: {}",
            check.message
        );
        assert!(
            check.message.contains("clients on this machine probe 127.0.0.1:8765"),
            "a wildcard bind is not a destination — the probe address is real \
             and wanted, it just is not the listen address: {}",
            check.message
        );

        // A specific bind has one address, so no second copy of it.
        unsafe { std::env::set_var("DARKMUX_SERVE_BIND", "127.0.0.1") };
        let check = check_serve_address();
        assert!(
            !check.message.contains("clients on this machine probe"),
            "listen == probe, so there is nothing to disambiguate: {}",
            check.message
        );

        unsafe {
            match prev_bind {
                Some(v) => std::env::set_var("DARKMUX_SERVE_BIND", v),
                None => std::env::remove_var("DARKMUX_SERVE_BIND"),
            }
            match prev_port {
                Some(v) => std::env::set_var("DARKMUX_SERVE_PORT", v),
                None => std::env::remove_var("DARKMUX_SERVE_PORT"),
            }
        }
    }

    /// Why: #2765.
    #[serial_test::serial]
    #[test]
    fn check_daemon_reachable_probes_the_configured_port() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let prev = std::env::var("DARKMUX_SERVE_PORT").ok();
        unsafe { std::env::set_var("DARKMUX_SERVE_PORT", port.to_string()) };

        let check = check_daemon_reachable();
        // Nothing speaks HTTP there; the address in the message shows where the probe went.
        assert!(
            check.message.contains(&format!("127.0.0.1:{port}")),
            "the probe must target the resolved address: {}",
            check.message
        );
        assert!(
            !check.message.contains("127.0.0.1:8765"),
            "the built-in literal must not appear when the config names \
             another port: {}",
            check.message
        );

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_SERVE_PORT", v),
                None => std::env::remove_var("DARKMUX_SERVE_PORT"),
            }
        }
    }

    #[test]
    fn a_host_default_enum_row_says_it_is_this_machines() {
        // The default is the platform's own answer, so the row says so: #3112.
        let s = darkmux_types::config_enum::setting("runtime.sandbox").unwrap();
        let row = enum_setting_pass_row(s);
        assert!(row.message.contains("(this machine's default)"), "{}", row.message);
        let fixed = darkmux_types::config_enum::setting("fleet.mode").unwrap();
        assert!(enum_setting_pass_row(fixed).message.contains("(default)"));
    }

    #[test]
    fn the_daemon_docker_row_follows_the_daemons_own_sandbox() {
        // The daemon's sandboxes decide; this shell's only when the daemon reports none: #3112.
        use darkmux_sandbox::BackendKind;
        let gate = |own: Option<&str>, configured: Option<&str>, cli| daemon_docker_gate(&DaemonSandbox { own: own.map(String::from), configured: configured.map(String::from) }, &cli);
        assert!(gate(Some("seatbelt"), Some("seatbelt"), Ok(BackendKind::Docker)).unwrap().contains("daemon's sandbox is `seatbelt`"));
        assert_eq!(gate(Some("docker"), Some("docker"), Ok(BackendKind::Seatbelt)), None, "the daemon needs docker");
        assert_eq!(gate(Some("seatbelt"), Some("docker"), Ok(BackendKind::Seatbelt)), None, "a process it starts now needs docker");
        assert!(gate(None, None, Ok(BackendKind::Seatbelt)).unwrap().contains("Docker is not needed"));
        assert_eq!(gate(None, None, Ok(BackendKind::Docker)), None);
    }

    /// Why: #3112.
    #[test]
    fn a_daemon_running_a_different_sandbox_than_configured_is_named() {
        let row = |own: Option<&str>, configured: Option<&str>| {
            daemon_sandbox_row(&DaemonSandbox { own: own.map(String::from), configured: configured.map(String::from) })
        };
        let differs = row(Some("docker"), Some("seatbelt"));
        assert_eq!(differs.status, Status::Warn);
        assert!(differs.message.contains("`docker`") && differs.message.contains("`seatbelt`"), "{}", differs.message);
        assert!(differs.hint.as_deref().unwrap_or("").contains("restart"), "{:?}", differs.hint);
        assert_eq!(row(Some("seatbelt"), Some("seatbelt")).status, Status::Pass);
        assert_eq!(row(None, None).status, Status::Pass);
    }

    /// Why: #3561.
    #[test]
    fn the_whole_doctor_names_a_musl_machines_c_library() {
        use darkmux_sandbox::BackendKind;
        let musl = darkmux_platform::FakePlatform {
            c_library: Some(darkmux_platform::CLibrary::Musl),
            node_release_platform: None,
            ..Default::default()
        };
        let r = with_isolated_darkmux_home(|| run_on((Ok(BackendKind::Landlock), darkmux_types::config_access::Source::Config), &musl));
        let row = r.checks.iter().find(|c| c.name == "managed node").expect("a managed node row");
        assert_eq!(row.status, Status::Warn, "{}", row.message);
        assert!(row.message.contains("C library (musl"), "{}", row.message);
    }

    /// Why: #3782.
    #[test]
    #[serial_test::serial]
    fn the_whole_doctor_says_a_preview_runs_in_the_sandbox_it_was_given() {
        darkmux_types::run_in_own_process!();
        unsafe { std::env::set_var("DARKMUX_CLIENTS_PREVIEW_ENABLED", "true") };
        for kind in [darkmux_sandbox::BackendKind::Landlock, darkmux_sandbox::BackendKind::Seatbelt] {
            let r = with_isolated_darkmux_home(|| run_with((Ok(kind), darkmux_types::config_access::Source::Config)));
            let row = r.checks.iter().find(|c| c.name == "clients.preview.enabled").unwrap();
            assert!(row.message.ends_with(&format!("in {}", darkmux_sandbox::placed_in(kind))), "{}", row.message);
        }
    }

    /// Why: #3112.
    #[test]
    fn the_whole_doctor_under_seatbelt_asks_nothing_of_docker() {
        use darkmux_sandbox::BackendKind;
        let r = with_isolated_darkmux_home(|| run_with((Ok(BackendKind::Seatbelt), darkmux_types::config_access::Source::Config)));
        let row = |name: &str| r.checks.iter().find(|c| c.name == name).unwrap_or_else(|| panic!("no `{name}` row")).clone();
        let sandbox = row("sandbox");
        assert_eq!(sandbox.status, Status::Pass);
        assert!(sandbox.message.contains("`seatbelt`"), "{}", sandbox.message);
        // The runtime a darkmux started now would run, here this test binary: #3112.
        let this = std::env::current_exe().unwrap().canonicalize().unwrap();
        assert!(
            sandbox.message.contains(&format!("a darkmux started now runs its runtime as `{} runtime`", this.display())),
            "{}",
            sandbox.message
        );
        for name in ["docker runtime", "daemon docker", RUNTIME_IMAGE_CHECK_NAME, RUNTIME_BINARY_CACHE_CHECK_NAME, "container user"] {
            let c = row(name);
            assert!(c.message.contains("Docker is not needed"), "`{name}`: {}", c.message);
        }
        assert!(row("lab tests").message.contains("the `seatbelt` sandbox"), "{}", row("lab tests").message);
    }

    #[test]
    fn a_daemon_whose_sandbox_is_not_docker_needs_no_docker() {
        assert_eq!(daemon_sandbox_other_than_docker(r#"{"docker_on_path":null,"sandbox":"seatbelt"}"#), Some("seatbelt".into()));
        assert_eq!(daemon_sandbox_other_than_docker(r#"{"docker_on_path":true,"sandbox":"docker"}"#), None);
        assert_eq!(daemon_sandbox_other_than_docker(r#"{"docker_on_path":true}"#), None);
        assert_eq!(daemon_sandbox_other_than_docker("not json"), None);
    }

    #[test]
    fn parse_daemon_docker_reads_the_health_field() {
        let on = r#""fleet_listener":"listening on 100.64.0.2:8766""#;
        assert_eq!(parse_daemon_docker(&format!(r#"{{"docker_on_path":true,{on}}}"#)), (Some(true), true));
        assert_eq!(
            parse_daemon_docker(r#"{"docker_on_path":false,"fleet_listener":"off (fleet.listener.enabled is false)"}"#),
            (Some(false), false)
        );
        assert_eq!(parse_daemon_docker(r#"{"build":"5.9.1","docker_on_path":null}"#), (None, false));
        assert_eq!(parse_daemon_docker(r#"{"build":"5.9.1"}"#), (None, false));
        assert_eq!(parse_daemon_docker("not json"), (None, false));
        // "not started" is terminal; "waiting" retries until it binds: #3425.
        assert_eq!(parse_daemon_docker(r#"{"docker_on_path":false,"fleet_listener":"not started: no fleet token"}"#), (Some(false), false));
        assert_eq!(parse_daemon_docker(r#"{"docker_on_path":false,"fleet_listener":"waiting for the tailscale network to answer"}"#), (Some(false), true));
        assert_eq!(parse_daemon_docker(r#"{"docker_on_path":false,"fleet_listener":"starting"}"#), (Some(false), true));
    }

    /// Why: #3423.
    #[test]
    fn a_daemon_that_cannot_find_docker_fails_when_its_listener_runs_dispatches() {
        let c = classify_daemon_docker(Some(false), true, true, false);
        assert!(matches!(c.status, Status::Fail), "{c:?}");
        assert!(c.message.contains("cannot find `docker`") && c.message.contains("(this shell can)"), "{}", c.message);
        assert!(c.hint.as_deref().unwrap_or("").contains("brew services restart darkmux"), "{c:?}");
        let ok = classify_daemon_docker(Some(true), true, true, false);
        assert!(matches!(ok.status, Status::Pass) && !ok.message.contains("not applicable"), "{ok:?}");
        // The `docker runtime` row reports no docker at all, so there is nothing to add.
        for (d, sh) in [(None, true), (None, false), (Some(false), false)] {
            let n = classify_daemon_docker(d, sh, true, false);
            assert!(n.message.contains("not applicable"), "{d:?}/{sh}: {n:?}");
        }
    }

    /// With no listener, docker only does orphaned-container cleanup. Why: #3425.
    #[test]
    fn a_daemon_without_docker_only_warns_when_its_listener_is_off() {
        let c = classify_daemon_docker(Some(false), true, false, false);
        assert!(matches!(c.status, Status::Warn), "{c:?}");
        assert!(c.message.contains("orphaned"), "{}", c.message);
        assert!(!c.message.contains("every dispatch"), "{}", c.message);
    }

    /// There doctor is the daemon's child, so its shell is the daemon's. Why: #3425.
    #[test]
    fn in_the_viewer_panel_the_row_reports_the_daemon_without_comparing_shells() {
        let c = classify_daemon_docker(Some(false), false, true, true);
        assert!(matches!(c.status, Status::Fail), "{c:?}");
        assert!(!c.message.contains("this shell") && !c.message.contains("not applicable"), "{}", c.message);
        assert!(c.hint.as_deref().unwrap_or("").contains("command -v docker"), "{c:?}");
    }

    /// Why: #3425, #2782.
    #[serial_test::serial]
    #[test]
    fn check_daemon_docker_asks_the_configured_port_and_reads_the_shell_path() {
        let body = r#"{"build":"0.0.0","docker_on_path":false,"fleet_listener":"listening on 100.64.0.2:8766"}"#;
        let off_body = r#"{"build":"0.0.0","docker_on_path":false,"fleet_listener":"off (fleet.listener.enabled is false)"}"#;
        let with_docker = tempfile::TempDir::new().unwrap();
        let tool = with_docker.path().join("docker");
        std::fs::write(&tool, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let without = tempfile::TempDir::new().unwrap();
        let (prev_port, prev_path, prev_panel) =
            (env::var("DARKMUX_SERVE_PORT").ok(), env::var_os("PATH"), env::var_os("DARKMUX_PANEL"));
        let run_with = |body: &'static str, path: &std::path::Path, panel: bool| {
            let (port, server) = serve_health_once(body);
            unsafe {
                env::set_var("DARKMUX_SERVE_PORT", port.to_string());
                env::set_var("PATH", path);
                if panel {
                    env::set_var("DARKMUX_PANEL", "doctor");
                } else {
                    env::remove_var("DARKMUX_PANEL");
                }
            }
            let c = check_daemon_docker(&Ok(darkmux_sandbox::BackendKind::Docker));
            let _ = server.join();
            c
        };
        let fails = run_with(body, with_docker.path(), false);
        let quiet = run_with(body, without.path(), false);
        let warns = run_with(off_body, with_docker.path(), false);
        // In the panel, doctor's `PATH` is the daemon's.
        let in_panel = run_with(body, without.path(), true);
        unsafe {
            match prev_port {
                Some(v) => env::set_var("DARKMUX_SERVE_PORT", v),
                None => env::remove_var("DARKMUX_SERVE_PORT"),
            }
            match prev_path {
                Some(v) => env::set_var("PATH", v),
                None => env::remove_var("PATH"),
            }
            if let Some(v) = prev_panel {
                env::set_var("DARKMUX_PANEL", v);
            }
        }
        assert!(matches!(fails.status, Status::Fail), "{fails:?}");
        assert!(quiet.message.contains("neither this shell"), "{quiet:?}");
        assert!(matches!(warns.status, Status::Warn), "{warns:?}");
        assert!(matches!(in_panel.status, Status::Fail) && !in_panel.message.contains("not applicable"), "{in_panel:?}");
    }

    /// Deadlined, so a probe that goes elsewhere fails fast instead of hanging.
    fn serve_health_once(body: &'static str) -> (u16, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).ok();
                        stream.set_read_timeout(Some(std::time::Duration::from_secs(2))).ok();
                        let mut scratch = [0u8; 1024];
                        let _ = std::io::Read::read(&mut stream, &mut scratch);
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                        return;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if std::time::Instant::now() >= deadline {
                            return;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(_) => return,
                }
            }
        });
        (port, server)
    }

    /// The fake answers with a sentinel version, so neither an absent daemon nor the operator's own
    /// on the default port can pass. Why: #2782.
    #[serial_test::serial]
    #[test]
    fn check_daemon_freshness_probes_the_configured_port() {
        const SENTINEL: &str = "0.0.0-freshness-port-probe";
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // Deadlined: a probe that goes elsewhere must fail here, not hang in `accept`.
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).ok();
                        stream
                            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                            .ok();
                        // Read the request, then answer and close: the client reads to the end.
                        let mut scratch = [0u8; 1024];
                        let _ = std::io::Read::read(&mut stream, &mut scratch);
                        let body = format!("{{\"darkmux_version\":\"0.0.0\",\"build\":\"{SENTINEL}\"}}");
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                        return;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if std::time::Instant::now() >= deadline {
                            return;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(_) => return,
                }
            }
        });

        let prev = std::env::var("DARKMUX_SERVE_PORT").ok();
        unsafe { std::env::set_var("DARKMUX_SERVE_PORT", port.to_string()) };
        let check = check_daemon_freshness();
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_SERVE_PORT", v),
                None => std::env::remove_var("DARKMUX_SERVE_PORT"),
            }
        }
        let _ = server.join();

        assert_eq!(
            check.status,
            Status::Warn,
            "a daemon with a different build answered on the CONFIGURED port, so \
             the check must have reached it: {check:?}"
        );
        assert!(
            check.message.contains(SENTINEL),
            "the verdict must be about the daemon on the configured port, not \
             whatever holds the built-in literal: {}",
            check.message
        );
    }


    #[serial_test::serial]
    #[test]
    fn check_liveness_retention_reports_default_window_and_zero_files() {
        with_isolated_liveness_dir(|| {
            let check = check_liveness_retention();
            assert_eq!(check.status, Status::Pass, "{}", check.message);
            assert!(check.message.contains("0 heartbeat file"), "{}", check.message);
            assert!(check.message.contains("168h"), "{}", check.message);
            assert!(check.message.contains("(default)"), "{}", check.message);
        });
    }

    #[serial_test::serial]
    #[test]
    fn check_liveness_retention_counts_only_pid_named_log_files() {
        with_isolated_liveness_dir(|| {
            let dir = darkmux_types::config_access::liveness_dir();
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("123.log"), "hi").unwrap();
            std::fs::write(dir.join("456.log"), "hi").unwrap();
            // Neither counted: not a pid name, and not a `.log` file.
            std::fs::write(dir.join("not-a-pid.log"), "hi").unwrap();
            std::fs::write(dir.join("host-sampler.lock"), "{}").unwrap();
            let check = check_liveness_retention();
            assert!(check.message.contains("2 heartbeat file"), "{}", check.message);
        });
    }

    #[serial_test::serial]
    #[test]
    fn check_liveness_retention_env_override_shows_in_provenance() {
        with_isolated_liveness_dir(|| {
            let k = "DARKMUX_LIVENESS_RETENTION_HOURS";
            let prev = std::env::var(k).ok();
            unsafe { std::env::set_var(k, "24") };
            let check = check_liveness_retention();
            assert!(check.message.contains("24h"), "{}", check.message);
            assert!(check.message.contains("DARKMUX_LIVENESS_RETENTION_HOURS env"), "{}", check.message);
            unsafe {
                match prev {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        });
    }

    #[serial_test::serial]
    #[test]
    fn check_liveness_retention_survives_a_wrong_typed_sibling_field() {
        // A mistyped unrelated field must not hide `liveness_retention_hours`. Why: #2653.
        with_isolated_liveness_dir(|| {
            let home = std::env::var("DARKMUX_HOME").expect("set by with_isolated_liveness_dir");
            std::fs::write(
                std::path::Path::new(&home).join("config.json"),
                r#"{"runtime":{"liveness_retention_hours":1,"max_turns":"oops"}}"#,
            )
            .unwrap();

            // The strict-typed struct drops the field, so this does exercise the drift.
            let strict =
                darkmux_types::config::DarkmuxConfig::load_from(&std::path::PathBuf::from(&home).join("config.json"));
            assert!(
                strict.runtime.is_none(),
                "sanity: the wrong-typed sibling field must fail the WHOLE strict parse"
            );

            let check = check_liveness_retention();
            assert!(check.message.contains("1h"), "{}", check.message);
            assert!(check.message.contains("from config.json"), "{}", check.message);
            assert!(!check.message.contains("(default)"), "{}", check.message);
        });
    }

    #[serial_test::serial]
    #[test]
    fn check_liveness_retention_zero_hours_warns_instead_of_silently_wiping() {
        // `0` disables pruning, so the directory grows unbounded and doctor warns. Why: #2653.
        with_isolated_liveness_dir(|| {
            let k = "DARKMUX_LIVENESS_RETENTION_HOURS";
            let prev = std::env::var(k).ok();
            unsafe { std::env::set_var(k, "0") };
            let check = check_liveness_retention();
            unsafe {
                match prev {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
            assert_eq!(check.status, Status::Warn, "{}", check.message);
            assert!(check.message.contains("0h"), "{}", check.message);
            assert!(
                check.hint.as_deref().is_some_and(|h| h.contains("disables")),
                "{:?}",
                check.hint
            );
        });
    }


    fn with_isolated_liveness_dir(f: impl FnOnce()) {
        let tmp = tempfile::tempdir().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe { std::env::set_var("DARKMUX_HOME", tmp.path()) };
        f();
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn check_host_sampler_no_lock_file_is_pass() {
        with_isolated_liveness_dir(|| {
            let check = check_host_sampler();
            assert_eq!(check.status, Status::Pass, "{}", check.message);
            assert!(check.message.contains("no sampler active"), "{}", check.message);
        });
    }

    #[serial_test::serial]
    #[test]
    fn check_host_sampler_fresh_lock_is_pass_and_names_pid_owner_interval() {
        with_isolated_liveness_dir(|| {
            let guard = darkmux_crew::host_sampler_lock::try_acquire("daemon", 5000)
                .expect("nothing else holds the lock");
            let check = check_host_sampler();
            assert_eq!(check.status, Status::Pass, "{}", check.message);
            assert!(check.message.contains(&std::process::id().to_string()), "{}", check.message);
            assert!(check.message.contains("daemon"), "{}", check.message);
            assert!(check.message.contains("5000ms"), "{}", check.message);
            drop(guard);
        });
    }

    #[serial_test::serial]
    #[test]
    fn check_host_sampler_stale_heartbeat_is_warn() {
        with_isolated_liveness_dir(|| {
            // Our own live pid, so only the stale heartbeat can decide.
            darkmux_crew::host_sampler_lock::write_lock_state_for_test(
                &darkmux_crew::host_sampler_lock::LockState {
                    pid: std::process::id(),
                    machine_uid: None,
                    started_ts_ms: 0,
                    heartbeat_ts_ms: 0,
                    interval_ms: 1000,
                    owner: "daemon".to_string(),
                },
            );
            let check = check_host_sampler();
            assert_eq!(check.status, Status::Warn, "{}", check.message);
            assert!(check.message.contains("stale"), "{}", check.message);
        });
    }

    #[serial_test::serial]
    #[test]
    fn check_host_sampler_dead_pid_is_warn() {
        with_isolated_liveness_dir(|| {
            // A dead pid with a fresh heartbeat, so only the pid can decide.
            let now = darkmux_crew::host_sampler_lock::epoch_ms_now();
            darkmux_crew::host_sampler_lock::write_lock_state_for_test(
                &darkmux_crew::host_sampler_lock::LockState {
                    pid: 999_999,
                    machine_uid: None,
                    started_ts_ms: now,
                    heartbeat_ts_ms: now,
                    interval_ms: 5000,
                    owner: "dispatch".to_string(),
                },
            );
            let check = check_host_sampler();
            assert_eq!(check.status, Status::Warn, "{}", check.message);
            assert!(check.message.contains("dead"), "{}", check.message);
        });
    }

    #[serial_test::serial]
    #[test]
    fn check_host_sampler_a_declined_dispatch_first_attempt_against_a_daemon_held_lock_is_pass() {
        // A dispatch starting under a running daemon is the healthy steady state. Why: #2413.
        with_isolated_liveness_dir(|| {
            let guard = darkmux_crew::host_sampler_lock::try_acquire("daemon", 5000)
                .expect("nothing else holds the lock");
            // Both acquires share this process's pid, so a different holder is simulated.
            let other_pid = std::process::id().wrapping_add(1);
            let declined = darkmux_crew::host_sampler_lock::try_acquire_as_for_test(other_pid, "dispatch", 5000);
            assert!(declined.is_none(), "a fresh daemon-held lock is not stealable by a live dispatch");
            let check = check_host_sampler();
            assert_eq!(check.status, Status::Pass, "{}", check.message);
            assert!(check.message.contains("daemon"), "names the live holder: {}", check.message);
            assert!(!check.message.to_lowercase().contains("two live pids"), "{}", check.message);
            drop(guard);
        });
    }


    #[serial_test::serial]
    #[test]
    fn check_generation_checkpoint_interval_default_is_pass_and_names_4000() {
        let prev = std::env::var("DARKMUX_RUNTIME_GENERATION_CHECKPOINT_INTERVAL").ok();
        let prev_max = std::env::var("DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL").ok();
        let prev_timeout = std::env::var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS").ok();
        unsafe {
            std::env::remove_var("DARKMUX_RUNTIME_GENERATION_CHECKPOINT_INTERVAL");
            // Pass also depends on these two, so both stay at their defaults.
            std::env::remove_var("DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL");
            std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS");
        }
        let check = check_generation_checkpoint_interval();
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.contains("4000"), "{}", check.message);
        assert!(check.message.contains("default"), "{}", check.message);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_RUNTIME_GENERATION_CHECKPOINT_INTERVAL", v),
                None => std::env::remove_var("DARKMUX_RUNTIME_GENERATION_CHECKPOINT_INTERVAL"),
            }
            match prev_max {
                Some(v) => std::env::set_var("DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL", v),
                None => std::env::remove_var("DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL"),
            }
            match prev_timeout {
                Some(v) => std::env::set_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", v),
                None => std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS"),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn check_generation_checkpoint_interval_env_override_names_provenance() {
        let prev = std::env::var("DARKMUX_RUNTIME_GENERATION_CHECKPOINT_INTERVAL").ok();
        let prev_max = std::env::var("DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL").ok();
        let prev_timeout = std::env::var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS").ok();
        unsafe {
            std::env::set_var("DARKMUX_RUNTIME_GENERATION_CHECKPOINT_INTERVAL", "2500");
            std::env::remove_var("DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL");
            std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS");
        }
        let check = check_generation_checkpoint_interval();
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.contains("2500"), "{}", check.message);
        assert!(check.message.contains("env"), "provenance named: {}", check.message);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_RUNTIME_GENERATION_CHECKPOINT_INTERVAL", v),
                None => std::env::remove_var("DARKMUX_RUNTIME_GENERATION_CHECKPOINT_INTERVAL"),
            }
            match prev_max {
                Some(v) => std::env::set_var("DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL", v),
                None => std::env::remove_var("DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL"),
            }
            match prev_timeout {
                Some(v) => std::env::set_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", v),
                None => std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS"),
            }
        }
    }

    /// `0` is not an off-switch: the runtime refuses it. Why: #2171.
    #[serial_test::serial]
    #[test]
    fn check_generation_checkpoint_interval_zero_warns_and_names_the_real_off_switch() {
        let prev_gen = std::env::var("DARKMUX_RUNTIME_GENERATION_CHECKPOINT_INTERVAL").ok();
        let prev_max = std::env::var("DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL").ok();
        let prev_timeout = std::env::var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS").ok();
        unsafe {
            std::env::set_var("DARKMUX_RUNTIME_GENERATION_CHECKPOINT_INTERVAL", "0");
            std::env::remove_var("DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL");
            std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS");
        }
        let check = check_generation_checkpoint_interval();
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(
            check.message.contains("exits with code 2") || check.message.contains("rejects"),
            "must explain WHY 0 is dangerous, not just flag it: {}",
            check.message
        );
        let hint = check.hint.as_deref().unwrap_or_default();
        assert!(
            hint.contains("at or above") && hint.contains("max_tokens_per_call"),
            "must name the REAL off-switch (>= max_tokens_per_call), not imply 0 works: {hint}"
        );
        unsafe {
            match prev_gen {
                Some(v) => std::env::set_var("DARKMUX_RUNTIME_GENERATION_CHECKPOINT_INTERVAL", v),
                None => std::env::remove_var("DARKMUX_RUNTIME_GENERATION_CHECKPOINT_INTERVAL"),
            }
            match prev_max {
                Some(v) => std::env::set_var("DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL", v),
                None => std::env::remove_var("DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL"),
            }
            match prev_timeout {
                Some(v) => std::env::set_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", v),
                None => std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS"),
            }
        }
    }

    /// The check-in could then never be the tighter cap. Why: #2171.
    #[serial_test::serial]
    #[test]
    fn check_generation_checkpoint_interval_at_or_above_max_tokens_per_call_warns_disabled() {
        let prev_gen = std::env::var("DARKMUX_RUNTIME_GENERATION_CHECKPOINT_INTERVAL").ok();
        let prev_max = std::env::var("DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL").ok();
        let prev_timeout = std::env::var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS").ok();
        unsafe {
            // Equal is the boundary, and also warns.
            std::env::set_var("DARKMUX_RUNTIME_GENERATION_CHECKPOINT_INTERVAL", "5000");
            std::env::set_var("DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL", "5000");
            std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS");
        }
        let check = check_generation_checkpoint_interval();
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(
            check.message.contains("silently disabled"),
            "must name the failure mode: {}",
            check.message
        );
        unsafe {
            match prev_gen {
                Some(v) => std::env::set_var("DARKMUX_RUNTIME_GENERATION_CHECKPOINT_INTERVAL", v),
                None => std::env::remove_var("DARKMUX_RUNTIME_GENERATION_CHECKPOINT_INTERVAL"),
            }
            match prev_max {
                Some(v) => std::env::set_var("DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL", v),
                None => std::env::remove_var("DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL"),
            }
            match prev_timeout {
                Some(v) => std::env::set_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", v),
                None => std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS"),
            }
        }
    }

    /// Why: #3991.
    #[serial_test::serial]
    #[test]
    fn check_generation_checkpoint_interval_is_disabled_only_from_the_runtimes_default_cap_up() {
        const KEYS: [&str; 3] = [
            "DARKMUX_RUNTIME_GENERATION_CHECKPOINT_INTERVAL",
            "DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL",
            "DARKMUX_INACTIVITY_TIMEOUT_SECONDS",
        ];
        let prev = KEYS.map(|k| std::env::var(k).ok());
        unsafe {
            std::env::remove_var(KEYS[1]);
            std::env::set_var(KEYS[2], "0");
        }
        let said = ["10000", "31999", "32000"].map(|interval| {
            unsafe { std::env::set_var(KEYS[0], interval) };
            check_generation_checkpoint_interval()
        });
        for (k, v) in KEYS.iter().zip(prev) {
            unsafe {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
        assert_eq!(said.each_ref().map(|c| c.status), [Status::Pass, Status::Pass, Status::Warn], "{said:?}");
        assert!(said[2].message.contains("silently disabled"), "{}", said[2].message);
    }

    /// At a conservative floor of 10 tokens per second. Why: #2171.
    #[serial_test::serial]
    #[test]
    fn check_generation_checkpoint_interval_close_to_inactivity_timeout_warns() {
        let prev_gen = std::env::var("DARKMUX_RUNTIME_GENERATION_CHECKPOINT_INTERVAL").ok();
        let prev_max = std::env::var("DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL").ok();
        let prev_timeout = std::env::var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS").ok();
        unsafe {
            // 6000 tokens / 10 tok/s = 600s, >= a 300s inactivity budget.
            std::env::set_var("DARKMUX_RUNTIME_GENERATION_CHECKPOINT_INTERVAL", "6000");
            std::env::remove_var("DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL"); // built-in 32000, well above 6000
            std::env::set_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", "300");
        }
        let check = check_generation_checkpoint_interval();
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.message.contains("300"), "{}", check.message);
        let hint = check.hint.as_deref().unwrap_or_default();
        assert!(
            hint.contains("inactivity budget") && hint.contains("runtime.inactivity_timeout_seconds"),
            "hint must name both the danger AND the two knobs the operator can turn: {hint}"
        );
        unsafe {
            match prev_gen {
                Some(v) => std::env::set_var("DARKMUX_RUNTIME_GENERATION_CHECKPOINT_INTERVAL", v),
                None => std::env::remove_var("DARKMUX_RUNTIME_GENERATION_CHECKPOINT_INTERVAL"),
            }
            match prev_max {
                Some(v) => std::env::set_var("DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL", v),
                None => std::env::remove_var("DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL"),
            }
            match prev_timeout {
                Some(v) => std::env::set_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", v),
                None => std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS"),
            }
        }
    }


    fn mk_clean_report(records_checked: u64) -> darkmux_flow::IntegrityReport {
        darkmux_flow::IntegrityReport {
            path: "2026-08-11.jsonl".into(),
            records_checked,
            chain_valid: true,
            break_at_line: None,
            break_reason: None,
            writer_schema_version: Some("1.19.0".into()),
            torn_tails: Vec::new(),
            chain_restarted: false,
            torn_last_line: None,
        }
    }

    #[test]
    fn summarize_audit_reports_torn_tail_is_warn_naming_the_sidecar() {
        let torn = darkmux_flow::IntegrityReport {
            torn_tails: vec!["/audit/2026-08-11.jsonl.torn-1790000000000".into()],
            chain_restarted: false,
            ..mk_clean_report(3)
        };
        let check = summarize_audit_reports(&[torn]);
        assert_eq!(check.status, Status::Warn, "a set-aside torn tail is a caveat, not a break");
        assert!(
            check.message.contains("2026-08-11.jsonl.torn-1790000000000"),
            "the sidecar must be named: {}",
            check.message
        );
    }

    /// Why: #3737.
    #[test]
    fn a_torn_last_line_passes_and_is_named_and_a_break_beside_it_still_fails() {
        let torn = darkmux_flow::IntegrityReport { torn_last_line: Some(5), ..mk_clean_report(3) };
        let check = summarize_audit_reports(std::slice::from_ref(&torn));
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.contains("interrupted write, or was cut") && check.message.contains("2026-08-11.jsonl"), "{}", check.message);
        let broken = darkmux_flow::IntegrityReport { chain_valid: false, break_at_line: Some(4), ..mk_clean_report(3) };
        assert_eq!(summarize_audit_reports(&[torn, broken]).status, Status::Fail);
    }

    /// Why: #3737.
    #[test]
    fn an_audit_file_that_cannot_be_read_fails_without_calling_it_edited() {
        let unread = darkmux_flow::IntegrityReport {
            chain_valid: false,
            break_reason: Some("the file could not be read, so nothing in it was verified: denied".into()),
            ..mk_clean_report(0)
        };
        let check = summarize_audit_reports(&[mk_clean_report(2), unread]);
        assert_eq!(check.status, Status::Fail);
        assert!(!check.message.contains("at line") && check.message.contains("could not be read"), "{}", check.message);
        let hint = check.hint.unwrap();
        assert!(hint.contains("not evidence of editing") && !hint.contains("has been edited"), "{hint}");
    }

    #[test]
    fn unknown_flow_actions_warn_with_count_and_names_and_none_pass() {
        let mut tally = darkmux_flow::reader::UnknownActions::default();
        assert_eq!(unknown_flow_actions_check(&tally).status, Status::Pass);
        // flow-action-guard:allow — an old spelling is this test's input
        for a in ["future.thing", "future.thing", "dispatch start", "other.x"] {
            tally.observe(&serde_json::json!({ "action": a }));
        }
        let check = unknown_flow_actions_check(&tally);
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.message.starts_with("4 record(s)"), "{}", check.message);
        assert!(check.message.contains("dispatch start (1), future.thing (2), other.x (1)"), "{}", check.message);
    }

    #[test]
    fn summarize_audit_reports_unrecognized_header_gets_a_neutral_hint() {
        let old = darkmux_flow::IntegrityReport {
            chain_valid: false,
            break_at_line: Some(1),
            break_reason: Some("the header names no `hash_format`".into()),
            ..mk_clean_report(0)
        };
        let check = summarize_audit_reports(&[old]);
        assert_eq!(check.status, Status::Fail);
        let hint = check.hint.expect("a hint");
        assert!(hint.contains("before 2.6.0") && hint.contains("Archive"), "{hint}");
        assert!(!hint.contains("edited") || hint.contains("not evidence of editing"), "{hint}");
        assert!(!hint.contains("tampering"), "{hint}");
        // A real break keeps the editing hint.
        let broken = darkmux_flow::IntegrityReport {
            chain_valid: false,
            break_at_line: Some(4),
            break_reason: Some("hash mismatch".into()),
            ..mk_clean_report(3)
        };
        let hint = summarize_audit_reports(&[broken]).hint.expect("a hint");
        assert!(hint.contains("has been edited"), "{hint}");
    }

    #[test]
    fn summarize_audit_reports_broken_chain_is_fail() {
        let broken = darkmux_flow::IntegrityReport {
            chain_valid: false,
            break_at_line: Some(4),
            break_reason: Some(
                "hash mismatch: stored `a` != recomputed `b` (record content has been edited)"
                    .into(),
            ),
            ..mk_clean_report(3)
        };
        let check = summarize_audit_reports(&[mk_clean_report(2), broken]);
        assert_eq!(
            check.status,
            Status::Fail,
            "a genuine chain break must FAIL the check — this is the only status that flips \
             doctor's exit code to 1, and it must not be softened by a torn tail elsewhere"
        );
        assert!(check.message.contains("BROKEN"));
    }

    /// Emptied with nothing set aside, so not a clean walk.
    #[test]
    fn summarize_audit_reports_restart_without_a_sidecar_warns_naming_the_file() {
        let emptied = darkmux_flow::IntegrityReport { chain_restarted: true, ..mk_clean_report(0) };
        let check = summarize_audit_reports(&[mk_clean_report(2), emptied]);
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.message.contains("restarted") && check.message.contains("2026-08-11.jsonl"), "{}", check.message);
    }

    #[test]
    fn audit_write_drops_name_each_day_and_none_pass() {
        assert_eq!(audit_write_drops_check(&[]).status, Status::Pass);
        let day = |day: &str, count| darkmux_flow::DroppedAuditWrites { day: day.into(), path: format!("/flows/{day}.jsonl"), count };
        let check = audit_write_drops_check(&[day("2026-11-12", 2), day("2026-11-17", 1)]);
        assert_eq!(check.status, Status::Warn);
        assert!(check.message.starts_with("3 audit write(s) FAILED on 2026-11-12 (2), 2026-11-17 (1)"), "{}", check.message);
        assert!(check.hint.unwrap().contains("exits 3"));
    }

    #[test]
    fn an_unwritable_flows_dir_fails_naming_it() {
        use darkmux_flow::DayFileAccess;
        let tmp = tempfile::TempDir::new().unwrap();
        let blocker = tmp.path().join("a-regular-file");
        std::fs::write(&blocker, "").unwrap();
        let dir = blocker.join("flows");
        let problem = darkmux_flow::day_file_write_problem(&dir, "2026-11-17", DayFileAccess::Append);
        let check = flows_dir_writable_check(&dir, problem, None);
        assert_eq!(check.status, Status::Fail, "{}", check.message);
        assert!(check.message.contains(&dir.display().to_string()) && check.message.contains("not a directory"), "{}", check.message);
        assert!(check.hint.unwrap().contains("dirs.flows"));
        let audit = flows_dir_writable_check(tmp.path(), None, Some("cannot open /audit/2026-11-17.jsonl for writing".into()));
        assert_eq!(audit.status, Status::Fail);
        assert!(audit.message.starts_with("audit records cannot be written: cannot open /audit/"), "{}", audit.message);
        let ok = flows_dir_writable_check(tmp.path(), darkmux_flow::day_file_write_problem(tmp.path(), "2026-11-17", DayFileAccess::Append), None);
        assert_eq!(ok.status, Status::Pass, "{}", ok.message);
    }

    #[test]
    fn summarize_audit_reports_clean_chain_is_pass() {
        let check = summarize_audit_reports(&[mk_clean_report(3), mk_clean_report(7)]);
        assert_eq!(check.status, Status::Pass);
        assert!(check.message.contains("10 record"));
    }


    #[test]
    #[serial_test::serial]
    fn an_unrecognized_pause_at_is_one_fail_row_not_two() {
        // No run gets a ladder from a bad value, so the row must not describe one: #2947.
        let prev = std::env::var("DARKMUX_THERMAL_PAUSE_AT").ok();
        unsafe { std::env::set_var("DARKMUX_THERMAL_PAUSE_AT", "seroius") };

        // The generic `runtime.thermal.pause_at` row is the Fail: #2947.
        assert!(check_thermal_governor().is_none(), "a second row for the same bad value");
        let generic = check_enum_settings().into_iter().find(|c| c.name == "runtime.thermal.pause_at").unwrap();
        assert_eq!(generic.status, Status::Fail);
        assert!(generic.message.contains("seroius") && generic.message.contains("DARKMUX_THERMAL_PAUSE_AT"), "{}", generic.message);

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_THERMAL_PAUSE_AT", v),
                None => std::env::remove_var("DARKMUX_THERMAL_PAUSE_AT"),
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn thermal_governor_warns_on_zero_speed_limit_hold_samples() {
        // An explicit `0` is read as 1, so it does not disable anything. Why: #2110.
        let prev = std::env::var("DARKMUX_THERMAL_SPEED_LIMIT_HOLD_SAMPLES").ok();
        unsafe { std::env::set_var("DARKMUX_THERMAL_SPEED_LIMIT_HOLD_SAMPLES", "0") };

        let check = check_thermal_governor().expect("a thermal row");
        assert_eq!(check.status, Status::Warn);
        assert!(check.message.contains("speed_limit_hold_samples"), "{}", check.message);
        assert!(check.message.contains("coerced to 1"), "{}", check.message);

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_THERMAL_SPEED_LIMIT_HOLD_SAMPLES", v),
                None => std::env::remove_var("DARKMUX_THERMAL_SPEED_LIMIT_HOLD_SAMPLES"),
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn thermal_governor_warns_when_pause_at_is_not_strictly_more_severe_than_resume_at() {
        // Why: #2774.
        let prev_pause = std::env::var("DARKMUX_THERMAL_PAUSE_AT").ok();
        let prev_resume = std::env::var("DARKMUX_THERMAL_RESUME_AT").ok();
        unsafe {
            std::env::set_var("DARKMUX_THERMAL_PAUSE_AT", "fair");
            std::env::set_var("DARKMUX_THERMAL_RESUME_AT", "fair");
        }

        let check = check_thermal_governor().expect("a thermal row");
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.message.contains("pause_at"), "{}", check.message);
        assert!(check.message.contains("resume_at"), "{}", check.message);

        // A gap is not enough: `resume_at = nominal` can enter the duty cycle and never exit it. Why: #2774.
        unsafe {
            std::env::set_var("DARKMUX_THERMAL_PAUSE_AT", "fair");
            std::env::set_var("DARKMUX_THERMAL_RESUME_AT", "nominal");
        }
        let nominal_resume = check_thermal_governor().expect("a thermal row");
        assert_eq!(
            nominal_resume.status,
            Status::Warn,
            "resume_at=nominal leaves tier 2 no exit — doctor must not call it fine: {}",
            nominal_resume.message
        );
        assert!(
            nominal_resume.message.contains("tier 2"),
            "…and must name the tier that will not run: {}",
            nominal_resume.message
        );

        // The shipped default pair.
        unsafe {
            std::env::set_var("DARKMUX_THERMAL_PAUSE_AT", "serious");
            std::env::set_var("DARKMUX_THERMAL_RESUME_AT", "fair");
        }
        let ok_check = check_thermal_governor().expect("a thermal row");
        assert_eq!(
            ok_check.status,
            Status::Pass,
            "the default pair (serious pause_at, fair resume_at) must not warn: {}",
            ok_check.message
        );

        // `pause_at` milder than `resume_at`.
        unsafe {
            std::env::set_var("DARKMUX_THERMAL_PAUSE_AT", "fair");
            std::env::set_var("DARKMUX_THERMAL_RESUME_AT", "serious");
        }
        let inverted = check_thermal_governor().expect("a thermal row");
        assert_eq!(inverted.status, Status::Warn, "{}", inverted.message);

        unsafe {
            match prev_pause {
                Some(v) => std::env::set_var("DARKMUX_THERMAL_PAUSE_AT", v),
                None => std::env::remove_var("DARKMUX_THERMAL_PAUSE_AT"),
            }
            match prev_resume {
                Some(v) => std::env::set_var("DARKMUX_THERMAL_RESUME_AT", v),
                None => std::env::remove_var("DARKMUX_THERMAL_RESUME_AT"),
            }
        }
    }

    /// Why: #2774.
    #[test]
    #[serial_test::serial]
    fn the_touching_threshold_warning_describes_the_disarm_not_the_old_cycling() {
        let prev_pause = std::env::var("DARKMUX_THERMAL_PAUSE_AT").ok();
        let prev_resume = std::env::var("DARKMUX_THERMAL_RESUME_AT").ok();
        unsafe {
            std::env::set_var("DARKMUX_THERMAL_PAUSE_AT", "fair");
            std::env::set_var("DARKMUX_THERMAL_RESUME_AT", "fair");
        }

        let check = check_thermal_governor().expect("a thermal row");
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        let lower = check.message.to_ascii_lowercase();
        assert!(
            lower.contains("disarmed"),
            "the remedy must say the soft tiers are disarmed: {}",
            check.message
        );
        assert!(
            !lower.contains("cycling"),
            "the remedy must not still describe the pre-guard cycling behavior: {}",
            check.message
        );
        assert!(
            lower.contains("breaker"),
            "…and must say what DOES still run, or the operator reads it as \"no thermal \
             protection at all\": {}",
            check.message
        );

        unsafe {
            match prev_pause {
                Some(v) => std::env::set_var("DARKMUX_THERMAL_PAUSE_AT", v),
                None => std::env::remove_var("DARKMUX_THERMAL_PAUSE_AT"),
            }
            match prev_resume {
                Some(v) => std::env::set_var("DARKMUX_THERMAL_RESUME_AT", v),
                None => std::env::remove_var("DARKMUX_THERMAL_RESUME_AT"),
            }
        }
    }

    /// Why: #2774.
    #[test]
    #[serial_test::serial]
    fn a_mixed_case_pause_at_resolves_to_a_real_state_rather_than_passing_inert() {
        let prev = std::env::var("DARKMUX_THERMAL_PAUSE_AT").ok();
        unsafe { std::env::set_var("DARKMUX_THERMAL_PAUSE_AT", " Serious ") };

        assert_eq!(
            darkmux_types::config_access::thermal_pause_at().unwrap().as_str(),
            "serious",
            "the resolved value must be the canonical token the governor's band resolution \
             (thermal_bands::ThermalBands) matches against"
        );
        let check = check_thermal_governor().expect("a thermal row");
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(
            check.message.contains("pause at `serious`"),
            "doctor must report the value actually IN FORCE: {}",
            check.message
        );

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_THERMAL_PAUSE_AT", v),
                None => std::env::remove_var("DARKMUX_THERMAL_PAUSE_AT"),
            }
        }
    }

    /// The breaker fires first, so the soft tiers could never run. Why: #2774.
    #[test]
    #[serial_test::serial]
    fn pause_at_critical_warns_that_the_breaker_preempts_the_soft_tiers() {
        let prev = std::env::var("DARKMUX_THERMAL_PAUSE_AT").ok();
        unsafe { std::env::set_var("DARKMUX_THERMAL_PAUSE_AT", "critical") };

        let check = check_thermal_governor().expect("a thermal row");
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(
            check.message.contains("breaker"),
            "the operator must be told WHY the ladder never runs: {}",
            check.message
        );
        assert!(
            !check.message.contains("enabled after"),
            "and must not still claim tier 4 is enabled after N episodes: {}",
            check.message
        );
        // The tiers by name: a message that says nothing would pass an absence check.
        assert!(
            check.message.contains("tiers 3 and 4") && check.message.contains("DISARMED"),
            "the operator must be told exactly what will not run: {}",
            check.message
        );

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_THERMAL_PAUSE_AT", v),
                None => std::env::remove_var("DARKMUX_THERMAL_PAUSE_AT"),
            }
        }
    }

    /// Why: #2774.
    #[test]
    #[serial_test::serial]
    fn resume_at_nominal_warns_that_tier_2_could_never_be_exited() {
        let prev_pause = std::env::var("DARKMUX_THERMAL_PAUSE_AT").ok();
        let prev_resume = std::env::var("DARKMUX_THERMAL_RESUME_AT").ok();

        for pause_at in ["fair", "serious"] {
            unsafe {
                std::env::set_var("DARKMUX_THERMAL_PAUSE_AT", pause_at);
                std::env::set_var("DARKMUX_THERMAL_RESUME_AT", "nominal");
            }
            let check = check_thermal_governor().expect("a thermal row");
            assert_eq!(
                check.status,
                Status::Warn,
                "pause_at={pause_at}: {}",
                check.message
            );
            assert!(
                check.message.contains("tier 2") && check.message.contains("DISARMED"),
                "pause_at={pause_at}: must name the tier that will not run: {}",
                check.message
            );
            assert!(
                check.message.contains("breaker"),
                "pause_at={pause_at}: …and what DOES still run: {}",
                check.message
            );
            assert!(
                check.hint.as_deref().is_some_and(|h| h.contains("resume_at")),
                "pause_at={pause_at}: the remedy must point at the knob that is wrong: {:?}",
                check.hint
            );
        }

        unsafe {
            match prev_pause {
                Some(v) => std::env::set_var("DARKMUX_THERMAL_PAUSE_AT", v),
                None => std::env::remove_var("DARKMUX_THERMAL_PAUSE_AT"),
            }
            match prev_resume {
                Some(v) => std::env::set_var("DARKMUX_THERMAL_RESUME_AT", v),
                None => std::env::remove_var("DARKMUX_THERMAL_RESUME_AT"),
            }
        }
    }

    /// Why: #2774.
    #[test]
    #[serial_test::serial]
    fn a_doubly_broken_pair_gets_a_remedy_for_every_reason_it_is_broken() {
        let prev_pause = std::env::var("DARKMUX_THERMAL_PAUSE_AT").ok();
        let prev_resume = std::env::var("DARKMUX_THERMAL_RESUME_AT").ok();
        unsafe {
            std::env::set_var("DARKMUX_THERMAL_PAUSE_AT", "critical");
            std::env::set_var("DARKMUX_THERMAL_RESUME_AT", "nominal");
        }

        // Not vacuous: this pair gives more than one note.
        let notes = darkmux_crew::thermal_bands::ThermalBands::resolve("critical", "nominal");
        assert!(
            notes.disarm_notes().len() > 1,
            "this test needs a pair that is broken for two DIFFERENT reasons, got {:?}",
            notes.disarm_notes()
        );

        let check = check_thermal_governor().expect("a thermal row");
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        let hint = check.hint.clone().unwrap_or_default();
        for note in notes.disarm_notes() {
            assert!(
                hint.contains(note.remedy.as_str()),
                "every reason the ladder is disarmed needs its remedy in the hint — missing \
                 {:?} from {hint:?}",
                note.remedy
            );
        }

        unsafe {
            match prev_pause {
                Some(v) => std::env::set_var("DARKMUX_THERMAL_PAUSE_AT", v),
                None => std::env::remove_var("DARKMUX_THERMAL_PAUSE_AT"),
            }
            match prev_resume {
                Some(v) => std::env::set_var("DARKMUX_THERMAL_RESUME_AT", v),
                None => std::env::remove_var("DARKMUX_THERMAL_RESUME_AT"),
            }
        }
    }

    /// Restores on drop, so a failed assert cannot leak the value into the next serial test.
    struct EnvGuard {
        key: &'static str,
        prev: Option<String>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let prev = std::env::var(key).ok();
            // SAFETY: every caller is `#[serial_test::serial]`.
            unsafe { std::env::set_var(key, value) };
            EnvGuard { key, prev }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: every caller is `#[serial_test::serial]`.
            unsafe {
                match &self.prev {
                    Some(v) => std::env::set_var(self.key, v),
                    None => std::env::remove_var(self.key),
                }
            }
        }
    }

    /// The accessor reads such a value as unset, so `50k` meant no token cap. Why: #3655.
    #[test]
    #[serial_test::serial]
    fn the_whole_doctor_fails_a_numeric_env_var_that_does_not_read() {
        use darkmux_sandbox::BackendKind;
        let _bad = EnvGuard::set("DARKMUX_RUNTIME_MAX_TOKENS", "50k");
        let r = with_isolated_darkmux_home(|| run_with((Ok(BackendKind::Seatbelt), darkmux_types::config_access::Source::Config)));
        let row = r.checks.iter().find(|c| c.name == "env var DARKMUX_RUNTIME_MAX_TOKENS").expect("a row for the var");
        assert_eq!(row.status, Status::Fail, "{}", row.message);
        assert!(row.message.contains("set to text that is not an integer from 0 to 4294967295"), "{}", row.message);
        assert!(row.message.contains("Every command that starts work refuses"), "{}", row.message);
        assert!(row.message.contains("any other command reads it as unset and warns"), "{}", row.message);
        assert!(row.hint.as_deref().is_some_and(|h| h.contains("unset DARKMUX_RUNTIME_MAX_TOKENS")), "{:?}", row.hint);
        assert!(!format!("{} {:?}", row.message, row.hint).contains("50k"), "never the value");
        drop(_bad);
        assert!(check_numeric_env().is_empty(), "no row when every var reads");
    }

    /// `0` is an unbounded episode. Why: #2774.
    #[test]
    #[serial_test::serial]
    fn a_zero_max_pause_ms_reads_as_unbounded_not_as_an_instant_handoff() {
        let _enabled = EnvGuard::set("DARKMUX_THERMAL_ENABLED", "true");
        let _pause = EnvGuard::set("DARKMUX_THERMAL_PAUSE_AT", "serious");
        let _resume = EnvGuard::set("DARKMUX_THERMAL_RESUME_AT", "fair");
        let _max = EnvGuard::set("DARKMUX_THERMAL_MAX_PAUSE_MS", "0");

        let check = check_thermal_governor().expect("a thermal row");
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(
            !check.message.contains("after 0ms"),
            "doctor must not claim a handoff that `pause_episode_exhausted` makes unreachable: \
             {}",
            check.message
        );
        assert!(
            check.message.contains("never from a pause episode")
                && check.message.contains("max_pause_ms=0"),
            "…it must say the handoff never happens, and name the knob that decided it: {}",
            check.message
        );
    }

    /// `0` disables the floor: no reading is below zero. Why: #2774.
    #[test]
    #[serial_test::serial]
    fn a_zero_cpu_floor_reads_as_disabled_not_as_a_live_sub_zero_trigger() {
        let _enabled = EnvGuard::set("DARKMUX_THERMAL_ENABLED", "true");
        let _pause = EnvGuard::set("DARKMUX_THERMAL_PAUSE_AT", "serious");
        let _resume = EnvGuard::set("DARKMUX_THERMAL_RESUME_AT", "fair");
        let _floor = EnvGuard::set("DARKMUX_THERMAL_MIN_CPU_SPEED_LIMIT_PCT", "0");

        let check = check_thermal_governor().expect("a thermal row");
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(
            !check.message.contains("< 0%"),
            "doctor must not print an unsatisfiable comparison as a trigger: {}",
            check.message
        );
        assert!(
            check.message.contains("never from the CPU floor")
                && check.message.contains("min_cpu_speed_limit_pct=0"),
            "…it must say the floor is off, and name the knob that decided it: {}",
            check.message
        );
        // The `critical`-state check is unconditional; "never" alone would read as no breaker.
        assert!(
            check.message.contains("`critical` state (immediate, always)"),
            "the one unconditional breaker trigger must survive both disables: {}",
            check.message
        );
    }

    #[test]
    #[serial_test::serial]
    fn ordinary_breaker_values_still_render_as_live_triggers_with_their_numbers() {
        let _enabled = EnvGuard::set("DARKMUX_THERMAL_ENABLED", "true");
        let _pause = EnvGuard::set("DARKMUX_THERMAL_PAUSE_AT", "serious");
        let _resume = EnvGuard::set("DARKMUX_THERMAL_RESUME_AT", "fair");
        let _max = EnvGuard::set("DARKMUX_THERMAL_MAX_PAUSE_MS", "900000");
        let _floor = EnvGuard::set("DARKMUX_THERMAL_MIN_CPU_SPEED_LIMIT_PCT", "50");
        let _hold = EnvGuard::set("DARKMUX_THERMAL_SPEED_LIMIT_HOLD_SAMPLES", "3");

        let check = check_thermal_governor().expect("a thermal row");
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(
            check.message.contains("after 900000ms of one pause episode"),
            "{}",
            check.message
        );
        assert!(
            check.message.contains("after 3 consecutive samples with cpu_speed_limit_pct < 50%"),
            "{}",
            check.message
        );
        assert!(
            !check.message.contains("never from"),
            "no trigger is disabled in this config: {}",
            check.message
        );
    }

    /// 100 is the no-cap reading, so a floor above it trips on every sample. Why: #2774.
    #[test]
    #[serial_test::serial]
    fn a_cpu_floor_above_100_warns_that_every_sample_trips_the_breaker() {
        let _enabled = EnvGuard::set("DARKMUX_THERMAL_ENABLED", "true");
        let _pause = EnvGuard::set("DARKMUX_THERMAL_PAUSE_AT", "serious");
        let _resume = EnvGuard::set("DARKMUX_THERMAL_RESUME_AT", "fair");

        for value in ["101", "500"] {
            let _floor = EnvGuard::set("DARKMUX_THERMAL_MIN_CPU_SPEED_LIMIT_PCT", value);
            let check = check_thermal_governor().expect("a thermal row");
            assert_eq!(check.status, Status::Warn, "floor={value}: {}", check.message);
            assert!(
                check.message.contains("min_cpu_speed_limit_pct") && check.message.contains(value),
                "floor={value}: the warning must name the knob and the value in force: {}",
                check.message
            );
            assert!(
                check.message.contains("EVERY dispatch"),
                "floor={value}: …and what it will actually do: {}",
                check.message
            );
            assert!(
                check.hint.as_deref().is_some_and(|h| h.contains("min_cpu_speed_limit_pct")),
                "floor={value}: the remedy must point at the knob that is wrong: {:?}",
                check.hint
            );
        }

        // 100 is the top legal value: an uncapped machine reads exactly 100, which is not below it.
        let _floor = EnvGuard::set("DARKMUX_THERMAL_MIN_CPU_SPEED_LIMIT_PCT", "100");
        let check = check_thermal_governor().expect("a thermal row");
        assert_eq!(check.status, Status::Pass, "floor=100: {}", check.message);
        assert!(
            check.message.contains("cpu_speed_limit_pct < 100%"),
            "floor=100: {}",
            check.message
        );
    }

    /// A band disarm leaves the breaker running, so its warnings must show too. Why: #2774.
    #[test]
    #[serial_test::serial]
    fn a_band_disarm_does_not_hide_a_breaker_that_trips_on_every_dispatch() {
        let _enabled = EnvGuard::set("DARKMUX_THERMAL_ENABLED", "true");
        let _pause = EnvGuard::set("DARKMUX_THERMAL_PAUSE_AT", "fair");
        let _resume = EnvGuard::set("DARKMUX_THERMAL_RESUME_AT", "fair");
        let _floor = EnvGuard::set("DARKMUX_THERMAL_MIN_CPU_SPEED_LIMIT_PCT", "150");

        // Not vacuous: this config really is disarmed.
        assert!(
            !darkmux_crew::thermal_bands::ThermalBands::resolve("fair", "fair")
                .disarm_notes()
                .is_empty(),
            "this test needs a pair that DOES produce a disarm note"
        );

        let check = check_thermal_governor().expect("a thermal row");
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(
            check.message.contains("DISARMED"),
            "the band disarm must still be reported: {}",
            check.message
        );
        assert!(
            check.message.contains("min_cpu_speed_limit_pct")
                && check.message.contains("150")
                && check.message.contains("EVERY dispatch"),
            "…and so must the breaker that now trips on every dispatch: {}",
            check.message
        );
        assert!(
            !check.message.contains("consecutive samples with cpu_speed_limit_pct < 150%"),
            "the disarm sentence must not describe a trip-on-every-sample floor as an ordinary \
             threshold: {}",
            check.message
        );
        assert!(
            check
                .hint
                .as_deref()
                .is_some_and(|h| h.contains("min_cpu_speed_limit_pct") && h.contains("resume_at")),
            "every reason this config is wrong needs its remedy: {:?}",
            check.hint
        );
    }

    /// Why: #2774.
    #[test]
    #[serial_test::serial]
    fn a_band_disarm_does_not_hide_the_silently_coerced_knobs() {
        let _enabled = EnvGuard::set("DARKMUX_THERMAL_ENABLED", "true");
        let _pause = EnvGuard::set("DARKMUX_THERMAL_PAUSE_AT", "fair");
        let _resume = EnvGuard::set("DARKMUX_THERMAL_RESUME_AT", "fair");
        let _hold = EnvGuard::set("DARKMUX_THERMAL_SPEED_LIMIT_HOLD_SAMPLES", "0");
        let _ratchet = EnvGuard::set("DARKMUX_THERMAL_RATCHET_FACTOR", "0");

        let check = check_thermal_governor().expect("a thermal row");
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.message.contains("DISARMED"), "{}", check.message);
        assert!(
            check.message.contains("speed_limit_hold_samples is 0"),
            "the coerced hold-samples knob must survive the disarm: {}",
            check.message
        );
        assert!(
            check.message.contains("ratchet_factor is 0"),
            "…and so must the coerced ratchet: {}",
            check.message
        );
        let hint = check.hint.clone().unwrap_or_default();
        for remedy in [
            "runtime.thermal.speed_limit_hold_samples 1",
            "runtime.thermal.ratchet_factor 1",
        ] {
            assert!(hint.contains(remedy), "missing {remedy:?} from {hint:?}");
        }
    }

    /// Why: #2774.
    #[test]
    #[serial_test::serial]
    fn the_coerced_hold_samples_warning_is_not_mangled_by_source_indentation() {
        let _enabled = EnvGuard::set("DARKMUX_THERMAL_ENABLED", "true");
        let _pause = EnvGuard::set("DARKMUX_THERMAL_PAUSE_AT", "serious");
        let _resume = EnvGuard::set("DARKMUX_THERMAL_RESUME_AT", "fair");
        let _hold = EnvGuard::set("DARKMUX_THERMAL_SPEED_LIMIT_HOLD_SAMPLES", "0");

        let check = check_thermal_governor().expect("a thermal row");
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(
            !check.message.contains("  "),
            "no run of consecutive spaces belongs in an operator-facing sentence: {:?}",
            check.message
        );
        assert!(
            check.message.contains("trips on the first low sample"),
            "…and the sentence must still read as one: {}",
            check.message
        );
    }

    /// The ratchet only multiplies, so 0 stays 0. Why: #2774.
    #[test]
    #[serial_test::serial]
    fn a_zero_duty_delay_reads_as_inert_not_as_a_ratcheting_tier() {
        let _enabled = EnvGuard::set("DARKMUX_THERMAL_ENABLED", "true");
        let _pause = EnvGuard::set("DARKMUX_THERMAL_PAUSE_AT", "serious");
        let _resume = EnvGuard::set("DARKMUX_THERMAL_RESUME_AT", "fair");
        let _duty = EnvGuard::set("DARKMUX_THERMAL_DUTY_DELAY_MS", "0");
        let _ratchet = EnvGuard::set("DARKMUX_THERMAL_RATCHET_FACTOR", "2");

        let check = check_thermal_governor().expect("a thermal row");
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(
            !check.message.contains("starts at 0ms"),
            "doctor must not describe a permanently-zero delay as a starting point it grows \
             from: {}",
            check.message
        );
        assert!(
            check.message.contains("duty_delay_ms=0") && check.message.contains("inert"),
            "…it must say the tier adds no rest, and name the knob that decided it: {}",
            check.message
        );

        let _live = EnvGuard::set("DARKMUX_THERMAL_DUTY_DELAY_MS", "15000");
        let live = check_thermal_governor().expect("a thermal row");
        assert_eq!(live.status, Status::Pass, "{}", live.message);
        assert!(
            live.message.contains("starts at 15000ms and ratchets x2"),
            "{}",
            live.message
        );
    }

    #[test]
    #[serial_test::serial]
    fn viewer_link_base_returns_loopback_without_a_tty() {
        // No TTY means no links, so piped and `--json` output never spawns `tailscale`: #1569.
        let prev = std::env::var("DARKMUX_FLEET_MODE").ok();
        unsafe { std::env::set_var("DARKMUX_FLEET_MODE", "hub") };
        darkmux_types::style::set_colorize_override(Some(false));

        assert_eq!(viewer_link_base(8765), "http://127.0.0.1:8765/");

        darkmux_types::style::set_colorize_override(None);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLEET_MODE", v),
                None => std::env::remove_var("DARKMUX_FLEET_MODE"),
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn the_fleet_mode_row_says_what_the_mode_drives() {
        let prev = std::env::var("DARKMUX_FLEET_MODE").ok();
        unsafe { std::env::remove_var("DARKMUX_FLEET_MODE") };
        let rows = check_enum_settings();
        unsafe {
            if let Some(v) = prev {
                std::env::set_var("DARKMUX_FLEET_MODE", v);
            }
        }
        let row = rows.iter().find(|c| c.name == "fleet.mode").expect("the fleet.mode row");
        assert!(row.message.contains("viewer links"), "{}", row.message);
        assert!(row.message.contains("card") && row.message.contains("presence"), "{}", row.message);
        assert!(!row.message.contains("coordinates nothing"), "{}", row.message);
    }

    #[test]
    #[serial_test::serial]
    fn viewer_link_base_standalone_is_loopback_even_at_a_tty() {
        // Loopback is unambiguous here, and a machine without `tailscale` must not pay for a spawn: #1569.
        let prev = std::env::var("DARKMUX_FLEET_MODE").ok();
        unsafe { std::env::set_var("DARKMUX_FLEET_MODE", "standalone") };
        darkmux_types::style::set_colorize_override(Some(true));

        assert_eq!(viewer_link_base(8765), "http://127.0.0.1:8765/");
        assert_eq!(viewer_link_base(9999), "http://127.0.0.1:9999/", "port is honored");

        darkmux_types::style::set_colorize_override(None);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLEET_MODE", v),
                None => std::env::remove_var("DARKMUX_FLEET_MODE"),
            }
        }
    }

    /// Why: #2947.
    #[test]
    #[serial_test::serial]
    fn viewer_link_base_on_a_bad_fleet_mode_uses_the_direct_link() {
        let prev = std::env::var("DARKMUX_FLEET_MODE").ok();
        unsafe { std::env::set_var("DARKMUX_FLEET_MODE", "hubb") };
        darkmux_types::style::set_colorize_override(Some(true));
        assert_eq!(viewer_link_base(8765), "http://127.0.0.1:8765/");
        darkmux_types::style::set_colorize_override(None);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLEET_MODE", v),
                None => std::env::remove_var("DARKMUX_FLEET_MODE"),
            }
        }
    }

    /// A wildcard bind is not a destination, so a link falls back to loopback. Why: #2782.
    #[test]
    #[serial_test::serial]
    fn viewer_link_base_honors_the_bind_host_but_not_a_wildcard() {
        let prev_mode = std::env::var("DARKMUX_FLEET_MODE").ok();
        let prev_bind = std::env::var("DARKMUX_SERVE_BIND").ok();
        unsafe { std::env::set_var("DARKMUX_FLEET_MODE", "standalone") };
        darkmux_types::style::set_colorize_override(Some(true));

        // TEST-NET-1 (RFC 5737), never a real host.
        unsafe { std::env::set_var("DARKMUX_SERVE_BIND", "192.0.2.10") };
        assert_eq!(
            viewer_link_base(8765),
            "http://192.0.2.10:8765/",
            "a specific bind is where the daemon is; a loopback link would be dead"
        );

        unsafe { std::env::set_var("DARKMUX_SERVE_BIND", "0.0.0.0") };
        assert_eq!(
            viewer_link_base(8765),
            "http://127.0.0.1:8765/",
            "a wildcard is a bind directive, not somewhere a browser can go"
        );

        // An IPv6 literal has to come back bracketed or the URL is unparseable.
        unsafe { std::env::set_var("DARKMUX_SERVE_BIND", "::1") };
        assert_eq!(viewer_link_base(8765), "http://[::1]:8765/");

        darkmux_types::style::set_colorize_override(None);
        unsafe {
            match prev_mode {
                Some(v) => std::env::set_var("DARKMUX_FLEET_MODE", v),
                None => std::env::remove_var("DARKMUX_FLEET_MODE"),
            }
            match prev_bind {
                Some(v) => std::env::set_var("DARKMUX_SERVE_BIND", v),
                None => std::env::remove_var("DARKMUX_SERVE_BIND"),
            }
        }
    }

    /// A wedged `tailscaled` must not hang the caller; `sleep 30` stands in for it. Why: #1593.
    #[test]
    fn tailnet_probe_is_bounded_and_degrades_to_none() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("tailscale");
        std::fs::write(&fake, "#!/bin/sh\nsleep 30\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let prev_path = std::env::var("PATH").unwrap_or_default();
        unsafe { std::env::set_var("PATH", format!("{}:{prev_path}", dir.path().display())) };

        let started = std::time::Instant::now();
        let got = tailnet_viewer_url_bounded("127.0.0.1", 8765, std::time::Duration::from_millis(300));
        let elapsed = started.elapsed();

        unsafe { std::env::set_var("PATH", prev_path) };

        assert!(got.is_none(), "a wedged probe resolves to no tailnet URL, never a hang");
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "probe must be bounded; took {elapsed:?}"
        );
    }


    fn modern(build: &str, mtime: u64) -> Option<DaemonBuild> {
        Some(DaemonBuild {
            build: build.into(),
            binary_mtime: Some(mtime),
        })
    }

    #[test]
    fn daemon_freshness_passes_when_build_and_binary_mtime_both_match() {
        let c = classify_daemon_freshness(modern("2.0.0 (a1b2c3d)", 1000), "2.0.0 (a1b2c3d)", Some(1000));
        assert_eq!(c.status, Status::Pass, "{}", c.message);
        assert!(c.hint.is_none());
    }

    #[test]
    fn daemon_freshness_warns_naming_both_builds_when_they_differ() {
        let c = classify_daemon_freshness(
            modern("1.18.5 (0ldc0de)", 1000),
            "2.0.0 (a1b2c3d)",
            Some(2000),
        );
        assert_eq!(c.status, Status::Warn, "{}", c.message);
        assert!(c.message.contains("1.18.5 (0ldc0de)"), "{}", c.message);
        assert!(c.message.contains("2.0.0 (a1b2c3d)"), "{}", c.message);
        let hint = c.hint.as_deref().unwrap();
        assert!(hint.contains("darkmux serve"), "restart fix: {hint}");
    }

    #[test]
    fn daemon_freshness_warns_on_a_reinstall_at_the_same_commit() {
        // Same build tag, newer file: a reinstall from an uncommitted tree moves only the mtime. Why: #1461.
        let c = classify_daemon_freshness(
            modern("2.0.0 (a1b2c3d\u{2731})", 1_000_000),
            "2.0.0 (a1b2c3d\u{2731})",
            Some(1_000_000 + 900),
        );
        assert_eq!(
            c.status,
            Status::Warn,
            "identical build tags must NOT be treated as fresh: {}",
            c.message
        );
        assert!(c.message.contains("15m"), "names the age: {}", c.message);
        assert!(c.message.contains("reinstalled"), "{}", c.message);
        assert!(c.hint.as_deref().unwrap().contains("darkmux serve"));
    }

    #[test]
    fn daemon_freshness_warns_when_the_daemon_binary_is_newer_than_this_cli() {
        // A restart would load the older binary, so it is not the fix: #1461.
        let c = classify_daemon_freshness(
            modern("2.0.0 (a1b2c3d)", 5_000),
            "2.0.0 (a1b2c3d)",
            Some(2_000),
        );
        assert_eq!(c.status, Status::Warn, "{}", c.message);
        assert!(c.message.contains("AFTER"), "{}", c.message);
        assert!(c.message.contains("50m"), "names the skew: {}", c.message);
        let hint = c.hint.as_deref().unwrap();
        assert!(hint.contains("cargo install --path ."), "{hint}");
        assert!(
            hint.contains("newer than this CLI"),
            "hint frames the skew, not a plain restart: {hint}"
        );
    }

    #[test]
    fn daemon_freshness_passes_when_mtimes_are_unknowable() {
        // With an mtime missing, only the build tags are compared.
        let c = classify_daemon_freshness(
            Some(DaemonBuild {
                build: "2.0.0 (a1b2c3d)".into(),
                binary_mtime: None,
            }),
            "2.0.0 (a1b2c3d)",
            Some(1000),
        );
        assert_eq!(c.status, Status::Pass, "{}", c.message);

        let c = classify_daemon_freshness(modern("2.0.0 (a1b2c3d)", 1000), "2.0.0 (a1b2c3d)", None);
        assert_eq!(c.status, Status::Pass, "{}", c.message);
    }

    #[test]
    fn daemon_freshness_not_applicable_when_no_daemon_running() {
        let c = classify_daemon_freshness(None, "2.0.0 (a1b2c3d)", Some(1000));
        assert_eq!(c.status, Status::Pass, "{}", c.message);
        assert!(c.message.contains("not applicable"), "{}", c.message);
        assert!(c.hint.is_none());
    }

    #[test]
    fn fmt_age_renders_short_human_spans() {
        assert_eq!(fmt_age(45), "45s");
        assert_eq!(fmt_age(900), "15m");
        assert_eq!(fmt_age(7200), "2h");
        assert_eq!(fmt_age(7380), "2h 3m");
        assert_eq!(fmt_age(172_800), "2d");
        assert_eq!(fmt_age(180_000), "2d 2h");
    }

    #[test]
    fn daemon_build_parses_build_and_binary_mtime() {
        let body = r#"{"darkmux_version":"2.0.0","build":"2.0.0 (a1b2c3d)","binary_mtime":1700}"#;
        assert_eq!(
            parse_daemon_build(body),
            Some(DaemonBuild {
                build: "2.0.0 (a1b2c3d)".into(),
                binary_mtime: Some(1700)
            })
        );
    }

    #[test]
    fn daemon_build_tolerates_a_daemon_that_could_not_stat_its_own_exe() {
        // `null` is a real shape the daemon emits.
        let body = r#"{"darkmux_version":"2.0.0","build":"2.0.0 (a1b2c3d)","binary_mtime":null}"#;
        assert_eq!(
            parse_daemon_build(body),
            Some(DaemonBuild {
                build: "2.0.0 (a1b2c3d)".into(),
                binary_mtime: None
            })
        );
    }

    #[test]
    fn daemon_build_is_none_without_a_build_field() {
        // Without a build id there is nothing to compare.
        let body = r#"{"darkmux_version":"1.18.5","flow_schema_version":"1.4"}"#;
        assert!(parse_daemon_build(body).is_none());
    }

    #[test]
    fn daemon_build_is_none_on_garbage() {
        assert!(parse_daemon_build("not json").is_none());
        assert!(parse_daemon_build(r#"{"unrelated":true}"#).is_none());
    }

    #[test]
    fn built_from_sha_extracts_git_tag_and_strips_the_dirty_marker() {
        assert_eq!(built_from_sha("2.0.0 (a1b2c3d)").as_deref(), Some("a1b2c3d"));
        // `✱` marks a dirty tree, not a different commit.
        assert_eq!(
            built_from_sha("2.0.0 (a1b2c3d\u{2731})").as_deref(),
            Some("a1b2c3d")
        );
    }

    #[test]
    fn built_from_sha_is_none_for_release_and_tarball_builds() {
        assert!(built_from_sha("2.0.0 (release)").is_none());
        assert!(built_from_sha("2.0.0").is_none());
    }

    #[test]
    fn built_from_sha_reads_the_commit_a_release_build_names() {
        // A release tag names its commit since #3373. Why: #3420.
        assert_eq!(built_from_sha("5.9.1 (release d85aab9)").as_deref(), Some("d85aab9"));
    }

    #[test]
    fn binary_vs_source_passes_when_binary_was_built_from_head() {
        let c = classify_binary_vs_source(Some("a1b2c3d"), Some("a1b2c3d"));
        assert_eq!(c.status, Status::Pass, "{}", c.message);
        assert!(c.hint.is_none());
    }

    #[test]
    fn binary_vs_source_warns_naming_both_commits_when_they_differ() {
        let c = classify_binary_vs_source(Some("0ldc0de"), Some("a1b2c3d"));
        assert_eq!(c.status, Status::Warn, "{}", c.message);
        assert!(c.message.contains("0ldc0de"), "{}", c.message);
        assert!(c.message.contains("a1b2c3d"), "{}", c.message);
        assert!(
            c.hint.as_deref().unwrap().contains("cargo install --path ."),
            "fix_hint points at the reinstall: {:?}",
            c.hint
        );
    }

    #[test]
    fn binary_vs_source_not_applicable_without_a_source_tree() {
        // Homebrew users have no source tree, so this must stay silent.
        let c = classify_binary_vs_source(Some("a1b2c3d"), None);
        assert_eq!(c.status, Status::Pass, "{}", c.message);
        assert!(c.message.contains("not applicable"), "{}", c.message);
    }

    #[test]
    fn binary_vs_source_not_applicable_for_a_release_binary_in_a_source_tree() {
        // A Homebrew install beside a clone is normal.
        let c = classify_binary_vs_source(None, Some("a1b2c3d"));
        assert_eq!(c.status, Status::Pass, "{}", c.message);
        assert!(c.message.contains("not applicable"), "{}", c.message);
    }

    /// The tag holds a 7-character SHA and this repo's short form is 9. Why: #3778.
    #[test]
    fn binary_vs_source_for_a_release_tag_never_warns() {
        let at_tag = binary_vs_source("5.12.0 (release 063ce7f)", Some("063ce7f94"));
        assert_eq!(at_tag.status, Status::Pass, "{}", at_tag.message);
        assert!(at_tag.message.contains("HEAD"), "{}", at_tag.message);
        let elsewhere = binary_vs_source("5.12.0 (release 063ce7f)", Some("a1b2c3d4e"));
        assert_eq!(elsewhere.status, Status::Pass, "{}", elsewhere.message);
        assert!(elsewhere.message.contains("not applicable"), "{}", elsewhere.message);
    }

    /// Why: #3778.
    #[test]
    fn binary_vs_source_for_a_dev_build_compares_short_shas_by_prefix() {
        let same = binary_vs_source("5.12.0 (063ce7f)", Some("063ce7f94"));
        assert_eq!(same.status, Status::Pass, "{}", same.message);
        let other = binary_vs_source("5.12.0 (063ce7f)", Some("a1b2c3d4e"));
        assert_eq!(other.status, Status::Warn, "{}", other.message);
    }

    #[test]
    fn source_root_found_only_for_a_darkmux_workspace_with_git() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\".\", \"crates/darkmux-types\"]\n",
        )
        .unwrap();
        let nested = root.join("crates").join("darkmux-doctor");
        std::fs::create_dir_all(&nested).unwrap();
        assert_eq!(find_darkmux_source_root(root).as_deref(), Some(root));
        assert_eq!(find_darkmux_source_root(&nested).as_deref(), Some(root));
    }

    #[test]
    fn source_root_rejects_a_foreign_rust_checkout() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
        assert!(find_darkmux_source_root(root).is_none());
    }

    #[test]
    fn source_root_rejects_a_darkmux_tarball_with_no_git() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/darkmux-types\"]\n",
        )
        .unwrap();
        assert!(find_darkmux_source_root(root).is_none());
    }

    fn tags(entries: &[(&str, Option<&str>)]) -> RuntimeImageProbe {
        RuntimeImageProbe::Tags(
            entries
                .iter()
                .map(|(tag, label)| LocalRuntimeTag {
                    tag: tag.to_string(),
                    label: label.map(String::from),
                })
                .collect(),
        )
    }

    #[test]
    fn runtime_image_passes_when_the_label_matches_the_binary() {
        let c = classify_runtime_image_freshness(
            tags(&[("darkmux-runtime:latest", Some("2.0.0"))]),
            "2.0.0",
        );
        assert_eq!(c.status, Status::Pass, "{}", c.message);
        assert!(c.hint.is_none());
    }

    #[test]
    fn runtime_image_warns_naming_both_versions_when_the_label_is_older() {
        let c = classify_runtime_image_freshness(
            tags(&[("darkmux-runtime:latest", Some("1.18.5"))]),
            "2.0.0",
        );
        assert_eq!(c.status, Status::Warn, "{}", c.message);
        assert!(c.message.contains("1.18.5"), "{}", c.message);
        assert!(c.message.contains("2.0.0"), "{}", c.message);
        let hint = c.hint.as_deref().unwrap();
        assert!(hint.contains("docker build"), "build fix: {hint}");
        assert!(hint.contains("DARKMUX_VERSION=2.0.0"), "{hint}");
        assert!(hint.contains("docker rmi darkmux-runtime:latest"), "{hint}");
    }

    #[test]
    fn runtime_image_not_applicable_when_docker_or_the_image_is_absent() {
        let c = classify_runtime_image_freshness(
            RuntimeImageProbe::NotApplicable("`docker` not available".into()),
            "2.0.0",
        );
        assert_eq!(c.status, Status::Pass, "{}", c.message);
        assert!(c.message.contains("not applicable"), "{}", c.message);
        assert!(c.hint.is_none());
    }

    #[test]
    fn runtime_image_unlabeled_latest_warns_with_the_fix() {
        // An unlabeled image is unknown, which is not fine. Why: #2923.
        let c = classify_runtime_image_freshness(
            tags(&[("darkmux-runtime:latest", None)]),
            "3.13.0",
        );
        assert_eq!(c.status, Status::Warn, "{}", c.message);
        assert!(c.message.contains("no version label"), "{}", c.message);
        assert!(
            c.message.contains("ghcr.io/kstrat2001/darkmux-runtime:3.13.0"),
            "names what runs instead: {}",
            c.message
        );
        let hint = c.hint.as_deref().unwrap();
        assert!(
            hint.contains(
                "docker build --build-arg DARKMUX_VERSION=3.13.0 -f runtime/Dockerfile -t darkmux-runtime:latest ."
            ),
            "{hint}"
        );
    }

    #[test]
    fn runtime_image_other_unlabeled_tags_are_listed_not_warned() {
        // A renamed stale image runs only when named, and naming it is refused.
        let c = classify_runtime_image_freshness(
            tags(&[
                ("darkmux-runtime:stale-pre-3.13", None),
                ("darkmux-runtime:4.0-rc", Some("4.0.0")),
            ]),
            "3.13.0",
        );
        assert_eq!(c.status, Status::Pass, "{}", c.message);
        assert!(c.message.contains("darkmux-runtime:stale-pre-3.13"), "{}", c.message);
        assert!(
            !c.message.contains("4.0-rc"),
            "a labeled side-by-side tag is not noise: {}",
            c.message
        );
    }

    #[test]
    fn runtime_image_probe_parses_listing_and_pairs_labels_in_order() {
        let tags = parse_runtime_image_tags(
            "darkmux-runtime:latest\ndarkmux-runtime:<none>\ndarkmux-runtime:4.0-rc\n",
        );
        assert_eq!(tags, vec!["darkmux-runtime:latest", "darkmux-runtime:4.0-rc"]);
        let paired = pair_runtime_image_labels(&tags, "\n3.13.0\n").unwrap();
        assert_eq!(paired[0].label, None);
        assert_eq!(paired[1].label.as_deref(), Some("3.13.0"));
        assert!(pair_runtime_image_labels(&tags, "3.13.0\n").is_none());
    }

    /// Why: #3552.
    #[test]
    fn runtime_image_probe_commands_print_what_the_parsers_read() {
        let args = |cmd: std::process::Command| -> Vec<String> {
            cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect()
        };
        assert_eq!(
            args(runtime_image_list_command()),
            vec!["images", "darkmux-runtime", "--format", "{{.Repository}}:{{.Tag}}"]
        );
        let tags = vec!["darkmux-runtime:latest".to_string(), "darkmux-runtime:4.0-rc".to_string()];
        assert_eq!(
            args(runtime_image_labels_command(&tags)),
            vec![
                "image",
                "inspect",
                "--format",
                "{{index .Config.Labels \"org.opencontainers.image.version\"}}",
                "--",
                "darkmux-runtime:latest",
                "darkmux-runtime:4.0-rc",
            ]
        );
    }


    fn cache_stamp(version: &str, image_id: Option<&str>) -> darkmux_crew::dispatch_internal::RuntimeBinaryStamp {
        darkmux_crew::dispatch_internal::RuntimeBinaryStamp {
            version: version.to_string(),
            image_id: image_id.map(String::from),
        }
    }

    #[test]
    fn a_runtime_binary_cache_stamped_for_another_build_warns_and_names_both() {
        let c = classify_runtime_binary_cache(true, Some(cache_stamp("3.5.0", None)), "3.6.0");
        assert_eq!(c.status, Status::Warn, "{}", c.message);
        assert!(c.message.contains("3.5.0") && c.message.contains("3.6.0"), "{}", c.message);
        assert!(c.hint.is_some(), "and says what to do about it");
    }

    #[test]
    fn a_matching_or_absent_runtime_binary_cache_passes() {
        assert_eq!(
            classify_runtime_binary_cache(true, Some(cache_stamp("3.6.0", None)), "3.6.0").status,
            Status::Pass
        );
        let none = classify_runtime_binary_cache(false, None, "3.6.0");
        assert_eq!(none.status, Status::Pass, "{}", none.message);
        assert!(none.message.contains("no cached runtime binary"), "{}", none.message);
    }

    /// Why: #2386.
    #[test]
    fn a_matching_runtime_binary_cache_names_its_image_id_when_known() {
        let c = classify_runtime_binary_cache(true, Some(cache_stamp("3.6.0", Some("sha256:aaa"))), "3.6.0");
        assert_eq!(c.status, Status::Pass);
        assert!(c.message.contains("sha256:aaa"), "{}", c.message);
    }

    /// The file is there but unstamped, so "no binary" would contradict the disk. Why: #2386.
    #[test]
    fn an_unstamped_cached_binary_is_worded_differently_from_no_binary_at_all() {
        let absent = classify_runtime_binary_cache(false, None, "3.6.0");
        let unstamped = classify_runtime_binary_cache(true, None, "3.6.0");
        assert_eq!(absent.status, Status::Pass);
        assert_eq!(unstamped.status, Status::Pass);
        assert!(absent.message.contains("no cached runtime binary"), "{}", absent.message);
        assert!(
            !unstamped.message.contains("no cached runtime binary"),
            "an unstamped binary is not the same as no binary: {}",
            unstamped.message
        );
        assert!(unstamped.message.contains("predates"), "{}", unstamped.message);
        assert_ne!(absent.message, unstamped.message);
    }

    #[test]
    fn staleness_checks_never_fail_only_warn() {
        // An older daemon or image can be a deliberate choice, so these never fail.
        let all = [
            classify_daemon_freshness(modern("old", 1000), "new", Some(2000)),
            classify_daemon_freshness(modern("same", 1000), "same", Some(2000)),
            classify_binary_vs_source(Some("0ldc0de"), Some("a1b2c3d")),
            classify_runtime_image_freshness(tags(&[("darkmux-runtime:latest", Some("1.0.0"))]), "2.0.0"),
            classify_runtime_binary_cache(true, Some(cache_stamp("1.0.0", None)), "2.0.0"),
        ];
        for c in all {
            assert_ne!(c.status, Status::Fail, "{} must never fail", c.name);
        }
    }


    fn write_installed_skill(target: &std::path::Path, name: &str, body: &str) {
        let dir = target.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), body).unwrap();
    }

    fn embedded(name: &str, content: &str) -> EmbeddedSkill {
        EmbeddedSkill {
            name: name.to_string(),
            content: content.to_string(),
        }
    }

    #[test]
    fn skills_freshness_passes_when_all_match() {
        let tmp = tempfile::TempDir::new().unwrap();
        let target = tmp.path().to_path_buf();
        write_installed_skill(&target, "darkmux-alpha", "body-a");
        write_installed_skill(&target, "darkmux-beta", "body-b");
        let embedded_set = vec![embedded("darkmux-alpha", "body-a"), embedded("darkmux-beta", "body-b")];

        let c = check_installed_skills_freshness(&[target], &embedded_set);
        assert_eq!(c.status, Status::Pass, "{}", c.message);
        assert!(c.hint.is_none());
        assert!(c.message.contains("2 up to date"), "{}", c.message);
    }

    #[test]
    fn skills_freshness_warns_when_a_file_differs() {
        let tmp = tempfile::TempDir::new().unwrap();
        let target = tmp.path().to_path_buf();
        write_installed_skill(&target, "darkmux-alpha", "body-a");
        write_installed_skill(&target, "darkmux-beta", "OLD-body-b");
        let embedded_set = vec![embedded("darkmux-alpha", "body-a"), embedded("darkmux-beta", "body-b")];

        let c = check_installed_skills_freshness(&[target], &embedded_set);
        assert_eq!(c.status, Status::Warn, "{}", c.message);
        assert!(c.message.contains("darkmux-beta"), "{}", c.message);
        assert!(
            c.hint.as_deref().unwrap().contains("darkmux init"),
            "fix_hint points at the refresh command: {:?}",
            c.hint
        );
    }

    #[test]
    fn skills_freshness_ignores_non_darkmux_dirs_entirely() {
        let tmp = tempfile::TempDir::new().unwrap();
        let target = tmp.path().to_path_buf();
        write_installed_skill(&target, "darkmux-alpha", "body-a");
        // Not one darkmux ships, so the check must not see it.
        write_installed_skill(&target, "my-personal-skill", "user-owned content");
        let embedded_set = vec![embedded("darkmux-alpha", "body-a")];

        let c = check_installed_skills_freshness(&[target], &embedded_set);
        assert_eq!(c.status, Status::Pass, "{}", c.message);
        assert!(
            !c.message.contains("my-personal-skill"),
            "non-darkmux entries are never reported: {}",
            c.message
        );
    }

    #[test]
    fn skills_freshness_informational_when_embedded_not_installed() {
        let tmp = tempfile::TempDir::new().unwrap();
        let target = tmp.path().to_path_buf();
        write_installed_skill(&target, "darkmux-alpha", "body-a");
        // Not installed is a minimal install, not drift.
        let embedded_set = vec![embedded("darkmux-alpha", "body-a"), embedded("darkmux-beta", "body-b")];

        let c = check_installed_skills_freshness(&[target], &embedded_set);
        assert_eq!(c.status, Status::Pass, "{}", c.message);
        assert!(c.hint.is_none());
        assert!(
            c.message.contains("embedded but not installed") && c.message.contains("darkmux-beta"),
            "the not-installed skill is noted informationally: {}",
            c.message
        );
    }

    #[test]
    fn openai_base_url_classify_covers_unset_match_and_divergence() {
        let lms = "http://localhost:1234";
        let (s, _, h) = classify_openai_base_url(None, lms);
        assert_eq!(s, Status::Pass);
        assert!(h.is_none());
        let (s, _, h) = classify_openai_base_url(Some("http://localhost:1234/v1"), lms);
        assert_eq!(s, Status::Pass, "matching endpoint (modulo /v1) must pass");
        assert!(h.is_none());
        let (s, _, _) = classify_openai_base_url(Some("http://localhost:1234/"), lms);
        assert_eq!(s, Status::Pass);
        // Exercises the second trim.
        let (s, _, _) = classify_openai_base_url(Some("http://localhost:1234/v1/"), lms);
        assert_eq!(s, Status::Pass);
        let (s, msg, h) = classify_openai_base_url(Some("https://api.openai.com/v1"), lms);
        assert_eq!(s, Status::Warn, "a non-darkmux endpoint must warn (#5)");
        assert!(msg.contains("api.openai.com"));
        assert!(h.unwrap().contains("OPENAI_BASE_URL"));
    }

    fn check(name: &str, status: Status) -> Check {
        Check {
            name: name.into(),
            status,
            message: "x".into(),
            hint: None,
        }
    }


    #[test]
    fn docker_status_ready_passes_no_hint() {
        use darkmux_crew::dispatch_internal::DockerRuntimeStatus;
        let c = docker_status_to_check(DockerRuntimeStatus::Ready);
        assert_eq!(c.status, Status::Pass);
        assert!(c.message.contains("internal runtime ready"), "{}", c.message);
        assert!(c.hint.is_none());
    }

    #[test]
    fn docker_status_binary_missing_warns_not_fails() {
        // Never Fail: an operator who runs no dispatches needs no Docker.
        use darkmux_crew::dispatch_internal::DockerRuntimeStatus;
        let c = docker_status_to_check(DockerRuntimeStatus::BinaryMissing);
        assert_eq!(c.status, Status::Warn);
        let hint = c.hint.unwrap();
        assert!(hint.contains("Install Docker Desktop"));
        // The `sandbox` row names the way without Docker, and only where one runs: #3112.
        assert!(!hint.contains("another sandbox") && !hint.contains("seatbelt"), "{hint}");
    }

    #[test]
    fn docker_status_image_missing_warns_with_build_cmd() {
        use darkmux_crew::dispatch_internal::DockerRuntimeStatus;
        let c = docker_status_to_check(DockerRuntimeStatus::ImageMissing);
        assert_eq!(c.status, Status::Warn);
        // Dispatch skips an unlabeled image, so the build fix stamps it: #2923.
        assert!(c.hint.unwrap().contains(&format!(
            "docker build --build-arg DARKMUX_VERSION={} -f runtime/Dockerfile -t darkmux-runtime:latest .",
            env!("CARGO_PKG_VERSION")
        )));
    }

    #[test]
    fn docker_status_refused_image_says_refused_not_will_pull() {
        // Dispatch refuses it, so doctor must not promise a pull: #2923.
        use darkmux_crew::dispatch_internal::DockerRuntimeStatus;
        let c = docker_status_to_check(DockerRuntimeStatus::ImageRefused(
            "refusing to dispatch: runtime image `x` was built for darkmux 1.0.0".into(),
        ));
        assert_eq!(c.status, Status::Warn);
        assert!(c.message.contains("will be refused"), "{}", c.message);
        assert!(!c.message.contains("will pull"), "{}", c.message);
        assert!(c.hint.unwrap().contains("built for darkmux 1.0.0"));
    }

    #[test]
    fn docker_status_daemon_unreachable_warns() {
        use darkmux_crew::dispatch_internal::DockerRuntimeStatus;
        let c = docker_status_to_check(DockerRuntimeStatus::DaemonUnreachable("x".into()));
        assert_eq!(c.status, Status::Warn);
        assert!(c.hint.unwrap().contains("Start Docker Desktop"));
    }

    #[test]
    fn docker_status_probe_error_warns_no_hint() {
        use darkmux_crew::dispatch_internal::DockerRuntimeStatus;
        let c = docker_status_to_check(DockerRuntimeStatus::ProbeError("boom".into()));
        assert_eq!(c.status, Status::Warn);
        assert!(c.message.contains("boom"), "{}", c.message);
        assert!(c.hint.is_none());
    }


    #[test]
    fn ram_headroom_pass_when_real_budget_at_or_above_pass_threshold() {
        // 25 + 12 - 2 = 35 GB of real headroom (reclaimable + resident - safety): #67.
        let c = classify_ram_headroom(25, 12.0, 2);
        assert_eq!(c.status, Status::Pass);
        assert!(c.message.contains("35 GB available"));
        assert!(c.message.contains("resident"));
    }

    #[test]
    fn ram_headroom_warn_on_32gb_tier_with_20b_resident() {
        // 7 + 12 - 2 = 17 GB: the loaded model counts as headroom. Why: #67.
        let c = classify_ram_headroom(7, 12.0, 2);
        assert_eq!(c.status, Status::Warn);
        assert!(c.message.contains("17 GB available"));
        assert!(c.message.contains("12 GB resident"));
    }

    #[test]
    fn ram_headroom_fail_when_real_budget_below_warn_threshold() {
        // 8 - 2 = 6 GB.
        let c = classify_ram_headroom(8, 0.0, 2);
        assert_eq!(c.status, Status::Fail);
        assert!(c.message.contains("may swap"));
        assert!(c.message.contains("no model resident"));
    }

    #[test]
    fn ram_headroom_no_negative_real_budget() {
        // Floors at 0 rather than wrapping.
        let c = classify_ram_headroom(0, 0.0, 2);
        assert_eq!(c.status, Status::Fail);
        assert!(c.message.contains("0 GB available"));
    }

    #[test]
    fn ram_headroom_treats_already_loaded_model_as_part_of_budget() {
        // Why: #67.
        let with_model = classify_ram_headroom(7, 12.0, 2);
        let no_model = classify_ram_headroom(7, 0.0, 2);
        // 7 + 12 − 2 = 17 (Warn) vs 7 − 2 = 5 (Fail)
        assert_eq!(with_model.status, Status::Warn);
        assert_eq!(no_model.status, Status::Fail);
    }


    fn pending(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    /// An unsized model counts as 0 GB, so a passing figure is only a lower bound. Why: #3780.
    #[test]
    fn load_projection_warns_when_a_model_could_not_be_sized() {
        let unsized_one = pending(&["some-model (size unknown)"]);
        let c = load_projection_verdict(5.0, 0.0, &unsized_one, "deep", 1);
        assert_eq!(c.status, Status::Warn, "{}", c.message);
        assert!(c.message.contains("could not size 1 model"), "{}", c.message);
        assert!(c.hint.is_some());
        let sized = pending(&["google/gemma-3-4b ~3.0 GB"]);
        assert_eq!(load_projection_verdict(8.0, 3.0, &sized, "balanced", 0).status, Status::Pass);
        let over = pending(&["compactor ~8.0 GB", "other (size unknown)"]);
        assert_eq!(load_projection_verdict(4.0, 8.0, &over, "balanced", 1).status, Status::Fail);
    }

    #[test]
    fn load_projection_pass_when_reclaimable_covers_unloaded_plus_safety() {
        // 8 - 3 = 5 GB left, over the 2 GB safety.
        let c = classify_load_projection(
            8.0,
            3.0,
            &pending(&["google/gemma-3-4b ~3.0 GB"]),
            "balanced",
        );
        assert_eq!(c.status, Status::Pass);
        assert!(c.message.contains("`balanced`"));
        assert!(c.message.contains("google/gemma-3-4b ~3.0 GB"));
    }

    #[test]
    fn load_projection_warn_when_load_eats_into_safety_margin() {
        // 8 - 7 = 1 GB left, under the 2 GB safety.
        let c = classify_load_projection(8.0, 7.0, &pending(&["big/model ~7.0 GB"]), "deep");
        assert_eq!(c.status, Status::Warn);
        assert!(c.message.contains("safety margin"));
    }

    #[test]
    fn load_projection_fail_when_load_exceeds_reclaimable() {
        let c = classify_load_projection(4.0, 8.0, &pending(&["compactor ~8.0 GB"]), "balanced");
        assert_eq!(c.status, Status::Fail);
        assert!(c.message.contains("swap or OOM"));
        assert!(c
            .hint
            .as_deref()
            .unwrap_or("")
            .contains("smaller compactor"));
    }

    #[test]
    fn load_projection_includes_unknown_size_models_in_summary() {
        let c = classify_load_projection(
            10.0,
            3.0,
            &pending(&["google/gemma-3-4b ~3.0 GB", "fresh-download (size unknown)"]),
            "balanced",
        );
        assert_eq!(c.status, Status::Pass);
        assert!(c.message.contains("size unknown"));
    }

    #[test]
    fn worst_status_promotes_correctly() {
        let r = DoctorReport {
            checks: vec![check("a", Status::Pass), check("b", Status::Pass)],
        };
        assert_eq!(r.worst_status(), Status::Pass);

        let r = DoctorReport {
            checks: vec![check("a", Status::Pass), check("b", Status::Warn)],
        };
        assert_eq!(r.worst_status(), Status::Warn);

        let r = DoctorReport {
            checks: vec![
                check("a", Status::Warn),
                check("b", Status::Fail),
                check("c", Status::Pass),
            ],
        };
        assert_eq!(r.worst_status(), Status::Fail);
    }

    #[test]
    fn counts_match_checks() {
        let r = DoctorReport {
            checks: vec![
                check("a", Status::Pass),
                check("b", Status::Pass),
                check("c", Status::Warn),
                check("d", Status::Fail),
            ],
        };
        assert_eq!(r.pass_count(), 2);
        assert_eq!(r.warn_count(), 1);
        assert_eq!(r.fail_count(), 1);
    }

    #[test]
    fn first_line_works() {
        assert_eq!(first_line("foo\nbar"), "foo");
        assert_eq!(first_line(""), "");
        assert_eq!(first_line("just one"), "just one");
    }

    #[test]
    fn which_finds_real_binary() {
        assert!(which("sh").is_some());
    }

    #[test]
    fn which_rejects_garbage() {
        assert!(which("definitely-not-a-real-binary-zzzz").is_none());
    }

    /// `run()` walks the state roots, so an unpinned `DARKMUX_HOME` would scan the developer's own: #2452.
    fn with_isolated_darkmux_home<T>(f: impl FnOnce() -> T) -> T {
        let tmp = tempfile::tempdir().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe { std::env::set_var("DARKMUX_HOME", tmp.path()) };
        let out = f();
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
        out
    }

    fn materialized(json: &str) -> darkmux_types::ProfileRegistry {
        let mut r: darkmux_types::ProfileRegistry = serde_json::from_str(json).unwrap();
        r.materialize_endpoints();
        r
    }

    /// The registry `init` ships passes the endpoints row as it is. Why: #4010.
    #[test]
    fn the_shipped_sample_endpoint_is_not_a_problem() {
        let r = materialized(include_str!("../../../profiles.example.json"));
        let c = endpoints_status(&r, &[], &mut no_spend, REGISTRY);
        assert_eq!(c.status, Status::Pass, "{c:?}");
        assert!(c.message.contains("`azure-openai`: a sample, not filled in"), "{}", c.message);
    }

    /// Why: #3397.
    #[test]
    fn an_endpoint_that_does_not_say_which_machine_serves_it_warns() {
        let r = materialized(
            r#"{"profiles":{"p":{"models":[{"id":"flint","endpoint":"studio"}]}},
                "endpoints":{"studio":{"url":"http://studio.local:8080/v1"},
                             "here":{"url":"http://127.0.0.1:8081/v1","hardware":"submitting-machine"},
                             "claude":{"url":"https://api.anthropic.com/v1"},
                             "lms":{"managed":"lmstudio"}}}"#,
        );
        let c = endpoints_status(&r, &[], &mut no_spend, REGISTRY);
        assert_eq!(c.status, Status::Warn, "{}", c.message);
        assert!(c.message.contains("`endpoints.studio` is not declared"), "{}", c.message);
        assert!(!c.message.contains("`endpoints.here`") && !c.message.contains("`endpoints.claude`"), "{}", c.message);
        let hint = c.hint.unwrap_or_default();
        assert!(hint.contains(r#""hardware": "submitting-machine""#) && hint.contains(r#""unknown""#), "{hint}");
        assert!(hint.contains("`endpoints.studio`") && !hint.contains("endpoints.here"), "{hint}");
        for line in [
            "`studio`: unmanaged, studio.local:8080, hardware undeclared",
            "`here`: unmanaged, 127.0.0.1:8081, hardware submitting-machine",
            "`claude`: unmanaged, api.anthropic.com (Anthropic API, hardware unknown)",
        ] {
            assert!(c.message.contains(line), "{line}: {}", c.message);
        }
        let declared = materialized(
            r#"{"profiles":{"p":{"models":[{"id":"flint","endpoint":"studio"}]}},
                "endpoints":{"studio":{"url":"http://studio.local:8080/v1","hardware":"unknown"}}}"#,
        );
        assert_eq!(endpoints_status(&declared, &[], &mut no_spend, REGISTRY).status, Status::Pass);
        let typo = materialized(
            r#"{"profiles":{"p":{"models":[{"id":"flint","endpoint":"studio"}]}},
                "endpoints":{"studio":{"url":"http://studio.local:8080/v1","hardware":"another-machine"}}}"#,
        );
        let c = endpoints_status(&typo, &[], &mut no_spend, REGISTRY);
        assert_eq!(c.status, Status::Fail, "{}", c.message);
        assert!(c.message.contains("`another-machine`") && c.message.contains("endpoints.studio.hardware"), "{}", c.message);
        // Why: #3833 (contract 9).
        let prefill = materialized(
            r#"{"profiles":{"p":{"models":[{"id":"flint","endpoint":"studio"}]}},
                "endpoints":{"studio":{"url":"http://studio.local:8080/v1","hardware":"unknown","assistant_prefill":"resumes"}}}"#,
        );
        let c = endpoints_status(&prefill, &[], &mut no_spend, REGISTRY);
        assert_eq!(c.status, Status::Fail, "{}", c.message);
        assert!(c.message.contains("`resumes`") && c.message.contains("endpoints.studio.assistant_prefill"), "{}", c.message);
    }

    /// Why: #3448.
    #[test]
    fn a_tensorfold_endpoint_is_labeled_and_bad_engine_args_fail() {
        let ok = materialized(
            r#"{"profiles":{"p":{"models":[{"id":"TensorFold/m","n_ctx":8,"endpoint":"tf","engine_args":["--drafter","z/d"]}]}},
                "endpoints":{"tf":{"managed":"tensorfold","port":8091}}}"#,
        );
        let c = endpoints_status(&ok, &[], &mut no_spend, REGISTRY);
        assert_eq!(c.status, Status::Pass, "{}", c.message);
        assert!(c.message.contains("`tf`: managed (tensorfold, port 8091; darkmux starts its server"), "{}", c.message);
        let bad = materialized(
            r#"{"profiles":{"p":{"models":[{"id":"TensorFold/m","n_ctx":8,"endpoint":"tf","engine_args":["--host","0.0.0.0"]}]}},
                "endpoints":{"tf":{"managed":"tensorfold","port":8091}}}"#,
        );
        let c = endpoints_status(&bad, &[], &mut no_spend, REGISTRY);
        assert_eq!(c.status, Status::Fail, "{}", c.message);
        assert!(c.message.contains("profiles.p.models[0].engine_args") && c.message.contains("--host"), "{}", c.message);
    }

    #[test]
    fn an_identifier_equal_to_the_model_key_fails() {
        let bad = materialized(r#"{"profiles":{"p":{"models":[{"id":"phi-4","n_ctx":8,"identifier":"phi-4"}]}}}"#);
        let c = endpoints_status(&bad, &[], &mut no_spend, REGISTRY);
        assert_eq!(c.status, Status::Fail, "{}", c.message);
        assert!(c.message.contains("profiles.p.models[0].identifier") && c.message.contains("`phi-4`"), "{}", c.message);
        let ok = materialized(r#"{"profiles":{"p":{"models":[{"id":"phi-4","n_ctx":8,"identifier":"darkmux:phi-4"}]}}}"#);
        assert_eq!(endpoints_status(&ok, &[], &mut no_spend, REGISTRY).status, Status::Pass);
        // Any explicit identifier on a variant id fails, with the fix.
        let variant = materialized(r#"{"profiles":{"p":{"models":[{"id":"q@4bit","n_ctx":8,"identifier":"darkmux:coder"}]}}}"#);
        let c = endpoints_status(&variant, &[], &mut no_spend, REGISTRY);
        assert_eq!(c.status, Status::Fail, "{}", c.message);
        assert!(c.message.contains("profiles.p.models[0].identifier") && c.message.contains("Drop the identifier"), "{}", c.message);
    }

    #[test]
    fn a_darkmux_identifier_shared_by_two_models_fails() {
        let bad = materialized(
            r#"{"profiles":{"p":{"models":[{"id":"old","n_ctx":8,"identifier":"darkmux:coder"},{"id":"new","n_ctx":8,"identifier":"darkmux:coder"}]}}}"#,
        );
        let c = endpoints_status(&bad, &[], &mut no_spend, REGISTRY);
        assert_eq!(c.status, Status::Fail, "{}", c.message);
        assert!(c.message.contains("profiles.p.models[1].identifier") && c.message.contains("`darkmux:coder`"), "{}", c.message);
    }

    /// Why: #3453.
    #[test]
    fn a_flint_endpoint_is_labeled_and_a_second_one_fails() {
        let one = materialized(
            r#"{"profiles":{"p":{"models":[{"id":"flint-int4","n_ctx":8,"endpoint":"fl"}]}},
                "endpoints":{"fl":{"managed":"flint","port":8092}}}"#,
        );
        let c = endpoints_status(&one, &[], &mut no_spend, REGISTRY);
        assert_eq!(c.status, Status::Pass, "{}", c.message);
        assert!(c.message.contains("`fl`: managed (flint, port 8092; darkmux starts rec's server"), "{}", c.message);
        let two = materialized(
            r#"{"profiles":{"p":{"models":[{"id":"flint-int4","n_ctx":8,"endpoint":"fl"}]}},
                "endpoints":{"fl":{"managed":"flint","port":8092},"fl2":{"managed":"flint","port":8093}}}"#,
        );
        let c = endpoints_status(&two, &[], &mut no_spend, REGISTRY);
        assert_eq!(c.status, Status::Fail, "{}", c.message);
        assert!(c.message.contains("endpoints.fl2.managed") && c.message.contains("single-instance"), "{}", c.message);
    }

    #[test]
    fn two_engine_endpoints_on_one_port_fail_naming_both() {
        let r = materialized(
            r#"{"profiles":{"p":{"models":[{"id":"m","n_ctx":8,"endpoint":"tf"}]}},
                "endpoints":{"tf":{"managed":"tensorfold","port":8091},"tf2":{"managed":"tensorfold","port":8091}}}"#,
        );
        let c = endpoints_status(&r, &[], &mut no_spend, REGISTRY);
        assert_eq!(c.status, Status::Fail, "{}", c.message);
        assert!(c.message.contains("endpoints.tf2.port") && c.message.contains("`endpoints.tf`"), "{}", c.message);
        let one = materialized(
            r#"{"profiles":{"p":{"models":[{"id":"m","n_ctx":8,"endpoint":"tf"}]}},
                "endpoints":{"tf":{"managed":"tensorfold","port":1234}}}"#,
        );
        let lms = darkmux_types::config_enum::PortOwner { port: 1234, owner: "LM Studio's (`lmstudio_url`)".into() };
        let c = endpoints_status(&one, &[lms], &mut no_spend, REGISTRY);
        assert_eq!(c.status, Status::Fail, "{}", c.message);
        assert!(c.message.contains("endpoints.tf.port") && c.message.contains("LM Studio"), "{}", c.message);
    }

    /// The URL may carry a credential, so it is never echoed. Why: #3397, #3399.
    #[test]
    fn misplaced_hardware_and_an_unreadable_host_fail() {
        let r = materialized(
            r#"{"profiles":{"p":{"models":[{"id":"g","endpoint":"oa"}]}},
                "endpoints":{"oa":{"url":"https://api.openai.com/v1","hardware":"submitting-machine"},
                             "lms":{"managed":"lmstudio","hardware":"unknown"},
                             "spoof":{"url":"https://tok@api%2eanthropic.com/v1"}}}"#,
        );
        let c = endpoints_status(&r, &[], &mut no_spend, REGISTRY);
        assert_eq!(c.status, Status::Fail, "{}", c.message);
        for needle in ["endpoints.oa.hardware", "endpoints.lms.hardware", "endpoints.spoof.url", "percent-encoded"] {
            assert!(c.message.contains(needle), "{needle}: {}", c.message);
        }
        assert!(!c.message.contains("tok@") && !c.hint.clone().unwrap_or_default().contains("tok@"), "{}", c.message);
        assert!(c.hint.unwrap_or_default().contains("`endpoints.spoof.url`: valid"), "the fix names the key");
    }

    /// Why: #3793.
    #[test]
    fn a_password_in_an_endpoint_url_is_named_with_the_safer_place_and_never_shown() {
        let endpoints = |url: &str| {
            materialized(&format!(
                r#"{{"profiles":{{"p":{{"models":[{{"id":"g","endpoint":"proxy"}}]}}}},
                    "endpoints":{{"proxy":{{"url":"{url}","hardware":"unknown"}}}}}}"#
            ))
        };
        let c = endpoints_status(&endpoints("https://kain:s3cret@proxy.example/v1"), &[], &mut no_spend, REGISTRY);
        assert_eq!(c.status, Status::Pass, "{}", c.message);
        assert!(c.message.contains("HTTP Basic") && c.message.contains("plain text") && c.message.contains("`auth`"), "{}", c.message);
        assert!(!c.message.contains("s3cret") && !c.message.contains("kain"), "{}", c.message);
        let c = endpoints_status(&endpoints("https://proxy.example/v1"), &[], &mut no_spend, REGISTRY);
        assert!(c.message.contains("no auth header") && !c.message.contains("plain text"), "{}", c.message);
    }

    /// That layer neither caches nor reports caching, so every turn pays full input price. Why: #3173.
    #[test]
    fn an_uncached_claude_endpoint_warns_with_the_edit() {
        let mut no_spend = |_: &darkmux_crew::budget::EndpointBudget| Vec::new();
        let uncached = materialized(
            r#"{"profiles":{"p":{"models":[{"id":"claude-sonnet-5-5","endpoint":"claude"}]}},
                "endpoints":{"claude":{"url":"https://api.anthropic.com/v1","auth":{"type":"bearer","keychain":"k"}},
                             "haiku":{"url":"https://api.anthropic.com/v1/","dialect":"chat-completions"},
                             "opus":{"url":"https://api.anthropic.com/v1","dialect":"chat-completions-max-tokens"},
                             "grok":{"url":"https://api.x.ai/v1"}}}"#,
        );
        let c = endpoints_status(&uncached, &[], &mut no_spend, REGISTRY);
        assert_eq!(c.status, Status::Warn, "{}", c.message);
        let hint = c.hint.unwrap_or_default();
        assert!(hint.contains(r#""dialect": "messages""#), "the exact edit: {hint}");
        assert!(hint.contains("endpoints.haiku") && hint.contains("endpoints.opus"), "names each declared one: {hint}");
        assert!(!hint.contains("endpoints.claude"), "no dialect speaks messages on its own: {hint}");
        assert!(!hint.contains("grok"), "another host is not a Claude endpoint: {hint}");
        assert!(c.message.contains("does not cache"), "{}", c.message);
        let cached = materialized(
            r#"{"profiles":{"p":{"models":[{"id":"claude-sonnet-5-5","endpoint":"claude"}]}},
                "endpoints":{"claude":{"url":"https://api.anthropic.com/v1","dialect":"messages"},
                             "grok":{"url":"https://api.x.ai/v1"}}}"#,
        );
        let c = endpoints_status(&cached, &[], &mut no_spend, REGISTRY);
        assert_eq!((c.status, c.hint), (Status::Pass, None), "{}", c.message);
    }

    /// Why: #316.
    #[test]
    fn models_loaded_is_not_applicable_on_an_engine_that_does_not_report_it() {
        let unreported: anyhow::Error =
            darkmux_profiles::engine::NotReported { engine: "mlx".into(), question: "which models it has loaded" }.into();
        let c = models_loaded_status(Err(unreported), None);
        assert_eq!(
            (c.status, c.message.as_str()),
            (Status::Pass, "(not applicable: mlx does not report which models it has loaded)")
        );
        let c = models_loaded_status(Err(anyhow::anyhow!("lms: connection refused")), None);
        assert_eq!(c.status, Status::Warn, "{}", c.message);
    }

    #[test]
    fn models_loaded_names_each_loaded_model_and_warns_when_none_are() {
        let c = models_loaded_status(Ok(vec![lm("darkmux:qwen", "qwen"), lm("gemma", "gemma")]), None);
        assert_eq!(
            (c.status, c.message.as_str(), c.hint),
            (Status::Pass, "2 model(s) loaded: darkmux:qwen, gemma", None)
        );
        let c = models_loaded_status(Ok(Vec::new()), None);
        assert_eq!((c.status, c.message.as_str()), (Status::Warn, "no models loaded in LMStudio"));
        assert!(c.hint.as_deref().is_some_and(|h| h.contains("darkmux dispatch")), "{:?}", c.hint);
    }

    /// darkmux never dispatches to a copy it did not load (contract 4).
    #[test]
    fn models_loaded_does_not_pass_on_user_copies_and_gives_the_namespaced_load() {
        let reg = materialized(r#"{"profiles":{"p":{"models":[{"id":"qwen","n_ctx":32768}]}},"default_profile":"p"}"#);
        let exact = "lms load qwen --context-length 32768 --identifier darkmux:qwen";
        let c = models_loaded_status(Ok(vec![lm("gemma", "gemma"), lm("qwen", "qwen")]), Some(&reg));
        assert_eq!(c.status, Status::Warn, "{}", c.message);
        assert!(c.message.contains("gemma, qwen") && c.message.contains("none"), "{}", c.message);
        assert!(c.hint.as_deref().is_some_and(|h| h.contains(exact)), "{:?}", c.hint);
        let c = models_loaded_status(Ok(Vec::new()), Some(&reg));
        assert!(c.hint.as_deref().is_some_and(|h| h.contains(exact)), "{:?}", c.hint);
        let c = models_loaded_status(Ok(Vec::new()), None);
        let hint = c.hint.unwrap_or_default();
        assert!(hint.contains("--identifier darkmux:<model-key>") && hint.contains("darkmux dispatch"), "{hint}");
        // A default model darkmux does not load on LM Studio gets no `lms load`.
        let remote = materialized(
            r#"{"profiles":{"p":{"models":[{"id":"qwen","n_ctx":32768,"endpoint":"far"}]}},"default_profile":"p",
                "endpoints":{"far":{"url":"http://10.0.0.2:1234/v1"}}}"#,
        );
        let hint = models_loaded_status(Ok(Vec::new()), Some(&remote)).hint.unwrap_or_default();
        assert!(hint.contains("<model-key>") && !hint.contains("lms load qwen"), "{hint}");
        // A profile's explicit `identifier` opt-out is darkmux's own load.
        let opt = materialized(r#"{"profiles":{"p":{"models":[{"id":"qwen","n_ctx":32768,"identifier":"mine"}]}}}"#);
        let c = models_loaded_status(Ok(vec![lm("mine", "qwen")]), Some(&opt));
        assert_eq!(c.status, Status::Pass, "{}", c.message);
    }

    #[test]
    fn the_default_engine_row_passes_or_fails_with_the_fix() {
        use darkmux_types::config_access::Source;
        use darkmux_types::default_engine::resolve;
        let reg = materialized(
            r#"{"profiles":{"p":{"models":[{"id":"m"}]}},"endpoints":{"mlx":{"url":"http://127.0.0.1:8080/v1"}}}"#,
        );
        let row = |raw: &str, source, answers| default_engine_status(resolve(raw, source, &reg), source, answers);
        let c = row("lmstudio", Source::BuiltIn, None);
        assert_eq!((c.status, c.message.as_str(), c.hint), (Status::Pass, "lmstudio (built-in)", None));
        let c = row("mlx", Source::Config, Some(Ok(3)));
        assert_eq!(c.status, Status::Pass);
        assert_eq!(
            c.message,
            "endpoint `mlx` (via config.default_engine): answers, and would serve 3 model(s); it does not report \
             which it holds"
        );
        let c = row("mlx", Source::Config, Some(Err("mlx: GET http://127.0.0.1:8080/v1/models: refused".into())));
        assert_eq!(c.status, Status::Fail);
        assert!(c.message.starts_with("endpoint `mlx` (via config.default_engine) does not answer: mlx: GET"), "{}", c.message);
        assert!(c.hint.unwrap_or_default().contains("never starts one"));
        let c = row("mxl", Source::Env, None);
        assert_eq!(c.status, Status::Fail);
        assert!(c.message.starts_with("env var DARKMUX_DEFAULT_ENGINE: `mxl` is neither"), "{}", c.message);
        assert!(c.message.contains("the closest is `mlx`"), "{}", c.message);
        assert!(c.hint.unwrap_or_default().contains("unset DARKMUX_DEFAULT_ENGINE"));
    }

    #[test]
    #[serial_test::serial]
    fn the_uncached_claude_hint_names_the_loaded_registry_file() {
        let (_g, path) = ConfigPathGuard::at_tempfile("profiles.json");
        std::fs::write(
            &path,
            r#"{"profiles":{"p":{"models":[{"id":"claude-sonnet-5-5","endpoint":"claude"}]}},
                "endpoints":{"claude":{"url":"https://api.anthropic.com/v1","dialect":"chat-completions"}}}"#,
        )
        .unwrap();
        let c = check_endpoints();
        assert_eq!(c.status, Status::Warn, "{}", c.message);
        let hint = c.hint.unwrap_or_default();
        assert!(hint.contains(&format!("`{}`", path.display())), "{hint}");
    }

    /// Ignoring a spend cap removes it, so those two fail; the others only warn. Why: #3035.
    #[test]
    fn retired_remote_env_vars_warn_naming_the_endpoint_limit() {
        for (var, field, status, verdict) in [
            ("DARKMUX_REMOTE_MAX_TOKENS_PER_STEP", "limits.tokens_per_dispatch", Status::Fail, "is refused"),
            ("DARKMUX_REMOTE_MAX_TOKENS_PER_EXECUTION", "limits.tokens_per_dispatch", Status::Fail, "is refused"),
            ("DARKMUX_REMOTE_STEP_BUDGET_POLICY", "limits.policy", Status::Warn, "is ignored"),
            ("DARKMUX_REMOTE_CONCURRENT_CAP", "limits.concurrent_calls", Status::Warn, "is ignored"),
        ] {
            let env = |k: &str| (k == var).then(|| "5".to_string());
            let c = renamed_settings_status(&env);
            assert_eq!(c.status, status, "{var}: {}", c.message);
            assert!(c.message.contains(&format!("env var {var} (5) {verdict}")), "{}", c.message);
            assert!(c.message.contains(field) && c.message.contains("endpoints.<id>"), "{}", c.message);
        }
        assert_eq!(renamed_settings_status(&|_| None).status, Status::Pass);
    }

    #[test]
    fn a_set_crew_dir_fails_naming_darkmux_home() {
        let env = |k: &str| (k == "DARKMUX_CREW_DIR").then(|| "/somewhere".to_string());
        let c = renamed_settings_status(&env);
        assert_eq!(c.status, Status::Fail, "{}", c.message);
        assert!(c.message.contains("DARKMUX_CREW_DIR") && c.message.contains("DARKMUX_HOME"), "{}", c.message);
    }

    #[test]
    fn an_ignored_leftover_warns_and_a_refused_one_still_fails() {
        let notebook = |k: &str| (k == "DARKMUX_NOTEBOOK_DIR").then(|| "/n".to_string());
        let c = renamed_settings_status(&notebook);
        assert_eq!(c.status, Status::Warn, "{}", c.message);
        assert!(c.message.contains("env var DARKMUX_NOTEBOOK_DIR (/n) is ignored"), "{}", c.message);
        let both = |k: &str| matches!(k, "DARKMUX_NOTEBOOK_DIR" | "DARKMUX_CREW_DIR").then(|| "/x".to_string());
        assert_eq!(renamed_settings_status(&both).status, Status::Fail);
    }

    const REGISTRY: &str = "the profile registry";

    fn no_spend(_: &darkmux_crew::budget::EndpointBudget) -> darkmux_crew::budget::WindowEntries {
        Vec::new()
    }

    #[test]
    fn endpoints_check_lists_each_endpoint_with_its_budget_and_window_spend() {
        let r = materialized(
            r#"{"profiles":{"p":{"models":[{"id":"gpt-4o","endpoint":"azure"}]}},
                "endpoints":{
                    "azure":{"url":"https://tok@r.example/openai/deployments/d","api_version":"v1",
                        "auth":{"type":"api-key","keychain":"darkmux-azure"},"hardware":"unknown",
                        "limits":{"tokens_per_dispatch":500000,"window":{"period":"1d","tokens":2000000}}},
                    "lms":{"managed":"lmstudio"}}}"#,
        );
        let mut asked = Vec::new();
        let c = endpoints_status(&r, &[], &mut |b| {
            asked.push(b.endpoint_id.clone());
            vec![(1, darkmux_crew::budget::Spend::full(1_200_000)), (2, darkmux_crew::budget::Spend::full(300_000))]
        }, REGISTRY);
        assert_eq!(c.status, Status::Pass, "{}", c.message);
        assert!(c.message.contains("`azure`: unmanaged, r.example"), "host only, userinfo stripped: {}", c.message);
        assert!(!c.message.contains("tok@") && !c.message.contains("deployments"), "{}", c.message);
        assert!(c.message.contains("credential from Keychain `darkmux-azure`"), "{}", c.message);
        assert!(c.message.contains("limits 500000 tokens/dispatch · 2000000 tokens per 1d"), "{}", c.message);
        assert!(
            c.message.contains("budget warn: spent 1500000 tokens in 2 calls over the last 1d"),
            "absent policy + a set budget = warn, with the window's spend: {}",
            c.message
        );
        assert!(
            c.message.contains("per-dispatch cap 500000 tokens (warn)")
                && c.message.contains("calls run one at a time (no limits.concurrent_calls)"),
            "the cap and the serial default are both said: {}",
            c.message
        );
        assert!(c.message.contains("`lms`: managed (lmstudio), chat-completions-max-tokens"), "{}", c.message);
        assert!(c.message.contains("parallelism is the scheduler's"), "{}", c.message);
        assert_eq!(asked, vec!["azure".to_string()], "only a counting budget reads the window");
        let floor = endpoints_status(&r, &[], &mut |_| vec![(1, darkmux_crew::budget::Spend::full(1_200_000)), (2, darkmux_crew::budget::Spend::partial(500))], REGISTRY);
        assert!(
            floor.message.contains("spent at least 1200500 tokens (1 with an unknown spend) in 2 calls"),
            "an unknown spend is a floor, never a small number: {}",
            floor.message
        );
    }

    /// Why: #3035.
    #[test]
    fn endpoints_check_shows_limits_on_a_managed_endpoint_and_declared_concurrency() {
        let r = materialized(
            r#"{"profiles":{"p":{"models":[{"id":"m","n_ctx":1,"endpoint":"lms"},{"id":"g","endpoint":"azure"}]}},
                "endpoints":{
                    "lms":{"managed":"lmstudio","limits":{"tokens_per_dispatch":9000,"window":{"period":"1h","tokens":100000}}},
                    "azure":{"url":"https://h.example/v1","hardware":"unknown","limits":{"concurrent_calls":3}}}}"#,
        );
        let mut asked = Vec::new();
        let c = endpoints_status(&r, &[], &mut |b| {
            asked.push(b.endpoint_id.clone());
            vec![(1, darkmux_crew::budget::Spend::full(40_000))]
        }, REGISTRY);
        assert_eq!(c.status, Status::Pass, "{}", c.message);
        assert_eq!(asked, vec!["lms".to_string()], "the managed endpoint's window is read: {}", c.message);
        assert!(c.message.contains("per-dispatch cap 9000 tokens (warn)") && c.message.contains("spent 40000 tokens"), "{}", c.message);
        assert!(!c.message.contains("not enforced"), "{}", c.message);
        assert!(c.message.contains("up to 3 calls at once"), "{}", c.message);
        let bad = materialized(
            r#"{"profiles":{"p":{"models":[{"id":"m","n_ctx":1,"endpoint":"lms"}]}},
                "endpoints":{"lms":{"managed":"lmstudio","limits":{"concurrent_calls":2}}}}"#,
        );
        let c = endpoints_status(&bad, &[], &mut no_spend, REGISTRY);
        assert_eq!(c.status, Status::Fail, "{}", c.message);
        assert!(c.message.contains("endpoints.lms.limits") && c.message.contains("scheduler"), "{}", c.message);
    }

    #[test]
    fn endpoints_check_fails_on_an_unregistered_policy_and_off_reads_nothing() {
        let bad = materialized(
            r#"{"profiles":{"p":{"models":[{"id":"m","endpoint":"e"}]}},
                "endpoints":{"e":{"url":"https://h.example/v1","limits":{"policy":"stop","window":{"period":"1d","tokens":5}}}}}"#,
        );
        let c = endpoints_status(&bad, &[], &mut no_spend, REGISTRY);
        assert_eq!(c.status, Status::Fail, "{}", c.message);
        assert!(c.message.contains("`stop`") && c.message.contains("endpoints.e.limits.policy"), "{}", c.message);
        for v in ["off", "warn", "wait"] {
            assert!(c.message.contains(v), "{v}: {}", c.message);
        }
        let off = materialized(
            r#"{"profiles":{"p":{"models":[{"id":"m","endpoint":"e"}]}},
                "endpoints":{"e":{"url":"https://h.example/v1","limits":{"policy":"off","window":{"period":"1d","tokens":5}}}}}"#,
        );
        let c = endpoints_status(&off, &[], &mut |_| panic!("an `off` budget must not read the window"), REGISTRY);
        assert!(c.message.contains("window budget off (nothing is counted)"), "{}", c.message);
        // Unreadable limits must never read as "no budget".
        let typo = materialized(
            r#"{"profiles":{"p":{"models":[{"id":"m","endpoint":"e"}]}},
                "endpoints":{"e":{"url":"https://h.example/v1","limits":{"window":{"period":"1d","tokens":"2M"}}}}}"#,
        );
        let c = endpoints_status(&typo, &[], &mut no_spend, REGISTRY);
        assert_eq!(c.status, Status::Fail, "{}", c.message);
        assert!(c.message.contains("endpoints.e.limits") && c.message.contains("2M"), "{}", c.message);
        // A zero window is not a budget; `policy off` is the way to turn one off.
        let zero = materialized(
            r#"{"profiles":{"p":{"models":[{"id":"m","endpoint":"e"}]}},
                "endpoints":{"e":{"url":"https://h.example/v1","limits":{"window":{"period":"1d","tokens":0}}}}}"#,
        );
        let c = endpoints_status(&zero, &[], &mut |_| panic!("a refused budget must not read the window"), REGISTRY);
        assert_eq!(c.status, Status::Fail, "{}", c.message);
        assert!(c.message.contains("limits.window.tokens is 0") && c.message.contains("set policy off"), "{}", c.message);
    }

    #[test]
    #[serial_test::serial]
    fn run_returns_static_plus_eureka_checks() {
        let r = with_isolated_darkmux_home(run);
        // One row per check whatever the environment: a check that adds a row bumps this number.
        let expected =
            91 + darkmux_types::config_enum::ENUM_SETTINGS.len() + darkmux_eureka::all_rules().len();
        assert_eq!(r.checks.len(), expected);
    }

    /// `0` reads as unbounded, never as none: #2101.
    #[serial_test::serial]
    #[test]
    fn the_redis_check_names_both_streams_and_both_caps() {
        unsafe {
            std::env::set_var("DARKMUX_REDIS_URL", "redis://127.0.0.1:1");
            std::env::set_var("DARKMUX_REDIS_STREAM", "t:flow");
            std::env::set_var("DARKMUX_REDIS_MAXLEN", "7");
            std::env::set_var("DARKMUX_REDIS_TELEMETRY_MAXLEN", "0");
        }
        let message = check_redis_config().message;
        for var in ["DARKMUX_REDIS_URL", "DARKMUX_REDIS_STREAM", "DARKMUX_REDIS_MAXLEN", "DARKMUX_REDIS_TELEMETRY_MAXLEN"] {
            unsafe { std::env::remove_var(var) };
        }
        assert!(
            message.contains("work `t:flow` (maxlen 7), telemetry `t:flow:telemetry` (maxlen unbounded)"),
            "{message}"
        );
    }

    #[serial_test::serial]
    #[test]
    fn env_masks_config_flags_redis_url_over_enabled_block() {
        use darkmux_types::config::{DarkmuxConfig, RedisConfig};
        unsafe { std::env::remove_var("DARKMUX_REDIS_URL") };
        let enabled = DarkmuxConfig {
            redis: Some(RedisConfig { enabled: Some(true), host: Some("h".into()), ..Default::default() }),
            ..Default::default()
        };
        assert_eq!(env_masks_config_check(&enabled).status, Status::Pass);
        unsafe { std::env::set_var("DARKMUX_REDIS_URL", "redis://other:6379") };
        let c = env_masks_config_check(&enabled);
        assert_eq!(c.status, Status::Warn);
        assert!(c.message.contains("config.redis"), "{}", c.message);
        // `init`'s own shape assembles no Redis from config, so nothing is masked.
        let init_default = DarkmuxConfig {
            redis: Some(RedisConfig { enabled: Some(false), host: Some("127.0.0.1".into()), ..Default::default() }),
            ..Default::default()
        };
        assert_eq!(
            env_masks_config_check(&init_default).status,
            Status::Pass,
            "default init config (enabled:false) is not masked"
        );
        unsafe { std::env::remove_var("DARKMUX_REDIS_URL") };
    }

    #[test]
    fn verdict_banner_maps_severity_and_names_the_finding() {
        let mk = |name: &str, s: Status| Check { name: name.into(), status: s, message: format!("{name}-msg"), hint: None };
        let ok = DoctorReport { checks: vec![mk("a", Status::Pass)] };
        assert!(verdict_banner(&ok).contains("ok"));
        let warn = DoctorReport { checks: vec![mk("a", Status::Pass), mk("redis", Status::Warn)] };
        let b = verdict_banner(&warn);
        assert!(b.contains("needs attention") && b.contains("redis"), "{b}");
        let fail = DoctorReport { checks: vec![mk("redis", Status::Warn), mk("daemon", Status::Fail)] };
        let b = verdict_banner(&fail);
        assert!(b.contains("broken") && b.contains("daemon"), "highest severity wins: {b}");
    }

    #[test]
    fn parse_tailnet_viewer_url_matches_the_proxy_to_our_port() {
        // Captured from a real `tailscale serve status --json`.
        let json = r#"{"TCP":{"80":{"HTTP":true}},"Web":{"laptop.tailnet-example.ts.net:80":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:8765"}}}}}"#;
        assert_eq!(
            parse_tailnet_viewer_url(json, "127.0.0.1", 8765).as_deref(),
            Some("http://laptop.tailnet-example.ts.net/")
        );
        assert_eq!(parse_tailnet_viewer_url(json, "127.0.0.1", 9000), None);
        let j443 = r#"{"Web":{"tailnet-example.ts.net:443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:8765"}}}}}"#;
        assert_eq!(parse_tailnet_viewer_url(j443, "127.0.0.1", 8765).as_deref(), Some("https://tailnet-example.ts.net/"));
        let jlocal = r#"{"Web":{"example.ts.net:80":{"Handlers":{"/":{"Proxy":"http://localhost:8765"}}}}}"#;
        assert_eq!(parse_tailnet_viewer_url(jlocal, "127.0.0.1", 8765).as_deref(), Some("http://example.ts.net/"));
        assert_eq!(parse_tailnet_viewer_url("{}", "127.0.0.1", 8765), None);
        assert_eq!(parse_tailnet_viewer_url("not json", "127.0.0.1", 8765), None);
    }

    /// Why: #3779.
    #[test]
    fn parse_tailnet_viewer_url_keeps_a_non_default_port_and_its_scheme() {
        let https = r#"{"TCP":{"8090":{"HTTPS":true}},"Web":{"hub.tailnet-example.ts.net:8090":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:8799"}}}}}"#;
        assert_eq!(
            parse_tailnet_viewer_url(https, "127.0.0.1", 8799).as_deref(),
            Some("https://hub.tailnet-example.ts.net:8090/")
        );
        let http = r#"{"TCP":{"8090":{"HTTP":true}},"Web":{"hub.tailnet-example.ts.net:8090":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:8799"}}}}}"#;
        assert_eq!(
            parse_tailnet_viewer_url(http, "127.0.0.1", 8799).as_deref(),
            Some("http://hub.tailnet-example.ts.net:8090/")
        );
        let https443 = r#"{"TCP":{"443":{"HTTPS":true}},"Web":{"hub.tailnet-example.ts.net:443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:8799"}}}}}"#;
        assert_eq!(
            parse_tailnet_viewer_url(https443, "127.0.0.1", 8799).as_deref(),
            Some("https://hub.tailnet-example.ts.net/")
        );
    }

    /// No consumer test reaches this private fn, so this alone pins the bind arm. Why: #2782.
    #[test]
    fn parse_tailnet_viewer_url_accepts_a_proxy_written_at_the_configured_bind() {
        // Matches neither loopback spelling, so only the `want_bind` arm can accept it.
        let j = r#"{"Web":{"hub.tailnet-example.ts.net:443":{"Handlers":{"/":{"Proxy":"http://192.0.2.10:8799"}}}}}"#;
        assert_eq!(
            parse_tailnet_viewer_url(j, "192.0.2.10", 8799).as_deref(),
            Some("https://hub.tailnet-example.ts.net/"),
            "a proxy target written at the configured bind must match"
        );
        assert_eq!(parse_tailnet_viewer_url(j, "192.0.2.11", 8799), None);
        assert_eq!(parse_tailnet_viewer_url(j, "192.0.2.10", 9000), None);
        // A wildcard bind arrives here already collapsed to loopback.
        let jloop = r#"{"Web":{"hub.tailnet-example.ts.net:80":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:8799"}}}}}"#;
        assert_eq!(
            parse_tailnet_viewer_url(jloop, "0.0.0.0", 8799).as_deref(),
            Some("http://hub.tailnet-example.ts.net/")
        );
        let jwild = r#"{"Web":{"hub.tailnet-example.ts.net:80":{"Handlers":{"/":{"Proxy":"http://0.0.0.0:8799"}}}}}"#;
        assert_eq!(
            parse_tailnet_viewer_url(jwild, "0.0.0.0", 8799),
            None,
            "a wildcard is a bind directive, never a proxy destination"
        );
    }

    #[test]
    fn serve_token_status_arms() {
        let (s, msg, hint) = serve_token_status(true);
        assert_eq!(s, Status::Pass);
        assert!(msg.contains("fleet work"), "says what the token is for: {msg}");
        assert!(hint.is_none());
        // Loopback-only is an ordinary single-machine state, so still a Pass.
        let (s, _msg, hint) = serve_token_status(false);
        assert_eq!(s, Status::Pass, "no-token is not a Warn — don't cry wolf on the safe default");
        let h = hint.expect("the no-token arm gives an enabling hint");
        assert!(h.contains("darkmux-serve-token") && h.contains("serve.token_keychain"), "{h}");
    }

    /// Why: #2988.
    #[test]
    fn serve_reads_status_reports_each_posture() {
        for token in [false, true] {
            let (s, msg, _) = serve_reads_status(false, token);
            assert_eq!(s, Status::Pass);
            assert!(msg.contains("open") && msg.contains("serve.read_auth"), "{msg}");
        }
        let (s, msg, hint) = serve_reads_status(true, true);
        assert_eq!(s, Status::Pass);
        assert!(msg.contains("proxied"), "names the proxied case: {msg}");
        assert!(hint.is_none());
        let (s, msg, hint) = serve_reads_status(true, false);
        assert_eq!(s, Status::Fail);
        assert!(msg.contains("refuses to start"), "{msg}");
        assert!(hint.unwrap().contains("darkmux-serve-token"));
    }

    /// doctor describes its state and never judges the operator's posture. Why: #1839.
    #[test]
    fn serve_auth_hints_state_facts_without_rendering_a_verdict() {
        let verdicts = ["safe as-is", "is fine", "secure", "protected", "no risk", "for compliance"];
        let mut texts = Vec::new();
        for t in [false, true] {
            let (_, m, h) = serve_token_status(t);
            texts.extend([m, h.unwrap_or_default()]);
            for r in [false, true] {
                let (_, m, h) = serve_reads_status(r, t);
                texts.extend([m, h.unwrap_or_default()]);
            }
        }
        for text in texts {
            let low = text.to_lowercase();
            for v in verdicts {
                assert!(!low.contains(v), "doctor must not adjudicate the operator's posture ({v:?}): {text}");
            }
        }
        let (_, msg, _) = serve_token_status(false);
        assert!(msg.contains("loopback-only"), "still reports the actual state: {msg}");
    }


    #[cfg(unix)]
    fn chmod_for_test(path: &std::path::Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[cfg(unix)]
    fn write_at_mode(dir: &std::path::Path, name: &str, mode: u32) -> std::path::PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let p = dir.join(name);
        std::fs::write(&p, b"{}").unwrap();
        chmod_for_test(&p, mode);
        p
    }

    /// 0o620 is a deliberate non-catch: only the read bits are checked. Why: #2452.
    #[cfg(unix)]
    #[test]
    fn state_file_perms_mask_catches_every_read_bit() {
        for (mode, should_flag) in [
            (0o600, false),
            (0o400, false),
            (0o620, false), // group-writable, NOT readable — see this test's doc
            (0o640, true),  // group-read
            (0o604, true),  // other-read
            (0o644, true),
            (0o664, true),
            (0o666, true),
            (0o755, true),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("findings");
            write_at_mode(&dir, "finding.json", mode);
            let roots = vec![ScanRoot { label: "findings", path: dir, recursive: true }];
            let check = build_state_file_permissions_check(&roots, 100);
            let flagged = check.status == Status::Warn;
            assert_eq!(
                flagged, should_flag,
                "mode {mode:o} should {} be flagged; got: {}",
                if should_flag { "" } else { "NOT" },
                check.message
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn state_file_perms_reports_violations_by_root_count_and_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("findings");
        write_at_mode(&dir, "finding.json", 0o644);
        write_at_mode(&dir, "finding2.json", 0o600);
        let clean = tmp.path().join("mods");
        write_at_mode(&clean, "mod.json", 0o600);

        let roots = vec![
            ScanRoot { label: "findings", path: dir.clone(), recursive: true },
            ScanRoot { label: "mods", path: clean.clone(), recursive: true },
        ];
        let check = build_state_file_permissions_check(&roots, 100);

        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.message.contains("1 of 3"), "counts both stores: {}", check.message);
        assert!(check.message.contains("findings (1, mode 644)"), "{}", check.message);
        assert!(
            !check.message.contains("mods"),
            "a store with no violation must not appear: {}",
            check.message
        );

        let hint = check.hint.expect("a warn carries a remedy");
        assert!(hint.contains("chmod go-rwx"), "remedy must be actionable: {hint}");
        assert!(
            hint.contains(&dir.display().to_string()),
            "remedy must name the offending ROOT so the command runs: {hint}"
        );
        assert!(
            !hint.contains(&clean.display().to_string()),
            "a clean store must not be swept by the remedy: {hint}"
        );
    }

    /// doctor output is republished to tailnet viewers, and file names can hold operator data. Why: #2452.
    #[cfg(unix)]
    #[test]
    fn state_file_perms_never_prints_a_file_name() {
        let tmp = tempfile::tempdir().unwrap();
        let attachments = tmp.path().join("mods").join("mod-3-abc").join("attachments");
        write_at_mode(&attachments, "prod-credentials.diff", 0o644);
        write_at_mode(&tmp.path().join("hooks"), "hooks.internal.example-443-abc.outbox.jsonl", 0o644);

        let roots = vec![
            ScanRoot { label: "mods", path: tmp.path().join("mods"), recursive: true },
            ScanRoot { label: "hooks outbox", path: tmp.path().join("hooks"), recursive: false },
        ];
        let check = build_state_file_permissions_check(&roots, 100);
        assert_eq!(check.status, Status::Warn, "{}", check.message);

        let text = format!("{} {}", check.message, check.hint.clone().unwrap_or_default());
        for leaked in ["prod-credentials", "hooks.internal.example", "mod-3-abc", "attachments"] {
            assert!(
                !text.contains(leaked),
                "operator file name {leaked:?} reached doctor's output, which the viewer's \
                 console lens republishes verbatim: {text}"
            );
        }
        assert!(check.message.contains("mods (1, mode 644)"), "{}", check.message);
        assert!(check.message.contains("hooks outbox (1, mode 644)"), "{}", check.message);
    }

    #[cfg(unix)]
    #[test]
    fn state_file_perms_passes_when_everything_is_owner_only() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("mods");
        write_at_mode(&dir, "mod.json", 0o600);

        let roots = vec![ScanRoot { label: "mods", path: dir, recursive: true }];
        let check = build_state_file_permissions_check(&roots, 100);
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.hint.is_none());
    }

    /// Why: #1839.
    #[cfg(unix)]
    #[test]
    fn state_file_perms_states_facts_without_rendering_a_verdict() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("findings");
        write_at_mode(&dir, "finding.json", 0o644);

        let roots = vec![ScanRoot { label: "findings", path: dir, recursive: true }];
        let check = build_state_file_permissions_check(&roots, 100);
        // A Pass has no verdict text, so it would satisfy the rest vacuously.
        assert_eq!(check.status, Status::Warn, "{}", check.message);

        let verdicts =
            ["safe as-is", "is fine", "secure", "protected", "no risk", "for compliance", "unsafe", "insecure", "at risk", "vulnerable", "dangerous"];
        let text = format!("{} {}", check.message.to_lowercase(), check.hint.unwrap_or_default().to_lowercase());
        for v in verdicts {
            assert!(!text.contains(v), "doctor must not adjudicate the operator's posture ({v:?}): {text}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn state_file_perms_scan_is_bounded_and_says_so() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("findings");
        for i in 0..10 {
            write_at_mode(&dir, &format!("f{i}.json"), 0o600);
        }
        let roots = vec![ScanRoot { label: "findings", path: dir, recursive: true }];
        let check = build_state_file_permissions_check(&roots, 3);
        assert_eq!(check.status, Status::Warn, "truncated scan must report Warn, not Pass");
        assert!(
            check.message.contains("budget") && check.message.contains("findings"),
            "must name the cost bound it hit: {}",
            check.message
        );
    }

    /// Why: #2452.
    #[cfg(unix)]
    #[test]
    fn state_file_perms_budget_is_shared_fairly_so_a_big_store_cannot_starve_a_later_one() {
        let tmp = tempfile::tempdir().unwrap();
        let big = tmp.path().join("findings");
        for i in 0..50 {
            write_at_mode(&big, &format!("f{i}.json"), 0o600);
        }
        let small = tmp.path().join("mods");
        write_at_mode(&small, "leaky.json", 0o644);

        let roots = vec![
            ScanRoot { label: "findings", path: big, recursive: true },
            ScanRoot { label: "mods", path: small, recursive: true },
        ];
        let check = build_state_file_permissions_check(&roots, 10);
        assert_eq!(
            check.status,
            Status::Warn,
            "the later root must still be scanned out of its own share: {}",
            check.message
        );
        assert!(check.message.contains("mods (1, mode 644)"), "{}", check.message);
        assert!(
            check.message.contains("findings"),
            "and the starved-of-budget root must still be named as partial: {}",
            check.message
        );
    }

    /// A skipped link's target may be readable by others, which this cannot see, so it is counted: #2452.
    #[cfg(unix)]
    #[test]
    fn state_file_perms_discloses_the_symlinks_it_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        let target = write_at_mode(&outside, "real.json", 0o644);

        let dir = tmp.path().join("findings");
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(&target, dir.join("link.json")).unwrap();

        // A single-file root that is itself a link.
        let roster_link = tmp.path().join("fleet.json");
        std::os::unix::fs::symlink(&target, &roster_link).unwrap();

        let roots = vec![
            ScanRoot { label: "findings", path: dir, recursive: true },
            ScanRoot { label: "fleet roster", path: roster_link, recursive: false },
        ];
        let check = build_state_file_permissions_check(&roots, 100);

        assert_eq!(check.status, Status::Pass, "a skipped symlink is not a violation");
        assert!(
            check.message.contains("2 symlink(s) skipped"),
            "both symlink shapes must be counted and disclosed: {}",
            check.message
        );
        assert!(
            check.message.starts_with("0 darkmux state file(s) checked"),
            "and a symlink must not be counted as a file that WAS checked: {}",
            check.message
        );
    }

    #[test]
    fn power_state_warns_on_macos_when_read_fails() {
        let check = power_state_status(None, true);
        assert_eq!(check.status, Status::Warn);
        assert!(check.message.contains("could not read power source"));
    }

    #[test]
    fn power_state_skips_on_non_macos_when_read_fails() {
        let check = power_state_status(None, false);
        assert_eq!(check.status, Status::Pass);
        assert!(check.message.contains("non-Apple Silicon"));
    }

    #[test]
    fn platform_and_provider_warns_when_ram_is_unknown() {
        let hw = darkmux_hardware::HardwareSpec {
            platform: darkmux_hardware::Platform::AppleSilicon,
            arch: "aarch64".into(),
            total_ram_gb: 0,
            physical_cores: 8,
            performance_cores: None,
            efficiency_cores: None,
            has_unified_memory: true,
        };
        let check = platform_and_provider_status(&hw);
        assert_eq!(check.status, Status::Warn);
        assert!(check.message.contains("unknown RAM"), "got: {}", check.message);
        assert!(check.message.contains("generic"), "got: {}", check.message);
    }

    /// Why: #2411, #2695.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn check_state_file_permissions_resolves_paths_through_config_access() {
        let state = darkmux_types::test_isolation::IsolatedState::new();

        let findings_dir = darkmux_types::config_access::findings_dir();
        assert!(
            findings_dir.starts_with(state.path()),
            "test setup sanity: findings_dir() must resolve under the isolated state root, got {}",
            findings_dir.display()
        );
        write_at_mode(&findings_dir, "leaky.json", 0o644);

        let check = check_state_file_permissions();
        drop(state);

        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(
            check.message.contains("findings (1, mode 644)"),
            "check must have scanned the config_access-resolved findings_dir(): {}",
            check.message
        );
    }

    /// Every destination darkmux can write, a future one included, stays under the isolated root. Why: #2695.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn every_state_root_resolves_under_an_isolated_darkmux_home() {
        use darkmux_types::config_access as ca;

        /// The membership test below keys on env-var reads, so it cannot see these: #2695.
        const NO_ENV_TIER_DESTINATIONS: &[&str] = &[
            "hooks outbox",
            "hooks adapters",
            "liveness heartbeats",
            "host-sampler lock",
            "cache",
            "global lessons db",
        ];

        /// Goes red when an entry the membership test cannot see is dropped: #2695.
        const RESOLVED_DESTINATION_COUNT: usize = 19;

        let state = darkmux_types::test_isolation::IsolatedState::new();

        // Every write destination the resolvers name, not only the ones that once leaked: #2695.
        let resolved = vec![
            ("hooks outbox", ca::hooks_outbox_dir()),
            ("hooks adapters", ca::hooks_adapters_dir()),
            ("liveness heartbeats", ca::liveness_dir()),
            ("host-sampler lock", ca::host_sampler_lock_path()),
            ("cache", ca::cache_dir()),
            ("crew user-state root", darkmux_crew::loader::user_state_root()),
            ("mission/phase state", darkmux_crew::loader::missions_dir()),
            ("phase state", darkmux_crew::loader::phases_dir()),
            ("global lessons db", darkmux_crew::lessons::global_db_path()),
            ("fleet roster", ca::fleet_file()),
            ("findings", ca::findings_dir()),
            ("mods", ca::mods_dir()),
            ("flow records", ca::flows_dir()),
            ("lab runs", ca::lab_dir()),
            (
                "audit chain",
                ca::audit_dir_override().unwrap_or_else(|| state.join("audit")),
            ),
            (
                "identity",
                // Must match production's default (`crew::dispatch::identity_path`), or this test confirms itself.
                ca::identity_path_override().unwrap_or_else(|| state.join("identity.md")),
            ),
            ("config.json", darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser).config),
            ("profiles.json", darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser).profiles),
            ("sandboxes", darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser).sandboxes),
        ];

        // A loop over `resolved` cannot notice a deleted entry; these two assertions do.
        let labels: Vec<&str> = resolved.iter().map(|(label, _)| *label).collect();
        for want in NO_ENV_TIER_DESTINATIONS {
            assert!(
                labels.contains(want),
                "destination {want:?} has no env var, so pinning the root is the ONLY thing \
                 that isolates it and this loop is the only thing that checks. It was dropped \
                 from `resolved`. Nothing else in the suite covers it — the membership test \
                 keys on env-var reads, and there is no read to see. Put it back.\n\
                 Present: {labels:?}"
            );
        }
        assert_eq!(
            labels.len(),
            RESOLVED_DESTINATION_COUNT,
            "the destination list changed size. If you ADDED a destination, bump \
             RESOLVED_DESTINATION_COUNT in the same commit. If you REMOVED one, say why in the \
             commit message — an entry silently leaving this list is how the per-variable \
             isolation this test replaced eroded in the first place.\n\
             Present: {labels:?}"
        );

        let real = dirs::home_dir().map(|h| h.join(".darkmux"));
        for (label, path) in resolved {
            assert!(
                path.starts_with(state.path()),
                "destination {label:?} escaped the isolated state root and resolved to {}. \
                 Every darkmux write destination must resolve under one guard — if this is a \
                 NEW destination, give it an entry in `test_isolation::PINNED_STATE_VARS` (or \
                 `CLEARED_STATE_VARS` when its presence carries meaning), not a new one-off \
                 guard in whichever suite happened to notice.",
                path.display()
            );
            if let Some(real) = real.as_ref() {
                assert!(
                    !path.starts_with(real),
                    "destination {label:?} resolved into the operator's real tree: {}",
                    path.display()
                );
            }
        }
    }

    /// A variable that was unset must come back unset, not left on the deleted tempdir. Why: #2698.
    #[test]
    #[serial_test::serial]
    fn the_isolation_guard_restores_every_variable_it_displaced() {
        use darkmux_types::test_isolation::{
            IsolatedState, CLEARED_STATE_VARS, PINNED_STATE_VARS,
        };

        let touched: Vec<&str> = PINNED_STATE_VARS
            .iter()
            .map(|(v, _)| *v)
            .chain(CLEARED_STATE_VARS.iter().copied())
            .collect();
        let before: Vec<(&str, Option<std::ffi::OsString>)> =
            touched.iter().map(|v| (*v, std::env::var_os(v))).collect();

        {
            let _state = IsolatedState::new();
        }

        for (var, prev) in before {
            assert_eq!(
                std::env::var_os(var),
                prev,
                "{var} was not restored to exactly what it was before the guard — a guard \
                 that leaks its own pin is not isolation, it is a slower leak"
            );
        }
    }

    /// Reads back the env keys each resolver consulted. A new destination's resolver must be added to the
    /// driver list by hand, and one with no env var is not seen here. Why: #2695.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn the_guards_variable_list_covers_every_destination_the_resolvers_read() {
        use darkmux_types::config_access as ca;
        use darkmux_types::test_isolation::{
            IsolatedState, CLEARED_STATE_VARS, PINNED_STATE_VARS,
        };

        let log = tempfile::tempdir().unwrap();
        let log_path = log.path().join("env-reads.tsv");
        let prev_log = std::env::var_os("DARKMUX_ENV_AUDIT_LOG");
        // SAFETY: #[serial]. Set BEFORE the guard so every read below is
        // instrumented, and it is not itself a destination variable.
        unsafe { std::env::set_var("DARKMUX_ENV_AUDIT_LOG", &log_path) };

        {
            let _state = IsolatedState::new();
            let _ = ca::hooks_outbox_dir();
            let _ = ca::hooks_adapters_dir();
            let _ = ca::liveness_dir();
            let _ = ca::cache_dir();
            let _ = ca::fleet_file();
            let _ = ca::findings_dir();
            let _ = ca::mods_dir();
            let _ = ca::flows_dir();
            let _ = ca::lab_dir();
            let _ = ca::audit_dir_override();
            let _ = ca::identity_path_override();
            let _ = ca::templates_override_dirs();
            let _ = ca::skills_override_dirs();
            // Only for its env read (`DARKMUX_PROFILES`); the result does not matter: #2704.
            let _ = darkmux_profiles::profiles::load_registry(None);
            let _ = darkmux_crew::loader::user_state_root();
            let _ = darkmux_crew::loader::missions_dir();
            let _ = darkmux_crew::loader::phases_dir();
            let _ = darkmux_crew::lessons::global_db_path();
            let _ = darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser);
        }

        // SAFETY: #[serial].
        unsafe {
            match prev_log {
                Some(v) => std::env::set_var("DARKMUX_ENV_AUDIT_LOG", v),
                None => std::env::remove_var("DARKMUX_ENV_AUDIT_LOG"),
            }
        }

        // Deny by default: a key that is not a destination is listed here, never pinned to a path: #2695.
        const NOT_A_DESTINATION: &[&str] = &[];

        let raw = std::fs::read_to_string(&log_path).unwrap_or_default();
        let mut destination_keys: Vec<&str> = raw
            .lines()
            .filter_map(|l| l.split('\t').nth(1))
            .filter(|k| k.starts_with("DARKMUX_") && !NOT_A_DESTINATION.contains(k))
            .collect();
        destination_keys.sort_unstable();
        destination_keys.dedup();

        assert!(
            !destination_keys.is_empty(),
            "the env-read audit recorded nothing — this test proves nothing unless the \
             instrumentation actually fired. Log at {}",
            log_path.display()
        );

        let known: Vec<&str> = PINNED_STATE_VARS
            .iter()
            .map(|(v, _)| *v)
            .chain(CLEARED_STATE_VARS.iter().copied())
            .collect();
        let unguarded: Vec<&&str> =
            destination_keys.iter().filter(|k| !known.contains(k)).collect();
        assert!(
            unguarded.is_empty(),
            "these variables are read by darkmux's own resolvers and are accounted for \
             nowhere: {unguarded:?}. Each needs ONE of three homes. Decide by asking what the \
             variable IS — not by picking whichever makes this test pass:\n\
             \n\
             • It NAMES a write destination and nothing more -> \
             `test_isolation::PINNED_STATE_VARS`, with the subpath its built-in default \
             produces.\n\
             • It names a destination AND its presence changes behavior (the way \
             `DARKMUX_AUDIT_DIR`'s mere presence turns the hash-chained sink on) -> \
             `test_isolation::CLEARED_STATE_VARS`, which removes it instead of pinning it.\n\
             • It is a BEHAVIOR KNOB that a destination resolver happens to read — a bool, a \
             number, an enum, a mode — -> `NOT_A_DESTINATION`, the list at the top of THIS \
             test. Never `PINNED_STATE_VARS`: that would write a path string into a knob, \
             which a bool reads as false and a number or an enum reads as garbage, and this \
             test would go green having silently changed the behavior under test.\n\
             \n\
             Recorded keys: {destination_keys:?}"
        );
    }


    /// Why: #2914.
    #[test]
    fn utility_in_profiles_warns_naming_each_profile_and_the_fix() {
        let registry: darkmux_types::ProfileRegistry = serde_json::from_value(serde_json::json!({
            "internal": { "utility": { "id": "util-4b" } },
            "profiles": {
                "deep": { "models": [{ "id": "primary-big", "n_ctx": 262144 }, { "id": "darkmux:util-4b", "n_ctx": 120000 }] },
                "radio": { "models": [{ "id": "util-4b", "n_ctx": 16000 }] },
                "clean": { "models": [{ "id": "worker-35b", "n_ctx": 65536 }] }
            }
        }))
        .unwrap();
        let c = super::utility_in_profiles_status(&registry);
        assert_eq!(c.status, Status::Warn, "{}", c.message);
        assert!(c.message.contains("deep") && c.message.contains("radio"), "names both: {}", c.message);
        assert!(!c.message.contains("clean"), "a clean profile is not named: {}", c.message);
        let hint = c.hint.clone().unwrap_or_default();
        assert!(hint.contains("internal.utility") && hint.contains("n_ctx"), "names the fix: {hint}");
        assert!(hint.contains("120000"), "carries the window the operator declared, so nothing is lost: {hint}");

        let clean: darkmux_types::ProfileRegistry = serde_json::from_value(serde_json::json!({
            "internal": { "utility": { "id": "util-4b", "n_ctx": 120000 } },
            "profiles": { "clean": { "models": [{ "id": "worker-35b", "n_ctx": 65536 }] } }
        }))
        .unwrap();
        assert_eq!(super::utility_in_profiles_status(&clean).status, Status::Pass);
        let unbound: darkmux_types::ProfileRegistry =
            serde_json::from_value(serde_json::json!({ "profiles": { "radio": { "models": [{ "id": "util-4b", "n_ctx": 16000 }] } } }))
                .unwrap();
        assert_eq!(super::utility_in_profiles_status(&unbound).status, Status::Pass, "no binding, nothing to compare");
    }

    /// A hosted model is served elsewhere, so it is never the local utility instance. Why: #2914.
    #[test]
    fn utility_in_profiles_ignores_a_hosted_model_sharing_the_id() {
        let registry: darkmux_types::ProfileRegistry = serde_json::from_value(serde_json::json!({
            "internal": { "utility": { "id": "util-4b", "n_ctx": 120000 } },
            "profiles": {
                "hosted": { "models": [{ "id": "util-4b", "endpoint": "provider" }] }
            },
            "endpoints": { "provider": { "url": "https://provider.example/v1" } }
        }))
        .unwrap();
        let c = super::utility_in_profiles_status(&registry);
        assert_eq!(c.status, Status::Pass, "{}", c.message);
    }

    /// No CLI verb removes a binding. Why: #2914.
    #[test]
    fn removed_radio_router_binding_says_to_edit_config_json_by_hand() {
        let c = super::removed_radio_router_staffing_status(Some("radio"));
        let expected_config = super::home_display(&darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser).config);
        assert!(c.message.contains(&expected_config), "names the file: {}", c.message);
        assert!(c.message.contains("by hand"), "{}", c.message);
    }

    #[test]
    fn crew_role_prompt_coverage_hint_points_to_correct_loader_and_roles_dir() {
        let c = super::role_prompt_coverage_status(&["analyst"]);
        assert_eq!(c.status, Status::Warn);
        assert!(c.message.contains("`analyst`"), "{}", c.message);
        let hint = c.hint.expect("a missing prompt carries a hint");
        assert!(hint.contains("crates/darkmux-crew/src/loader.rs"), "loader path: {hint}");
        assert!(!hint.contains("src/crew/loader.rs"), "stale loader path: {hint}");
        let expected_roles = super::home_display(
            &darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser).root.join("roles"),
        );
        assert!(hint.contains(&expected_roles), "roles dir: {hint}");
        assert_eq!(super::role_prompt_coverage_status(&[]).status, Status::Pass);
    }

    /// Doctor output gets pasted into issues. Why: #3081.
    #[test]
    fn home_display_prints_the_home_prefix_as_a_tilde() {
        let home = dirs::home_dir().expect("home dir");
        assert_eq!(super::home_display(&home.join(".darkmux/profiles.json")), "~/.darkmux/profiles.json");
        assert_eq!(super::home_display(&home), "~");
        assert_eq!(super::home_display(std::path::Path::new("/srv/darkmux/profiles.json")), "/srv/darkmux/profiles.json");
    }

    /// Why: #3081.
    #[test]
    fn unreachable_residents_hint_names_the_loaded_registry_path() {
        let registry = registry_with(&[("balanced", &[("qwen/qwen3.8-27b", None)])]);
        let loaded = [lm("darkmux:orphan", "orphan")];
        let c = super::unreachable_residents_status(&loaded, &registry, std::path::Path::new("/srv/alt/profiles.json"));
        let hint = c.hint.expect("hint");
        assert!(hint.contains("/srv/alt/profiles.json"), "{hint}");
    }

    #[test]
    fn removed_radio_router_staffing_names_the_leftover_binding() {
        let c = super::removed_radio_router_staffing_status(None);
        assert_eq!(c.status, Status::Pass, "{}", c.message);

        let c = super::removed_radio_router_staffing_status(Some("radio"));
        assert_eq!(c.status, Status::Warn);
        assert!(c.message.contains("role_profiles.radio-router") && c.message.contains("radio"), "{}", c.message);
        let hint = c.hint.clone().unwrap_or_default();
        assert!(hint.contains("internal.utility"), "the fix: {hint}");
    }

    /// Why: #3207.
    #[test]
    fn the_utility_row_describes_an_endpoint_binding() {
        let unmanaged = materialized(
            r#"{"profiles":{},"endpoints":{"mlx-local":{"url":"http://127.0.0.1:8080/v1"}},
                "internal":{"utility":{"id":"mlx-util","n_ctx":8192,"endpoint":"mlx-local"}}}"#,
        );
        let c = super::utility_endpoint_status(&unmanaged).expect("an unmanaged binding has its own row");
        assert_eq!(c.status, Status::Pass, "{}", c.message);
        assert!(c.message.contains("`mlx-util`") && c.message.contains("`mlx-local`") && c.message.contains("127.0.0.1"), "{}", c.message);
        assert!(c.message.contains("8192") && c.message.contains("does not manage"), "{}", c.message);
        assert!(c.hint.is_none(), "a declared window needs no nudge: {:?}", c.hint);
        let undeclared = materialized(
            r#"{"profiles":{},"endpoints":{"mlx-local":{"url":"http://127.0.0.1:8080/v1"}},
                "internal":{"utility":{"id":"mlx-util","endpoint":"mlx-local"}}}"#,
        );
        assert!(super::utility_endpoint_status(&undeclared).unwrap().hint.unwrap_or_default().contains("n_ctx"));
        let managed = materialized(
            r#"{"profiles":{},"endpoints":{"lms":{"managed":"lmstudio"}},"internal":{"utility":{"id":"u","n_ctx":8,"endpoint":"lms"}}}"#,
        );
        assert!(super::utility_endpoint_status(&managed).is_none(), "a managed endpoint keeps today's row");
        let none = materialized(r#"{"profiles":{},"internal":{"utility":{"id":"u","n_ctx":8}}}"#);
        assert!(super::utility_endpoint_status(&none).is_none(), "no endpoint keeps today's row");
        let dangling = materialized(r#"{"profiles":{},"internal":{"utility":{"id":"u","n_ctx":8,"endpoint":"nope"}}}"#);
        let c = super::utility_endpoint_status(&dangling).expect("a dangling endpoint is reported");
        assert_eq!(c.status, Status::Fail, "{}", c.message);
        assert!(c.message.contains("`nope`"), "{}", c.message);
    }

    /// Every dispatching preflight refuses such a binding. Why: #3698.
    #[test]
    fn the_utility_row_fails_a_binding_on_an_engine_server() {
        for (endpoint, backend) in [("fl", "flint"), ("tf", "tensorfold")] {
            let reg = materialized(&format!(
                r#"{{"profiles":{{}},"endpoints":{{"fl":{{"managed":"flint","port":8092}},"tf":{{"managed":"tensorfold","port":8091}}}},
                    "internal":{{"utility":{{"id":"u","n_ctx":8,"endpoint":"{endpoint}"}}}}}}"#
            ));
            let c = super::utility_endpoint_status(&reg).unwrap_or_else(|| panic!("{endpoint}: an engine binding has its own row"));
            assert_eq!(c.status, Status::Fail, "{}", c.message);
            assert!(c.message.contains("`u`") && c.message.contains(&format!("`{backend}` endpoint")), "{}", c.message);
            assert!(c.hint.unwrap_or_default().contains("refuse"), "the hint says what refuses it");
        }
    }

    /// The fake `lms` path does not exist. Why: #3207.
    #[serial_test::serial]
    #[test]
    fn the_lm_studio_rows_stand_down_when_nothing_needs_lm_studio() {
        let tmp = tempfile::tempdir().unwrap();
        let profiles = tmp.path().join("profiles.json");
        std::fs::write(
            &profiles,
            r#"{"profiles":{"p":{"models":[{"id":"m","endpoint":"mlx"}]}},"endpoints":{"mlx":{"url":"http://127.0.0.1:8080/v1"}},
                "internal":{"utility":{"id":"u","n_ctx":8192,"endpoint":"mlx"}}}"#,
        )
        .unwrap();
        let keys = ["DARKMUX_PROFILES", "DARKMUX_LMS_BIN"];
        let prev: Vec<Option<String>> = keys.iter().map(|k| std::env::var(k).ok()).collect();
        unsafe {
            std::env::set_var("DARKMUX_PROFILES", &profiles);
            std::env::set_var("DARKMUX_LMS_BIN", tmp.path().join("no-such-lms"));
        }
        let lms = check_lms_binary();
        let residents = check_unreachable_darkmux_residents();
        let utility = check_utility_model_binding();
        unsafe {
            for (k, v) in keys.iter().zip(prev) {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
        assert_eq!(lms.status, Status::Pass, "{}", lms.message);
        assert_eq!(residents.status, Status::Pass, "{}", residents.message);
        assert!(residents.message.contains("nothing in the profile registry needs LM Studio"), "{}", residents.message);
        assert_eq!(utility.status, Status::Pass, "the utility row never asks LM Studio: {}", utility.message);
        assert!(utility.message.contains("does not manage"), "{}", utility.message);
    }

    /// Why: #3207.
    #[serial_test::serial]
    #[test]
    fn a_missing_lms_passes_only_when_nothing_needs_lm_studio() {
        let prev = std::env::var("DARKMUX_LMS_BIN").ok();
        unsafe { std::env::set_var("DARKMUX_LMS_BIN", "darkmux-doctor-test-nonexistent-lms-3207") };
        let unneeded = super::lms_binary_status(true);
        let needed = super::lms_binary_status(false);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_LMS_BIN", v),
                None => std::env::remove_var("DARKMUX_LMS_BIN"),
            }
        }
        assert_eq!(unneeded.status, Status::Pass, "{}", unneeded.message);
        assert!(unneeded.message.contains("nothing in the profile registry needs LM Studio"), "{}", unneeded.message);
        assert_eq!(needed.status, Status::Fail, "{}", needed.message);
    }

    #[test]
    fn utility_binding_reports_its_window_and_nudges_one_with_no_window() {
        let loaded = vec![darkmux_types::LoadedModel { context: 131_072, ..lm("darkmux:util-4b", "util-4b") }];
        let c = super::utility_binding_status(Some("util-4b"), Some(120_000), Some(&loaded));
        assert_eq!(c.status, Status::Pass, "{}", c.message);
        assert!(c.message.contains("131072") && c.message.contains("120000"), "{}", c.message);
        let c = super::utility_binding_status(Some("util-4b"), None, Some(&loaded));
        assert_eq!(c.status, Status::Pass, "a binding with no window still works: {}", c.message);
        assert!(
            c.hint.clone().unwrap_or_default().contains("n_ctx"),
            "but the hint says to declare the window: {:?}",
            c.hint
        );
    }

    /// A utility job uses only darkmux's own instance, at the binding's window or more (contract 4).
    #[test]
    fn utility_binding_passes_only_on_darkmuxs_own_instance_at_its_window() {
        let at = |identifier: &str, context: u64| vec![darkmux_types::LoadedModel { context, ..lm(identifier, "qwen3-4b") }];
        for ctx in [4096, 65_536] {
            let c = super::utility_binding_status(Some("qwen3-4b"), Some(32_768), Some(&at("qwen3-4b", ctx)));
            assert_eq!(c.status, Status::Warn, "a user copy at {ctx} is never used: {}", c.message);
            assert!(c.message.contains("`qwen3-4b`") && c.message.contains(&ctx.to_string()), "{}", c.message);
            let hint = c.hint.unwrap_or_default();
            assert!(hint.contains("lms load qwen3-4b --context-length 32768 --identifier darkmux:qwen3-4b"), "{hint}");
        }
        let c = super::utility_binding_status(Some("qwen3-4b"), Some(32_768), Some(&at("darkmux:qwen3-4b", 4096)));
        assert_eq!(c.status, Status::Warn, "darkmux's own below the window is reloaded: {}", c.message);
        assert!(c.message.contains("4096") && c.message.contains("32768"), "{}", c.message);
        assert!(c.hint.unwrap_or_default().contains("lms unload darkmux:qwen3-4b"));
        let c = super::utility_binding_status(Some("qwen3-4b"), Some(32_768), Some(&at("darkmux:qwen3-4b", 65_536)));
        assert_eq!(c.status, Status::Pass, "{}", c.message);
        assert!(c.message.contains("`darkmux:qwen3-4b`") && c.message.contains("65536"), "{}", c.message);
    }

    fn lm(identifier: &str, model: &str) -> darkmux_types::LoadedModel {
        darkmux_types::LoadedModel {
            identifier: identifier.into(),
            model: model.into(),
            status: "loaded".into(),
            size: "3 GB".into(),
            context: 4096,
            queued: None,
        }
    }

    /// Compaction is off machine-wide, so this is a Warn. Why: #2571.
    #[test]
    fn utility_binding_unregistered_warns_with_setup_hint() {
        let c = super::utility_binding_status(None, None, None);
        assert_eq!(c.status, Status::Warn);
        assert!(c.message.contains("no machine utility model"));
        let hint = c.hint.unwrap();
        assert!(hint.contains("internal"));
        assert!(
            !hint.starts_with("Optional:"),
            "the hint must not open by downgrading a message that says compaction is off \
             machine-wide: {hint}"
        );
        assert!(
            hint.to_ascii_lowercase().contains("no action needed"),
            "the hint must say plainly that no action is needed if this is deliberate: {hint}"
        );
    }

    /// Must agree with `compactor_disclosure_message` and `unset_compactor_warning`. Why: #2571.
    #[test]
    fn utility_binding_unregistered_message_says_compaction_is_off_not_defaulted() {
        let c = super::utility_binding_status(None, None, None);
        assert!(
            c.message.to_ascii_lowercase().contains("off"),
            "message must say compaction is OFF, not that it falls back to a default: {}",
            c.message
        );
        assert!(
            !c.message.to_ascii_lowercase().contains("runtime default"),
            "message must not claim a runtime default exists — #2571 removed it: {}",
            c.message
        );
    }

    #[test]
    fn utility_binding_registered_but_lms_unreachable_warns() {
        let c = super::utility_binding_status(Some("darkmux:util-4b"), None, None);
        assert_eq!(c.status, Status::Warn);
        assert!(c.message.contains("couldn't query LMStudio"));
    }

    #[test]
    fn utility_binding_registered_and_loaded_passes() {
        let loaded = vec![lm("darkmux:util-4b", "util-4b"), lm("worker", "worker-35b")];
        let c = super::utility_binding_status(Some("util-4b"), None, Some(&loaded));
        assert_eq!(c.status, Status::Pass);
        assert!(c.message.contains("registered and loaded"));
        let c2 = super::utility_binding_status(Some("darkmux:util-4b"), None, Some(&loaded));
        assert_eq!(c2.status, Status::Pass);
    }

    /// A bare load makes a copy darkmux never uses. Why: #1676, #1135.
    #[test]
    fn utility_binding_not_loaded_hint_does_not_prescribe_a_bare_manual_load() {
        let loaded = vec![lm("worker", "worker-35b")];
        let c = super::utility_binding_status(Some("util-4b"), None, Some(&loaded));
        assert_eq!(c.status, Status::Warn, "an unloaded utility binding is still worth surfacing");
        assert!(c.message.contains("registered but NOT loaded"));
        let hint = c.hint.expect("a warn carries a remedy");
        assert!(
            !hint.contains("the compactor call fails"),
            "the dispatch path self-loads the compactor since #1616: {hint}"
        );
        assert!(
            !hint.contains("Load it before dispatching"),
            "dispatch needs nothing done first: {hint}"
        );
        // The whole command: `darkmux:` alone also appears in the prose. Why: #1675.
        assert!(
            hint.contains("--identifier darkmux:"),
            "a suggested manual load must carry the namespace flag, or it makes a #1135 ghost: {hint}"
        );
        assert!(
            hint.contains("--context-length"),
            "and the declared context, or the hand-load lands at the model default: {hint}"
        );
        let c = super::utility_binding_status(Some("util-4b"), Some(32_768), Some(&loaded));
        let hint = c.hint.unwrap_or_default();
        assert!(hint.contains("`lms load util-4b --context-length 32768 --identifier darkmux:util-4b`"), "{hint}");
    }


    fn row(model_key: &str, potential_bytes: Option<u64>) -> darkmux_profiles::model_ledger::ModelRow {
        use darkmux_profiles::model_ledger::{LedgerState, ModelRow, Owner};
        ModelRow {
            identifier: model_key.to_string(),
            model_key: model_key.to_string(),
            owner: Owner::User,
            loaded_ctx: 8_192,
            weights_bytes: None,
            kv_per_token_bytes: None,
            kv_bytes_at_ctx: None,
            potential_bytes,
            potential_source: None,
            current_bytes: None,
            state: LedgerState::Unknown,
            over_price_bytes: None,
            shrink_hint: None,
            server: None,
        }
    }

    /// Why: #3450.
    #[test]
    fn an_unmeasured_engine_server_is_not_an_unpriceable_weights_file() {
        let server = darkmux_profiles::engine::server::EngineServer {
            endpoint: "tf".into(),
            engine: "tensorfold".into(),
            model: "TensorFold/q38".into(),
            served_name: "darkmux:TensorFold/q38".into(),
            n_ctx: 8192,
            port: 8091,
            pid: 4242,
            started_at_ms: 0,
            answering: true,
        };
        let rows = [darkmux_profiles::model_ledger::ModelRow { server: Some(server), ..row("TensorFold/q38", None) }];
        assert_eq!(super::unpriceable_residents_status(&rows).status, Status::Pass);
    }

    #[test]
    fn unpriceable_residents_empty_ledger_passes() {
        let c = super::unpriceable_residents_status(&[]);
        assert_eq!(c.status, Status::Pass);
        assert!(c.message.contains("priceable"));
    }

    /// Why: #3616.
    #[test]
    fn unknown_residents_warn_naming_why() {
        use darkmux_profiles::model_ledger::{LedgerMessage, ResidentsRead};
        let c = super::resident_pricing_status(&ResidentsRead::Unknown, &[LedgerMessage::warn("`lms ps` timed out after 5s")], &[]);
        assert_eq!(c.status, Status::Warn);
        assert!(c.message.contains("`lms ps` timed out after 5s"), "{}", c.message);
        assert!(!c.message.contains("every resident model is priceable"), "{}", c.message);
    }

    /// Why: #3616.
    #[test]
    fn residents_an_engine_does_not_report_are_not_applicable() {
        use darkmux_profiles::model_ledger::{LedgerMessage, ResidentsRead};
        let why = "`local-8080` does not report which models it has loaded";
        let messages = [LedgerMessage::info(why), LedgerMessage::error("`ps -axo pid=,rss=,command=` timed out after 2s")];
        let c = super::resident_pricing_status(&ResidentsRead::NotReported(why.into()), &messages, &[]);
        assert_eq!(c.status, Status::Pass);
        assert!(c.message.contains("not applicable") && c.message.contains(why), "{}", c.message);
    }

    #[test]
    fn listed_residents_are_judged_by_their_pricing() {
        use darkmux_profiles::model_ledger::ResidentsRead;
        let c = super::resident_pricing_status(&ResidentsRead::Listed, &[], &[row("m", None)]);
        assert_eq!(c.status, Status::Warn);
        assert!(c.message.contains("unpriceable"), "{}", c.message);
    }

    #[test]
    fn unpriceable_residents_all_priced_passes() {
        let rows = [row("qwen3.6-35b-a3b", Some(24_000_000_000)), row("phi-4-gguf", Some(10_000_000_000))];
        let c = super::unpriceable_residents_status(&rows);
        assert_eq!(c.status, Status::Pass);
    }

    /// Why: #1819.
    #[test]
    fn unpriceable_residents_names_the_gguf_case_and_hints_the_mlx_remedy() {
        let rows = [row("qwen3.6-35b-a3b", Some(24_000_000_000)), row("microsoft/phi-4-Q4_K_M", None)];
        let c = super::unpriceable_residents_status(&rows);
        assert_eq!(c.status, Status::Warn);
        assert!(c.message.contains("microsoft/phi-4-Q4_K_M"), "names the unpriceable model: {}", c.message);
        assert!(
            !c.message.contains("qwen3.6-35b-a3b"),
            "a priced sibling is not swept into the warning: {}",
            c.message
        );
        let hint = c.hint.expect("a warn carries a remedy");
        assert!(hint.to_lowercase().contains("mlx"), "hint names the concrete remedy (an MLX build): {hint}");
    }

    #[test]
    fn unpriceable_residents_counts_every_unpriceable_model_not_just_the_first() {
        let rows = [row("a", None), row("b", Some(1)), row("c", None)];
        let c = super::unpriceable_residents_status(&rows);
        assert_eq!(c.status, Status::Warn);
        assert!(c.message.contains("2 resident model"), "counts both unpriceable rows: {}", c.message);
        assert!(c.message.contains('a') && c.message.contains('c'));
    }


    /// A profile's name and its models, each `(id, explicit identifier)`; `None` is the namespaced default.
    type ProfileSpec<'a> = (&'a str, &'a [(&'a str, Option<&'a str>)]);

    fn registry_with(profiles: &[ProfileSpec<'_>]) -> darkmux_types::ProfileRegistry {
        let mut map = std::collections::BTreeMap::new();
        for (name, models) in profiles {
            let profile_models = models
                .iter()
                .map(|(id, explicit_identifier)| darkmux_types::ProfileModel {
                    id: id.to_string(),
                    identifier: explicit_identifier.map(str::to_string),
                    ..Default::default()
                })
                .collect();
            map.insert(
                (*name).to_string(),
                darkmux_types::Profile { models: profile_models, ..Default::default() },
            );
        }
        darkmux_types::ProfileRegistry { profiles: map, ..Default::default() }
    }

    #[test]
    fn unreachable_residents_no_loaded_models_passes() {
        let registry = registry_with(&[]);
        let c = super::unreachable_residents_status(&[], &registry, std::path::Path::new("/x/profiles.json"));
        assert_eq!(c.status, Status::Pass);
    }

    #[test]
    fn unreachable_residents_addressable_resident_passes() {
        let registry = registry_with(&[("balanced", &[("qwen/qwen3.8-27b", None)])]);
        let loaded = vec![lm("darkmux:qwen/qwen3.8-27b", "qwen/qwen3.8-27b")];
        let c = super::unreachable_residents_status(&loaded, &registry, std::path::Path::new("/x/profiles.json"));
        assert_eq!(c.status, Status::Pass, "message: {}", c.message);
    }

    /// Why: #1944.
    #[test]
    fn unreachable_residents_names_the_orphan_and_hints_lms_unload() {
        let registry = registry_with(&[("balanced", &[("qwen/qwen3.8-27b", None)])]);
        let loaded = vec![
            lm("darkmux:qwen/qwen3.8-27b", "qwen/qwen3.8-27b"),
            lm("darkmux:qwen38-probe", "qwen/qwen3.8-27b"),
        ];
        let c = super::unreachable_residents_status(&loaded, &registry, std::path::Path::new("/x/profiles.json"));
        assert_eq!(c.status, Status::Warn);
        assert!(c.message.contains("darkmux:qwen38-probe"), "names the orphan: {}", c.message);
        assert!(
            !c.message.contains("darkmux:qwen/qwen3.8-27b"),
            "an addressable sibling is not swept into the warning: {}",
            c.message
        );
        let hint = c.hint.expect("a warn carries a remedy");
        assert!(
            hint.contains("lms unload darkmux:qwen38-probe"),
            "hint names the exact surgical command: {hint}"
        );
    }

    /// User state is never flagged. These names are near-misses that a `contains` or case-blind check
    /// would flag. Why: #1944.
    #[test]
    fn unreachable_residents_never_flags_a_foreign_resident() {
        let registry = registry_with(&[("balanced", &[("qwen/qwen3.8-27b", None)])]);
        let loaded = vec![
            lm("my-darkmux:orphan", "orphan"),
            lm("predarkmux:orphan", "orphan"),
            lm("DARKMUX:orphan", "orphan"),
        ];
        let c = super::unreachable_residents_status(&loaded, &registry, std::path::Path::new("/x/profiles.json"));
        assert_eq!(
            c.status,
            Status::Pass,
            "a foreign resident whose identifier merely CONTAINS the darkmux: namespace (or differs only by case) is never this check's business: {}",
            c.message
        );
        for id in ["my-darkmux:orphan", "predarkmux:orphan", "DARKMUX:orphan"] {
            assert!(
                !c.message.contains(id),
                "a foreign identifier must never appear in this check's output, suggested or otherwise: {}",
                c.message
            );
        }
    }

    /// The one darkmux identifier legitimately absent from every profile. Why: #590.
    #[test]
    fn unreachable_residents_utility_binding_counts_as_addressable() {
        let mut registry = registry_with(&[("balanced", &[("qwen/qwen3.8-27b", None)])]);
        registry.internal = Some(darkmux_types::RegistryInternal { utility: Some(darkmux_types::UtilityBinding { id: "util-4b".into(), ..Default::default() }) });
        let loaded = vec![
            lm("darkmux:qwen/qwen3.8-27b", "qwen/qwen3.8-27b"),
            lm("darkmux:util-4b", "util-4b"),
        ];
        let c = super::unreachable_residents_status(&loaded, &registry, std::path::Path::new("/x/profiles.json"));
        assert_eq!(c.status, Status::Pass, "the utility binding is addressable, not orphaned: {}", c.message);
    }

    /// Why: #52.
    #[test]
    fn unreachable_residents_honors_an_explicit_identifier_override() {
        let registry = registry_with(&[("balanced", &[("qwen/qwen3.8-27b", Some("darkmux:my-alias"))])]);
        let loaded = vec![lm("darkmux:my-alias", "qwen/qwen3.8-27b")];
        let c = super::unreachable_residents_status(&loaded, &registry, std::path::Path::new("/x/profiles.json"));
        assert_eq!(
            c.status,
            Status::Pass,
            "an explicit alias is addressable under its own spelling: {}",
            c.message
        );
    }

    /// A quarantined profile and an undeclared one look the same from the loaded list alone. Why: #1944.
    #[test]
    fn unreachable_residents_hint_names_a_quarantined_profile() {
        let mut registry = registry_with(&[("balanced", &[("qwen/qwen3.8-27b", None)])]);
        registry.quarantined.push(darkmux_types::QuarantinedEntry {
            kind: darkmux_types::QuarantinedEntryKind::Profile,
            name: "broken-profile".to_string(),
            error: "missing field `models`".to_string(),
        });
        let loaded = vec![lm("darkmux:orphan", "orphan")];
        let c = super::unreachable_residents_status(&loaded, &registry, std::path::Path::new("/x/profiles.json"));
        assert_eq!(c.status, Status::Warn);
        let hint = c.hint.expect("a warn carries a remedy");
        assert!(
            hint.contains("broken-profile") && hint.contains("quarantined"),
            "hint names the quarantined profile so the operator doesn't assume a genuine orphan: {hint}"
        );
    }

    /// Why: #2902.
    #[test]
    fn unreachable_residents_hint_names_each_quarantine_by_kind() {
        let mut registry = registry_with(&[("balanced", &[("qwen/qwen3.8-27b", None)])]);
        for (kind, name) in [
            (darkmux_types::QuarantinedEntryKind::Profile, "broken-profile"),
            (darkmux_types::QuarantinedEntryKind::Endpoint, "broken-endpoint"),
        ] {
            registry.quarantined.push(darkmux_types::QuarantinedEntry { kind, name: name.into(), error: "x".into() });
        }
        let c = super::unreachable_residents_status(&[lm("darkmux:orphan", "orphan")], &registry, std::path::Path::new("/x/profiles.json"));
        let hint = c.hint.expect("a warn carries a remedy");
        assert!(hint.contains("2 registry entries are currently quarantined"), "{hint}");
        assert!(hint.contains("profile \"broken-profile\"") && hint.contains("endpoint \"broken-endpoint\""), "{hint}");
        assert!(!hint.contains("profile entr"), "{hint}");
    }

    fn known(names: &[&str]) -> std::collections::BTreeMap<String, darkmux_types::Profile> {
        names
            .iter()
            .map(|n| (n.to_string(), darkmux_types::Profile::default()))
            .collect()
    }
    fn bindings(pairs: &[(&str, &str)]) -> std::collections::BTreeMap<String, String> {
        pairs.iter().map(|(r, p)| (r.to_string(), p.to_string())).collect()
    }
    fn quarantined(names: &[&str]) -> std::collections::BTreeSet<String> {
        names.iter().map(|n| n.to_string()).collect()
    }
    fn roles(ids: &[&str]) -> std::collections::BTreeSet<String> {
        ids.iter().map(|n| n.to_string()).collect()
    }
    const REAL_ROLES: &[&str] = &["pr-reviewer", "code-reviewer", "analyst", "crawler"];

    #[test]
    fn role_profiles_empty_map_passes() {
        let c = super::role_profiles_status(&bindings(&[]), &known(&["qwen35b"]), &quarantined(&[]), &roles(REAL_ROLES));
        assert_eq!(c.status, Status::Pass);
        assert!(c.message.contains("no role->profile bindings"));
    }

    #[test]
    fn role_profiles_all_defined_passes() {
        let map = bindings(&[
            ("pr-reviewer", "qwen35b"),
            ("code-reviewer", "qwen35b"),
            ("crawler", "qwen4b"),
        ]);
        let c = super::role_profiles_status(&map, &known(&["qwen35b", "qwen4b"]), &quarantined(&[]), &roles(REAL_ROLES));
        assert_eq!(c.status, Status::Pass);
        assert!(c.message.contains("3 role->profile bindings"), "got: {}", c.message);
        assert!(c.message.contains("all name a real role and a defined profile"), "got: {}", c.message);
    }

    #[test]
    fn role_profiles_a_radio_host_peer_address_is_not_dangling() {
        let roles = roles(&["radio-host", "analyst"]);
        let ok = bindings(&[("radio-host", "deep@studio")]);
        let c = super::role_profiles_status(&ok, &known(&["qwen35b"]), &quarantined(&[]), &roles);
        assert_eq!(c.status, Status::Pass, "the profile lives on the peer: {}", c.message);
        // Only the answering seat runs on a peer.
        let other = bindings(&[("analyst", "deep@studio")]);
        assert_eq!(super::role_profiles_status(&other, &known(&[]), &quarantined(&[]), &roles).status, Status::Warn);
        let bad = bindings(&[("radio-host", "a@b@c")]);
        assert_eq!(super::role_profiles_status(&bad, &known(&[]), &quarantined(&[]), &roles).status, Status::Warn);
    }


    fn machines(names: &[&str]) -> std::collections::BTreeSet<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    fn route(source: &str, role: &str, address: &str) -> super::FleetRoute {
        super::FleetRoute { source: source.into(), role: role.into(), address: address.into() }
    }

    fn asked(outcome: darkmux_fleet::CheckOutcome) -> darkmux_fleet::ReadOnlyCheck {
        darkmux_fleet::ReadOnlyCheck::Asked(outcome)
    }

    fn routable() -> darkmux_fleet::ReadOnlyCheck {
        asked(darkmux_fleet::CheckOutcome::Routable {
            profile: "deep".into(),
            report: darkmux_fleet::CheckReport {
                endpoint: darkmux_fleet::EndpointClass::Managed,
                seat: darkmux_fleet::SeatOutlook::Free,
            },
        })
    }

    #[test]
    fn only_addresses_naming_another_machine_are_routes() {
        let bindings: std::collections::BTreeMap<String, String> = [
            ("radio-host", "deep@studio"),
            ("coder", "coder-big"),
            ("analyst", "x@y@z"),
            ("reviewer", "deep@Laptop"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let routes = super::fleet_routes(Some("fast@mini".into()), &bindings, Some("laptop"));
        assert_eq!(
            routes,
            vec![
                route("radio.answerer_profile", "radio-host", "fast@mini"),
                route("role_profiles.radio-host", "radio-host", "deep@studio"),
            ]
        );
        assert!(super::fleet_routes(None, &Default::default(), None).is_empty());
    }

    #[test]
    fn a_route_is_ok_or_the_receivers_typed_refusal_and_never_a_fail() {
        use darkmux_fleet::{CheckOutcome, RefusalCode};
        let r = route("radio.answerer_profile", "radio-host", "deep@studio");
        let c = super::fleet_routes_status(&[(r.clone(), routable())]);
        assert_eq!(c.status, Status::Pass);
        assert!(c.message.contains("would run role radio-host on deep (managed; seat free)"), "{}", c.message);

        let refused = CheckOutcome::Refused { code: RefusalCode::RoleNotAllowed, reason: "studio lets laptop run roles: none".into() };
        let c = super::fleet_routes_status(&[(r.clone(), asked(refused))]);
        assert_eq!(c.status, Status::Warn);
        assert!(c.message.contains("refused by the receiver (role_not_allowed): studio lets laptop run roles: none"), "{}", c.message);

        let down = CheckOutcome::Unanswered { detail: "studio did not answer".into() };
        let c = super::fleet_routes_status(&[(r.clone(), asked(down))]);
        assert_eq!(c.status, Status::Warn, "an unreachable peer warns");
        assert!(c.message.contains("could not be asked: studio did not answer"), "{}", c.message);

        let c = super::fleet_routes_status(&[(r.clone(), routable()), (route("role_profiles.coder", "coder", "big@mini"), asked(CheckOutcome::Unanswered { detail: "x".into() }))]);
        assert_eq!(c.status, Status::Warn);
        assert_eq!(super::fleet_routes_status(&[]).status, Status::Pass);
    }

    #[test]
    fn an_unpinned_peer_warns_and_says_doctor_pinned_nothing() {
        let r = route("radio.answerer_profile", "radio-host", "deep@studio");
        let c = super::fleet_routes_status(&[(r, darkmux_fleet::ReadOnlyCheck::NotPinned { machine: "studio".into() })]);
        assert_eq!(c.status, Status::Warn);
        assert!(c.message.contains("not pinned yet: the first `dispatch` or radio answer to studio pins its node"), "{}", c.message);
    }

    fn seats(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(source, reference)| (source.to_string(), reference.to_string())).collect()
    }

    #[test]
    fn radio_peer_seat_naming_an_unknown_machine_warns_naming_it() {
        let c = super::radio_peer_seat_status(
            &seats(&[("radio.answerer_profile", "deep@ghost"), ("role_profiles.radio-host", "deep@studio")]),
            &machines(&["studio", "laptop"]),
        );
        assert_eq!(c.status, Status::Warn, "{}", c.message);
        assert!(c.message.contains("radio.answerer_profile") && c.message.contains("`ghost`"), "{}", c.message);
        assert!(!c.message.contains("studio"), "a known machine is not named as a problem: {}", c.message);
        let hint = c.hint.expect("a warn carries a remedy");
        assert!(hint.contains("darkmux machine add"), "{hint}");
    }

    #[test]
    fn radio_peer_seat_passes_for_known_machines_local_names_and_no_address() {
        let known = machines(&["studio"]);
        // Roster names match case-insensitively.
        let c = super::radio_peer_seat_status(&seats(&[("radio.answerer_profile", "deep@STUDIO")]), &known);
        assert_eq!(c.status, Status::Pass, "{}", c.message);
        // A malformed address is another check's finding.
        assert_eq!(super::radio_peer_seat_status(&seats(&[("radio.answerer_profile", "deep")]), &known).status, Status::Pass);
        assert_eq!(super::radio_peer_seat_status(&seats(&[("radio.answerer_profile", "a@b@c")]), &known).status, Status::Pass);
        assert_eq!(super::radio_peer_seat_status(&[], &known).status, Status::Pass);
    }

    #[test]
    fn role_profiles_dangling_binding_warns_and_names_the_pair() {
        let map = bindings(&[("pr-reviewer", "qwen35b"), ("analyst", "ghost27b")]);
        let c = super::role_profiles_status(&map, &known(&["qwen35b", "qwen4b"]), &quarantined(&[]), &roles(REAL_ROLES));
        assert_eq!(c.status, Status::Warn);
        assert!(c.message.contains("analyst -> ghost27b"), "names the dangling pair: {}", c.message);
        assert!(c.message.contains("undefined profile"), "genuinely-absent target reads as undefined: {}", c.message);
        assert!(!c.message.contains("pr-reviewer -> qwen35b"), "the resolving binding is not flagged: {}", c.message);
        let hint = c.hint.unwrap();
        assert!(hint.contains("config set role_profiles"), "hint names the fix: {hint}");
        assert!(hint.contains("does NOT silently fall back"), "hint states the loud-resolution contract: {hint}");
    }

    #[test]
    fn role_profiles_quarantined_binding_warns_with_quarantine_hint() {
        // The profile is there, so "add it" would be wrong. Why: #1475.
        let map = bindings(&[("pr-reviewer", "qwen35b"), ("code-reviewer", "broken")]);
        let c = super::role_profiles_status(
            &map,
            &known(&["qwen35b"]),
            &quarantined(&["broken"]),
            &roles(REAL_ROLES),
        );
        assert_eq!(c.status, Status::Warn);
        assert!(c.message.contains("code-reviewer -> broken"), "names the quarantined pair: {}", c.message);
        assert!(c.message.contains("quarantined profile"), "flavored quarantined, not undefined: {}", c.message);
        assert!(!c.message.contains("undefined profile"), "not the add-it wording: {}", c.message);
        let hint = c.hint.unwrap();
        assert!(hint.contains("fix the profile entry"), "hint says fix the entry: {hint}");
        assert!(hint.contains("profile-registry check"), "hint points at the registry check: {hint}");
        assert!(!hint.contains("add the profile"), "hint does NOT say add it: {hint}");
        assert!(hint.contains("does NOT silently fall back"), "hint keeps the loud-resolution contract: {hint}");
    }

    #[test]
    fn role_profiles_mixed_undefined_and_quarantined_names_both() {
        let map = bindings(&[("pr-reviewer", "ghost27b"), ("code-reviewer", "broken")]);
        let c = super::role_profiles_status(
            &map,
            &known(&["qwen35b"]),
            &quarantined(&["broken"]),
            &roles(REAL_ROLES),
        );
        assert_eq!(c.status, Status::Warn);
        assert!(c.message.contains("pr-reviewer -> ghost27b"), "names the undefined pair: {}", c.message);
        assert!(c.message.contains("code-reviewer -> broken"), "names the quarantined pair: {}", c.message);
        assert!(c.message.contains("undefined profile"), "undefined segment present: {}", c.message);
        assert!(c.message.contains("quarantined profile"), "quarantined segment present: {}", c.message);
        let hint = c.hint.unwrap();
        assert!(hint.contains("add the profile"), "undefined hint present: {hint}");
        assert!(hint.contains("fix the profile entry"), "quarantined hint present: {hint}");
    }

    /// The profile half resolves; the role half must still be checked. Why: #1547.
    #[test]
    fn role_profiles_unknown_role_id_warns_even_with_a_defined_profile() {
        let map = bindings(&[("judge", "qwen35b")]);
        let c = super::role_profiles_status(&map, &known(&["qwen35b"]), &quarantined(&[]), &roles(REAL_ROLES));
        assert_eq!(c.status, Status::Warn, "an unknown role id must not Pass just because the profile resolves");
        assert!(c.message.contains("judge -> qwen35b"), "names the offending pair: {}", c.message);
        assert!(c.message.contains("unknown role id"), "flavored as an unknown role, not a profile problem: {}", c.message);
        let hint = c.hint.unwrap();
        assert!(hint.contains("darkmux role list"), "hint points at the real role list: {hint}");
    }

    #[test]
    fn role_profiles_unknown_role_and_undefined_profile_names_both_segments() {
        let map = bindings(&[("judge", "qwen35b"), ("analyst", "ghost27b")]);
        let c = super::role_profiles_status(&map, &known(&["qwen35b"]), &quarantined(&[]), &roles(REAL_ROLES));
        assert_eq!(c.status, Status::Warn);
        assert!(c.message.contains("unknown role id"), "unknown-role segment present: {}", c.message);
        assert!(c.message.contains("undefined profile"), "undefined-profile segment present: {}", c.message);
        assert!(c.message.contains("judge -> qwen35b"), "names the unknown-role pair: {}", c.message);
        assert!(c.message.contains("analyst -> ghost27b"), "names the undefined-profile pair: {}", c.message);
    }

    const VERSION_CHECK_NAME: &str = "darkmux version vs latest release";

    #[test]
    fn parse_semver_strips_v_prefix_and_metadata() {
        assert_eq!(parse_semver("0.4.0"), Some((0, 4, 0)));
        assert_eq!(parse_semver("v0.4.0"), Some((0, 4, 0)));
        assert_eq!(parse_semver("v1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_semver("0.4.0-beta.1"), Some((0, 4, 0)));
        assert_eq!(parse_semver("1.0.5-rc1+build.42"), Some((1, 0, 5)));
        assert_eq!(parse_semver("  v0.4.0\n"), Some((0, 4, 0)));
        assert_eq!(parse_semver("not-a-version"), None);
        assert_eq!(parse_semver("0.4"), None);
        assert_eq!(parse_semver(""), None);
    }

    #[test]
    fn version_vs_latest_passes_when_installed_matches_latest() {
        let c = classify_version_vs_latest("0.4.0", "0.4.0", VERSION_CHECK_NAME);
        assert_eq!(c.status, Status::Pass);
        assert!(c.message.contains("v0.4.0"));
        assert!(c.message.contains("latest released: v0.4.0"));
        assert!(c.hint.is_none());
    }

    #[test]
    fn version_vs_latest_passes_when_installed_is_ahead() {
        // Ahead of the last release: a dev build gets no upgrade nag.
        let c = classify_version_vs_latest("0.5.0", "0.4.0", VERSION_CHECK_NAME);
        assert_eq!(c.status, Status::Pass);
    }

    #[test]
    fn version_vs_latest_warns_when_minor_behind() {
        let c = classify_version_vs_latest("0.3.5", "0.4.0", VERSION_CHECK_NAME);
        assert_eq!(c.status, Status::Warn);
        assert!(c.message.contains("minor/patch"));
        let hint = c.hint.as_deref().unwrap_or("");
        assert!(hint.contains("brew upgrade darkmux") && hint.contains("git pull"), "{hint}");
        assert!(hint.contains("DARKMUX_CHECK_UPDATES=0"));
    }

    #[test]
    fn version_vs_latest_warns_when_patch_behind() {
        let c = classify_version_vs_latest("0.4.0", "0.4.3", VERSION_CHECK_NAME);
        assert_eq!(c.status, Status::Warn);
    }

    #[test]
    fn version_vs_latest_fails_when_major_behind() {
        let c = classify_version_vs_latest("0.4.0", "1.0.0", VERSION_CHECK_NAME);
        assert_eq!(c.status, Status::Fail);
        assert!(c.message.contains("major version behind"));
        assert!(c.message.contains("schema break"));
    }

    #[test]
    fn version_vs_latest_skips_when_either_side_unparseable() {
        let c = classify_version_vs_latest("not-a-version", "0.4.0", VERSION_CHECK_NAME);
        assert_eq!(c.status, Status::Pass);
        assert!(c.message.contains("skipped"));
        assert!(c.message.contains("couldn't parse semver"));
    }

    #[test]
    #[serial_test::serial]
    fn platform_check_always_present() {
        let r = with_isolated_darkmux_home(run);
        assert!(r.checks.iter().any(|c| c.name.contains("platform")));
    }


    #[test]
    fn daemon_reachable_check_passes_when_health_returns_200() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::thread;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").expect("failed to bind test server");
        let port = listener.local_addr().unwrap().port();

        let server_handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);

                // A 200 without `darkmux_version` does not count as darkmux: #1665.
                let body = r#"{"darkmux_version":"9.9.9"}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });

        thread::sleep(Duration::from_millis(50));

        let check = check_daemon_reachable_impl("127.0.0.1", port);

        assert_eq!(
            check.status,
            Status::Pass,
            "daemon reachable check should pass when health returns 200 with darkmux's own \
             body shape. Got message: {}",
            check.message
        );
        assert!(
            check.message.contains(&format!("viewer http://127.0.0.1:{port}/")),
            "Pass message should surface the loopback viewer URL. Got: {}",
            check.message
        );

        drop(server_handle);
    }

    /// Any process can answer 200 on that port. Why: #1665.
    #[test]
    fn daemon_reachable_check_warns_on_a_200_with_no_darkmux_identity() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::thread;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").expect("failed to bind test server");
        let port = listener.local_addr().unwrap().port();

        let server_handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let body = "<html><body>hello</body></html>";
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });

        thread::sleep(Duration::from_millis(50));

        let check = check_daemon_reachable_impl("127.0.0.1", port);

        assert_eq!(
            check.status,
            Status::Warn,
            "a 200 with no darkmux identity must not read as the daemon being reachable: {check:?}"
        );
        assert!(check.message.contains("darkmux_version"), "{}", check.message);
        assert!(
            !check.message.contains("viewer http://"),
            "must not hand out a viewer link for a socket that isn't confirmed to be darkmux: {}",
            check.message
        );

        drop(server_handle);
    }

    /// Why: #1665.
    #[test]
    fn daemon_reachable_check_survives_a_response_split_across_two_tcp_segments() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::thread;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").expect("failed to bind test server");
        let port = listener.local_addr().unwrap().port();

        let server_handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);

                let body = r#"{"darkmux_version":"9.9.9"}"#;
                let headers = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(headers.as_bytes());
                let _ = stream.flush();
                // Past where a single read would have returned.
                thread::sleep(Duration::from_millis(120));
                let _ = stream.write_all(body.as_bytes());
                let _ = stream.flush();
            }
        });

        thread::sleep(Duration::from_millis(50));

        let check = check_daemon_reachable_impl("127.0.0.1", port);

        assert_eq!(
            check.status,
            Status::Pass,
            "a real daemon split across two TCP segments must still read as reachable: {check:?}"
        );
        assert!(
            check.message.contains(&format!("viewer http://127.0.0.1:{port}/")),
            "{}",
            check.message
        );

        drop(server_handle);
    }

    /// Answers one connection on 127.0.0.1 with `reply`, then closes it.
    fn one_reply_server(reply: &'static str) -> u16 {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        port
    }

    #[test]
    fn daemon_reachable_check_warns_on_an_address_that_does_not_resolve() {
        let check = check_daemon_reachable_impl("not a host", 8765);
        assert_eq!(check.status, Status::Warn);
        assert_eq!(check.message, "invalid address not a host:8765");
        assert_eq!(check.hint, None);
    }

    #[test]
    fn daemon_reachable_check_warns_on_a_connection_closed_with_no_answer() {
        let port = one_reply_server("");
        let check = check_daemon_reachable_impl("127.0.0.1", port);
        assert_eq!(check.status, Status::Warn);
        assert_eq!(check.message, format!("daemon at 127.0.0.1:{port} not responding to HTTP"));
        assert!(check.hint.unwrap().contains("run `darkmux serve`"));
    }

    #[test]
    fn a_socket_that_refuses_timeouts_warns_instead_of_reading() {
        let check = socket_timeouts_refused_row("127.0.0.1:8765");
        assert_eq!(check.status, Status::Warn);
        assert!(check.message.starts_with("daemon at 127.0.0.1:8765 answered TCP but"), "{}", check.message);
        assert!(check.hint.is_some());
    }

    #[test]
    fn daemon_reachable_check_quotes_the_status_line_of_a_failing_answer() {
        let port = one_reply_server("HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n");
        let check = check_daemon_reachable_impl("127.0.0.1", port);
        assert_eq!(check.status, Status::Warn);
        assert_eq!(
            check.message,
            format!("daemon not responding correctly at 127.0.0.1:{port}: HTTP/1.1 503 Service Unavailable")
        );
        assert!(check.hint.unwrap().contains(&format!("port {port} may be held by another process")));
    }

    #[test]
    fn daemon_reachable_check_warns_when_unreachable() {
        // Nothing listens on this port.
        let check = check_daemon_reachable_impl("127.0.0.1", 59999);

        assert_eq!(check.status, Status::Warn);
        assert!(check.message.contains("connection refused"));
        assert!(check
            .hint
            .as_ref()
            .unwrap_or(&String::new())
            .contains("darkmux serve"));
    }

    /// Why: #3795.
    #[test]
    fn a_relative_skills_dir_fails_the_skills_source_check() {
        let fail = relative_skills_dir_status(Some("dirs.skills is a relative path (skills) ...".into()));
        assert_eq!(fail.status, Status::Fail);
        assert!(fail.message.contains("(skills)"), "{}", fail.message);
        assert_eq!(relative_skills_dir_status(None).status, Status::Pass);
    }

    /// Why: #2664.
    #[test]
    fn a_relative_home_fails_the_darkmux_home_check() {
        let fail = relative_home_status(Some("DARKMUX_HOME is a relative path (.dmrel) ...".into()));
        assert_eq!(fail.status, Status::Fail);
        assert!(fail.message.contains(".dmrel"), "{}", fail.message);
        assert_eq!(relative_home_status(None).status, Status::Pass);
    }

    fn ignored_project_check(files: &[&str], home_rel: Option<&str>) -> Check {
        let tmp = tempfile::TempDir::new().unwrap();
        for f in files {
            let path = tmp.path().join(f);
            if f.ends_with('/') {
                std::fs::create_dir_all(&path).unwrap();
            } else {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, "{}").unwrap();
            }
        }
        let prev_cwd = std::env::current_dir().unwrap();
        let prev_home = std::env::var("DARKMUX_HOME").ok();
        unsafe {
            match home_rel {
                Some(h) => std::env::set_var("DARKMUX_HOME", tmp.path().join(h)),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
        std::env::set_current_dir(tmp.path()).unwrap();
        let check = check_ignored_project_darkmux();
        std::env::set_current_dir(prev_cwd).unwrap();
        unsafe {
            match prev_home {
                Some(h) => std::env::set_var("DARKMUX_HOME", h),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
        check
    }

    #[serial_test::serial]
    #[test]
    fn a_repo_darkmux_dir_holding_only_per_repo_files_is_a_pass() {
        let c = ignored_project_check(&[".darkmux/lessons.db", ".darkmux/conventions.json"], None);
        assert_eq!(c.status, Status::Pass, "{}", c.message);
    }

    #[serial_test::serial]
    #[test]
    fn stranded_project_contents_are_named_and_relocation_is_offered_only_for_root_files() {
        let c = ignored_project_check(&[".darkmux/lessons.db", ".darkmux/missions/x.json"], None);
        assert_eq!(c.status, Status::Warn);
        assert!(c.message.contains("missions"), "names the stranded entry: {}", c.message);
        assert!(!c.message.contains("lessons.db"), "the per-repo file is not stranded: {}", c.message);
        assert!(c.hint.as_deref().is_some_and(|h| !h.contains("DARKMUX_HOME=")), "{:?}", c.hint);

        let c = ignored_project_check(&[".darkmux/config.json"], None);
        assert_eq!(c.status, Status::Warn);
        assert!(c.hint.as_deref().is_some_and(|h| h.contains("DARKMUX_HOME=")), "{:?}", c.hint);
    }

    #[serial_test::serial]
    #[test]
    fn a_cwd_dot_darkmux_json_registry_is_named_as_ignored() {
        let c = ignored_project_check(&[".darkmux.json"], None);
        assert_eq!(c.status, Status::Warn);
        assert!(c.message.contains(".darkmux.json"), "{}", c.message);
        assert!(c.hint.as_deref().is_some_and(|h| h.contains("profiles.json")), "{:?}", c.hint);
    }

    #[serial_test::serial]
    #[test]
    fn a_project_dir_adopted_via_darkmux_home_or_absent_is_a_pass() {
        let adopted = ignored_project_check(&[".darkmux/config.json"], Some(".darkmux"));
        assert_eq!(adopted.status, Status::Pass, "{}", adopted.message);
        let absent = ignored_project_check(&[], None);
        assert_eq!(absent.status, Status::Pass, "{}", absent.message);
    }


    /// Points `DARKMUX_HOME` at a tempdir until dropped.
    struct CrewRootGuard {
        prev: Option<String>,
        _tmp: tempfile::TempDir,
        root: std::path::PathBuf,
    }

    impl CrewRootGuard {
        fn new() -> Self {
            let tmp = tempfile::TempDir::new().expect("tempdir");
            let root = tmp.path().to_path_buf();
            let prev = std::env::var("DARKMUX_HOME").ok();
            // SAFETY: tests using this guard MUST be #[serial].
            unsafe {
                std::env::set_var("DARKMUX_HOME", &root);
            }
            Self { prev, _tmp: tmp, root }
        }

        fn path(&self) -> &std::path::Path {
            &self.root
        }
    }

    impl Drop for CrewRootGuard {
        fn drop(&mut self) {
            // SAFETY: tests using this guard MUST be #[serial].
            unsafe {
                match &self.prev {
                    Some(v) => std::env::set_var("DARKMUX_HOME", v),
                    None => std::env::remove_var("DARKMUX_HOME"),
                }
            }
        }
    }


    /// The shape a pre-4.0 user tier can hold; the skill it names is gone: #2912.
    const LEFTOVER_MISSION_COMPILER: &str = r#"{
      "id": "mission-compiler",
      "description": "Utility-family role that takes unstructured intent.",
      "skills": ["mission-compiling"],
      "tool_palette": {"allow": ["read"], "deny": ["edit", "write", "exec", "process"]},
      "escalation_contract": "bail-with-explanation",
      "role_family": "utility"
    }"#;

    #[serial_test::serial]
    #[test]
    fn role_skill_references_pass_for_the_builtin_set() {
        let _guard = CrewRootGuard::new();
        let check = check_role_skill_references();
        assert_eq!(check.status, Status::Pass, "{}", check.message);
    }

    #[serial_test::serial]
    #[test]
    fn role_skill_references_warn_naming_file_skill_and_fix() {
        let guard = CrewRootGuard::new();
        let roles = guard.path().join("roles");
        std::fs::create_dir_all(&roles).unwrap();
        let file = roles.join("mission-compiler.json");
        std::fs::write(&file, LEFTOVER_MISSION_COMPILER).unwrap();
        let check = check_role_skill_references();
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.message.contains("mission-compiler"), "names the role: {}", check.message);
        assert!(check.message.contains("mission-compiling"), "names the skill: {}", check.message);
        assert!(
            check.message.contains(&file.display().to_string()),
            "names the file: {}",
            check.message
        );
        let hint = check.hint.expect("a fix");
        assert!(hint.contains("remove `mission-compiling`"), "the exact edit: {hint}");
    }

    fn report_of(checks: Vec<Check>) -> DoctorReport {
        DoctorReport { checks }
    }

    fn state_row(name: &str, status: Status) -> Check {
        Check { name: name.into(), status, message: "m".into(), hint: None }
    }

    #[test]
    fn doctor_points_at_the_upgrade_skill_only_when_a_retired_key_is_found() {
        for name in [
            RETIRED_ENV_CHECK_NAME,
            "user file keys: profiles.json",
        ] {
            let r = report_of(vec![state_row("unrelated", Status::Pass), state_row(name, Status::Fail)]);
            let pointer = upgrade_skill_pointer(&r).unwrap_or_else(|| panic!("{name} must point at the skill"));
            assert!(pointer.contains("upgrade skill") && pointer.contains(UPGRADE_SKILL_URL), "{pointer}");
        }
        let clean = report_of(vec![state_row(RETIRED_ENV_CHECK_NAME, Status::Pass), state_row("unrelated", Status::Fail)]);
        assert!(upgrade_skill_pointer(&clean).is_none(), "an unrelated failure is not an upgrade finding");
    }


    /// Points `DARKMUX_PROFILES` at a tempdir until dropped.
    struct ConfigPathGuard {
        prev: Option<String>,
        _tmp: tempfile::TempDir,
    }

    impl ConfigPathGuard {
        fn at_tempfile(filename: &str) -> (Self, std::path::PathBuf) {
            let tmp = tempfile::TempDir::new().expect("tempdir");
            let path = tmp.path().join(filename);
            std::fs::create_dir_all(tmp.path()).unwrap();
            let prev = std::env::var("DARKMUX_PROFILES").ok();
            // SAFETY: tests using this guard MUST be #[serial].
            unsafe {
                std::env::set_var("DARKMUX_PROFILES", &path);
            }
            (Self { prev, _tmp: tmp }, path)
        }
    }

    impl Drop for ConfigPathGuard {
        fn drop(&mut self) {
            // SAFETY: tests using this guard MUST be #[serial].
            unsafe {
                match &self.prev {
                    Some(v) => std::env::set_var("DARKMUX_PROFILES", v),
                    None => std::env::remove_var("DARKMUX_PROFILES"),
                }
            }
        }
    }


    /// What a caller with no wider registry has.
    fn tier1_catalog() -> darkmux_crew::mission_config::KindCatalog {
        darkmux_crew::step_kinds::StepKindRegistry::with_builtins().catalog()
    }

    #[serial_test::serial]
    #[test]
    fn check_mission_config_registry_passes_on_embedded_builtins_only() {
        // The embedded configs use kinds a Tier 1 catalog does not know: a note, never blocking.
        let _guard = CrewRootGuard::new();
        let check = check_mission_config_registry(&tier1_catalog());
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.contains("review"), "{}", check.message);
        assert!(check.message.contains("coder-phase"), "{}", check.message);
        assert!(check.message.contains("embedded"), "{}", check.message);
        assert!(check.message.contains("Tier 3"), "{}", check.message);
    }

    #[serial_test::serial]
    #[test]
    fn check_mission_config_registry_warns_on_dangling_depends_on() {
        let guard = CrewRootGuard::new();
        std::fs::create_dir_all(guard.path().join("mission-configs")).unwrap();
        std::fs::write(
            guard.path().join("mission-configs").join("broken-deps.json"),
            r#"{
                "id": "broken-deps",
                "name": "Broken Deps",
                "phases": [
                    {"id": "p1", "tasks": [
                        {"id": "t1", "depends_on": ["ghost-task"], "steps": [
                            {"id": "s1", "kind": "dispatch.internal"}
                        ]}
                    ]}
                ]
            }"#,
        )
        .unwrap();

        let check = check_mission_config_registry(&tier1_catalog());
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.message.contains("broken-deps"), "{}", check.message);
        assert!(check.message.contains("ghost-task"), "{}", check.message);
        assert!(check.hint.is_some());
    }

    /// Why: #2312, #2430.
    #[serial_test::serial]
    #[test]
    fn check_mission_config_registry_flags_a_miswired_task_and_a_retired_kind_id() {
        use darkmux_crew::mission_config::{KindCatalog, KindPorts};
        let guard = CrewRootGuard::new();
        std::fs::create_dir_all(guard.path().join("mission-configs")).unwrap();
        std::fs::write(
            guard.path().join("mission-configs").join("miswired.json"),
            r#"{"id": "miswired", "name": "Miswired", "phases": [{"id": "p1", "tasks": [
                {"id": "producer", "steps": [{"id": "ps", "kind": "procedural.shell"}]},
                {"id": "consumer", "depends_on": ["producer"], "steps": [{"id": "cs", "kind": "dispatch.unit"}]},
                {"id": "old", "steps": [{"id": "os", "kind": "crawl.unit"}]}
            ]}]}"#,
        )
        .unwrap();
        let mut catalog = tier1_catalog();
        catalog.insert(
            "dispatch.unit",
            KindPorts { requires: vec!["plan.sites".into()], ..KindPorts::default() },
        );
        let check = check_mission_config_registry(&catalog);
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.message.contains("miswired"), "{}", check.message);
        assert!(check.message.contains("plan.sites"), "the wiring miss is named: {}", check.message);
        assert!(check.message.contains("renamed to"), "the retired id is named: {}", check.message);
        assert!(check.message.contains("miswired.json"), "the file to edit is named: {}", check.message);
        assert!(
            check.message.contains("rename `crawl.unit` to `dispatch.unit` and `crawl.summary` to `dispatch.summary`"),
            "both replacements are named: {}",
            check.message
        );
        // The same document against an ids-only catalog sees no wiring miss.
        let blind = check_mission_config_registry(&KindCatalog::from_ids(&["procedural.shell", "dispatch.unit"]));
        assert!(!blind.message.contains("plan.sites"), "{}", blind.message);
    }

    #[serial_test::serial]
    #[test]
    fn check_mission_config_registry_warns_on_malformed_json() {
        let guard = CrewRootGuard::new();
        std::fs::create_dir_all(guard.path().join("mission-configs")).unwrap();
        std::fs::write(guard.path().join("mission-configs").join("busted.json"), "{not valid json").unwrap();

        let check = check_mission_config_registry(&tier1_catalog());
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.message.contains("busted"), "{}", check.message);
        assert!(check.message.contains("failed to parse"), "{}", check.message);
    }

    #[serial_test::serial]
    #[test]
    fn check_mission_config_registry_reports_only_the_bad_config_when_mixed() {
        let guard = CrewRootGuard::new();
        std::fs::create_dir_all(guard.path().join("mission-configs")).unwrap();
        std::fs::write(
            guard.path().join("mission-configs").join("good.json"),
            r#"{"id":"good","name":"Good"}"#,
        )
        .unwrap();
        std::fs::write(
            guard.path().join("mission-configs").join("bad.json"),
            r#"{"id":"","name":"Bad"}"#,
        )
        .unwrap();

        let check = check_mission_config_registry(&tier1_catalog());
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.message.contains("\"bad\""), "{}", check.message);
    }

    /// A stale user copy is never silently accepted. Why: #1284.
    #[serial_test::serial]
    #[test]
    fn check_mission_config_registry_warns_when_user_tier_copy_is_on_an_older_major() {
        let guard = CrewRootGuard::new();
        std::fs::create_dir_all(guard.path().join("mission-configs")).unwrap();
        std::fs::write(
            guard.path().join("mission-configs").join("review.json"),
            r#"{"id":"review","name":"PR Review (stale user copy)","schema_version":"1.0"}"#,
        )
        .unwrap();

        let check = check_mission_config_registry(&tier1_catalog());
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.message.contains("schema_version \"1.0\" (major 1)"), "{}", check.message);
        // Derived from the constant, so a major bump cannot make it stale: #2004.
        let bin_major = darkmux_crew::mission_config::MISSION_CONFIG_SCHEMA
            .split('.')
            .next()
            .unwrap();
        assert!(
            check.message.contains(&format!(
                "MISSION_CONFIG_SCHEMA \"{}\" (major {bin_major})",
                darkmux_crew::mission_config::MISSION_CONFIG_SCHEMA
            )),
            "{}",
            check.message
        );
        assert!(check.message.contains("major-version mismatch"), "{}", check.message);
    }

    #[serial_test::serial]
    #[test]
    fn check_mission_config_registry_notes_a_user_tier_config_on_an_older_major() {
        let guard = CrewRootGuard::new();
        std::fs::create_dir_all(guard.path().join("mission-configs")).unwrap();
        std::fs::write(
            guard.path().join("mission-configs").join("mine-older.json"),
            r#"{"id":"mine-older","name":"Mine","schema_version":"3.5"}"#,
        )
        .unwrap();

        let check = check_mission_config_registry(&tier1_catalog());
        assert!(check.message.contains("mine-older.json"), "{}", check.message);
        assert!(
            check.message.contains("schema major (3) is older than this darkmux's (4)"),
            "{}",
            check.message
        );
    }

    #[serial_test::serial]
    #[test]
    fn check_mission_config_registry_has_no_older_major_note_at_the_current_major() {
        let guard = CrewRootGuard::new();
        std::fs::create_dir_all(guard.path().join("mission-configs")).unwrap();
        std::fs::write(
            guard.path().join("mission-configs").join("mine-current.json"),
            format!(
                r#"{{"id":"mine-current","name":"Mine","schema_version":"{}"}}"#,
                darkmux_crew::mission_config::MISSION_CONFIG_SCHEMA
            ),
        )
        .unwrap();

        let check = check_mission_config_registry(&tier1_catalog());
        assert!(!check.message.contains("is older than this darkmux's"), "{}", check.message);
    }

    /// An older minor is not a validation failure, so it must not count as an issue. Why: #2428.
    #[serial_test::serial]
    #[test]
    fn check_mission_config_registry_passes_when_user_tier_trails_by_a_minor() {
        let (bin_major, bin_minor) = {
            let mut it = darkmux_crew::mission_config::MISSION_CONFIG_SCHEMA.split('.');
            (
                it.next().unwrap().parse::<u32>().unwrap(),
                it.next().unwrap_or("0").parse::<u32>().unwrap(),
            )
        };
        if bin_minor == 0 {
            // At `x.0` there is no trailing minor to build.
            return;
        }
        let doc_version = format!("{bin_major}.{}", bin_minor - 1);

        let guard = CrewRootGuard::new();
        std::fs::create_dir_all(guard.path().join("mission-configs")).unwrap();
        std::fs::write(
            guard.path().join("mission-configs").join("review.json"),
            format!(
                r#"{{"id":"review","name":"PR Review (one minor behind)","schema_version":"{doc_version}"}}"#
            ),
        )
        .unwrap();

        let check = check_mission_config_registry(&tier1_catalog());
        assert_eq!(
            check.status,
            Status::Pass,
            "a same-major minor trail validates cleanly and must not block: {}",
            check.message
        );
        assert!(
            !check.message.contains("issue("),
            "must not be counted as an 'N issue(s)' finding: {}",
            check.message
        );
    }

    /// Why: #1684, #2428.
    #[serial_test::serial]
    #[test]
    fn check_mission_config_registry_is_quiet_for_a_user_tier_copy_trailing_the_current_minor() {
        // Derived from the constant, so a schema bump cannot change which branch this tests: #2004.
        // At `x.0` there is no trailing minor, so it checks the current schema instead.
        let (bin_major, bin_minor) = {
            let mut it = darkmux_crew::mission_config::MISSION_CONFIG_SCHEMA.split('.');
            (
                it.next().unwrap().parse::<u32>().unwrap(),
                it.next().unwrap_or("0").parse::<u32>().unwrap(),
            )
        };
        let doc_version = format!("{bin_major}.{}", bin_minor.saturating_sub(1));

        let guard = CrewRootGuard::new();
        std::fs::create_dir_all(guard.path().join("mission-configs")).unwrap();
        std::fs::write(
            guard.path().join("mission-configs").join("review.json"),
            format!(
                r#"{{"id":"review","name":"PR Review (pre-panel user copy)","schema_version":"{doc_version}"}}"#
            ),
        )
        .unwrap();

        let check = check_mission_config_registry(&tier1_catalog());

        if bin_minor == 0 {
            assert_eq!(
                check.status,
                Status::Pass,
                "a document at the CURRENT schema must draw no drift finding: {}",
                check.message
            );
            return;
        }

        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(
            check.message.contains(&format!("declares schema {doc_version}")),
            "{}",
            check.message
        );
        assert!(
            !check.message.contains("issue("),
            "a minor trail must not be counted as an 'N issue(s)' finding: {}",
            check.message
        );
    }


    /// An id with an embedded fallback and a user-only id read the same. Why: #1917, #2428.
    #[serial_test::serial]
    #[test]
    fn check_mission_config_registry_is_quiet_for_a_minor_trail_regardless_of_fallback() {
        let guard = CrewRootGuard::new();
        std::fs::create_dir_all(guard.path().join("mission-configs")).unwrap();
        let (major, minor) =
            parse_major_minor(darkmux_crew::mission_config::MISSION_CONFIG_SCHEMA).expect("valid constant");
        // At `x.0` there is no trailing minor to build, and `minor - 1` would underflow: #1919.
        if minor == 0 {
            return;
        }
        let trailing = format!("{major}.{}", minor - 1);
        std::fs::write(
            guard.path().join("mission-configs").join("review.json"),
            format!(r#"{{"id":"review","name":"PR Review (trailing)","schema_version":"{trailing}"}}"#),
        )
        .unwrap();
        std::fs::write(
            guard.path().join("mission-configs").join("totally-custom-1917.json"),
            format!(
                r#"{{"id":"totally-custom-1917","name":"Operator's own verb","schema_version":"{trailing}"}}"#
            ),
        )
        .unwrap();

        let check = check_mission_config_registry(&tier1_catalog());
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(
            !check.message.contains("delete it"),
            "an informational note has nothing to remedy — must never suggest deleting: {}",
            check.message
        );
    }

    /// Preflight refuses it, so this check must not call it clean. Why: #3035.
    #[serial_test::serial]
    #[test]
    fn a_newer_mission_config_is_refused_once_and_the_registry_check_does_not_contradict_it() {
        let (major, minor) =
            parse_major_minor(darkmux_crew::mission_config::MISSION_CONFIG_SCHEMA).expect("valid constant");
        for ahead in [format!("{major}.{}", minor + 1), format!("{}.0", major + 1)] {
            let guard = CrewRootGuard::new();
            std::fs::create_dir_all(guard.path().join("mission-configs")).unwrap();
            std::fs::write(
                guard.path().join("mission-configs").join("review.json"),
                format!(r#"{{"id":"review","name":"From a newer darkmux","schema_version":"{ahead}"}}"#),
            )
            .unwrap();

            let registry = check_mission_config_registry(&tier1_catalog());
            let text = format!("{} {}", registry.message, registry.hint.clone().unwrap_or_default());
            for claim in ["swallowed", "complete green", "parses cleanly", "lands in `extras`"] {
                assert!(!text.contains(claim), "{ahead}: the registry check contradicts the refusal ({claim}): {text}");
            }
            assert!(!registry.message.contains(&format!("declares schema {ahead}")), "{ahead}: {}", registry.message);

            let rows = check_user_file_keys();
            let row = rows.iter().find(|r| r.name.contains("review.json")).expect("the gate reports the file");
            assert_eq!(row.status, Status::Fail);
            assert!(row.message.contains("written by a newer darkmux"), "{}", row.message);
            assert!(row.message.contains("Upgrade darkmux. Refused at preflight by: mission launch"), "single period: {}", row.message);
            assert!(!row.message.contains(".."), "{}", row.message);
        }
    }

    /// Why: #3035.
    #[test]
    fn the_hint_for_a_newer_file_does_not_claim_a_fallback_to_defaults() {
        use darkmux_types::user_files::{FileProblem, Problem, UserFileKind};
        for kind in UserFileKind::ALL {
            let p = FileProblem {
                kind,
                path: "x.json".into(),
                problem: Problem::Newer { file_version: "99.0".into(), known: "1.0".into() },
                note: None,
            };
            let hint = user_file_hint(&p);
            assert!(hint.contains("upgrade darkmux") && hint.contains("refuses it at preflight"), "{kind:?}: {hint}");
            assert!(!hint.contains("falls back") && !hint.contains("fails to load"), "{kind:?}: {hint}");
        }
    }

    /// An operator reads these notes most when doctor already warns about something else. Why: #2428.
    #[serial_test::serial]
    #[test]
    fn check_mission_config_registry_keeps_informational_notes_when_another_config_blocks() {
        let guard = CrewRootGuard::new();
        std::fs::create_dir_all(guard.path().join("mission-configs")).unwrap();
        let (major, minor) =
            parse_major_minor(darkmux_crew::mission_config::MISSION_CONFIG_SCHEMA).expect("valid constant");
        // At `x.0` there is no trailing minor to build.
        if minor == 0 {
            return;
        }
        let trailing = format!("{major}.{}", minor - 1);
        // An empty `name` blocks on its own.
        std::fs::write(
            guard.path().join("mission-configs").join("nameless.json"),
            r#"{"id":"nameless","name":"","schema_version":"4.0"}"#,
        )
        .unwrap();
        std::fs::write(
            guard.path().join("mission-configs").join("trailer.json"),
            format!(
                r#"{{"id":"trailer","name":"Operator's own","schema_version":"{trailing}"}}"#
            ),
        )
        .unwrap();

        let check = check_mission_config_registry(&tier1_catalog());
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(
            check.message.contains("nameless"),
            "the blocking config is still named: {}",
            check.message
        );
        assert!(
            check.message.contains(&format!("declares schema {trailing}")),
            "the trailing-minor note must survive an unrelated blocking config: {}",
            check.message
        );
        assert!(
            check.message.contains("Tier 1 registry"),
            "the step-kind note must survive an unrelated blocking config: {}",
            check.message
        );
    }

    /// Why: #1648.
    #[serial_test::serial]
    #[test]
    fn check_mission_config_registry_is_quiet_when_user_tier_minor_matches() {
        let guard = CrewRootGuard::new();
        std::fs::create_dir_all(guard.path().join("mission-configs")).unwrap();
        std::fs::write(
            guard.path().join("mission-configs").join("review.json"),
            format!(
                r#"{{"id":"review","name":"PR Review (current)","schema_version":"{}"}}"#,
                darkmux_crew::mission_config::MISSION_CONFIG_SCHEMA
            ),
        )
        .unwrap();

        let check = check_mission_config_registry(&tier1_catalog());
        assert!(
            !check.message.contains("declares schema"),
            "a current-schema user copy must not trip any drift warning: {}",
            check.message
        );
    }


    /// A value with a `/` is checked on disk, so an unset `PATH` cannot hide it. Why: #2149.
    #[serial_test::serial]
    #[test]
    fn check_lms_binary_checks_a_path_bearing_value_directly_without_needing_path() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("lms");
        std::fs::write(&fake, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let prev_lms_bin = std::env::var("DARKMUX_LMS_BIN").ok();
        let prev_path = std::env::var("PATH").ok();
        unsafe {
            std::env::set_var("DARKMUX_LMS_BIN", fake.to_str().unwrap());
            std::env::remove_var("PATH");
        }

        let check = check_lms_binary();

        unsafe {
            match prev_lms_bin {
                Some(v) => std::env::set_var("DARKMUX_LMS_BIN", v),
                None => std::env::remove_var("DARKMUX_LMS_BIN"),
            }
            match prev_path {
                Some(v) => std::env::set_var("PATH", v),
                None => std::env::remove_var("PATH"),
            }
        }

        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(
            check.message.contains("at that path"),
            "must resolve via the direct filesystem check, not a PATH search: {}",
            check.message
        );
        assert!(
            check.message.contains("via DARKMUX_LMS_BIN"),
            "must name the resolving tier: {}",
            check.message
        );
    }

    /// The config file is the durable fix; the env var is an override. Why: #2149.
    #[serial_test::serial]
    #[test]
    fn check_lms_binary_fail_names_config_set_as_the_durable_remedy() {
        let prev = std::env::var("DARKMUX_LMS_BIN").ok();
        // No `/`, so this takes the `PATH` search.
        unsafe { std::env::set_var("DARKMUX_LMS_BIN", "darkmux-doctor-test-nonexistent-lms-2149") };

        let check = check_lms_binary();

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_LMS_BIN", v),
                None => std::env::remove_var("DARKMUX_LMS_BIN"),
            }
        }

        assert_eq!(check.status, Status::Fail, "{}", check.message);
        let hint = check.hint.expect("a FAIL always carries a remedy");
        assert!(
            hint.contains("darkmux config set lms_bin"),
            "the durable mechanism must be named first: {hint}"
        );
        assert!(
            hint.contains("DARKMUX_LMS_BIN overrides"),
            "the env var must be framed as the OVERRIDE, not the primary mechanism: {hint}"
        );
    }

    /// Why: #2498.
    #[serial_test::serial]
    #[test]
    fn check_lms_binary_resolves_from_config_tier_and_names_it() {
        use darkmux_types::config::DarkmuxConfig;

        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("lms");
        std::fs::write(&fake, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let prev_lms_bin = std::env::var("DARKMUX_LMS_BIN").ok();
        unsafe { std::env::remove_var("DARKMUX_LMS_BIN") };

        let cfg = DarkmuxConfig { lms_bin: Some(fake.to_str().unwrap().to_string()), ..Default::default() };
        let _guard = darkmux_types::config_access::set_config_for_test(cfg);

        let check = check_lms_binary();

        drop(_guard);
        unsafe {
            match prev_lms_bin {
                Some(v) => std::env::set_var("DARKMUX_LMS_BIN", v),
                None => std::env::remove_var("DARKMUX_LMS_BIN"),
            }
        }

        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(
            check.message.contains("at that path"),
            "a config.lms_bin path value resolves via the direct filesystem \
             check, same as the env-tier equivalent: {}",
            check.message
        );
        assert!(
            check.message.contains("via config.lms_bin"),
            "must resolve from AND name the CONFIG tier, not env or the \
             built-in default: {}",
            check.message
        );
    }

    /// Every `lms` spawn runs from `/`, so both sides need the path resolved once. Why: #2533.
    #[serial_test::serial]
    #[test]
    fn check_lms_binary_and_the_spawn_agree_on_a_relative_lms_bin() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("bin")).unwrap();
        let fake = dir.path().join("bin").join("lms");
        std::fs::write(&fake, "#!/bin/sh\necho '[]'\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let prev_lms_bin = std::env::var("DARKMUX_LMS_BIN").ok();
        let prev_cwd = std::env::current_dir().unwrap();
        unsafe { std::env::set_var("DARKMUX_LMS_BIN", "./bin/lms") };
        std::env::set_current_dir(dir.path()).unwrap();

        let check = check_lms_binary();
        let spawned = darkmux_profiles::engine::local().loaded();

        std::env::set_current_dir(prev_cwd).unwrap();
        unsafe {
            match prev_lms_bin {
                Some(v) => std::env::set_var("DARKMUX_LMS_BIN", v),
                None => std::env::remove_var("DARKMUX_LMS_BIN"),
            }
        }

        assert_eq!(check.status, Status::Pass, "{}", check.message);
        let spawned = spawned.map_err(|e| format!("{e:#}"));
        assert_eq!(
            spawned.as_ref().map(Vec::len),
            Ok(0),
            "doctor said PASS, so the spawn must reach the same binary: {spawned:?}"
        );
    }

    #[test]
    fn parse_major_minor_accepts_two_part_versions_and_rejects_garbage() {
        assert_eq!(parse_major_minor("1.1"), Some((1, 1)));
        assert_eq!(parse_major_minor("1.0.5"), Some((1, 0)), "extra segments tolerated");
        assert_eq!(parse_major_minor("1"), None, "no minor segment");
        assert_eq!(parse_major_minor("not-a-version"), None);
    }


    /// Why: #1282.
    #[serial_test::serial]
    #[test]
    fn check_profile_registry_warns_and_names_quarantined_entry() {
        let (_guard, config_path) = ConfigPathGuard::at_tempfile("profiles.json");
        std::fs::write(
            &config_path,
            r#"{"profiles":{
                    "fast":{"models":[{"id":"a","n_ctx":1000}]},
                    "broken":{"models":[{"n_ctx":32000}]}
                }}"#,
        )
        .unwrap();

        let check = check_profile_registry();
        assert_eq!(check.status, Status::Warn);
        assert!(check.message.contains("quarantined profile \"broken\""), "{}", check.message);
        assert!(check.message.contains("missing field `id`"), "{}", check.message);
        assert!(!check.message.contains("quarantined profile \"fast\""));
        assert!(check.hint.is_some());
    }

    /// Why: #1282.
    #[serial_test::serial]
    #[test]
    fn check_profile_registry_warns_on_local_model_without_n_ctx() {
        let (_guard, config_path) = ConfigPathGuard::at_tempfile("profiles.json");
        std::fs::write(
            &config_path,
            r#"{"profiles":{"ctxless":{"models":[{"id":"local-a"}]}}}"#,
        )
        .unwrap();

        let check = check_profile_registry();
        assert_eq!(check.status, Status::Warn);
        assert!(check.message.contains("ctxless"), "{}", check.message);
        assert!(check.message.contains("local-a"), "{}", check.message);
        assert!(check.message.contains("n_ctx"), "{}", check.message);
    }

    /// A hosted model has no local context to declare. Why: #1282.
    #[serial_test::serial]
    #[test]
    fn check_profile_registry_passes_on_endpoint_model_without_n_ctx() {
        let (_guard, config_path) = ConfigPathGuard::at_tempfile("profiles.json");
        std::fs::write(
            &config_path,
            r#"{"profiles":{"cloud":{"models":[
                    {"id":"gpt-4o","endpoint":"azure"}
                ]}},
                "endpoints":{"azure":{"url":"https://example.azure.com/openai"}}}"#,
        )
        .unwrap();

        let check = check_profile_registry();
        assert_eq!(check.status, Status::Pass, "{}", check.message);
    }


    #[serial_test::serial]
    #[test]
    fn a_present_registry_that_fails_to_load_shows_its_cause_and_not_init() {
        let (_guard, config_path) = ConfigPathGuard::at_tempfile("profiles.json");
        std::fs::write(
            &config_path,
            r#"{"profiles":{"p":{"models":[{"id":"a","n_ctx":1}]}},"internal":{"utility":"util-4b"}}"#,
        )
        .unwrap();
        let check = check_profile_registry();
        assert_eq!(check.status, Status::Fail);
        assert!(check.message.contains("bare string"), "the cause is shown: {}", check.message);
        assert!(check.message.contains("\"n_ctx\": <the window"), "with its fix: {}", check.message);
        let hint = check.hint.unwrap_or_default();
        assert!(!hint.contains("darkmux init"), "init does not fix an existing file: {hint}");
        assert!(hint.contains("user file keys"), "points at the row listing every problem: {hint}");
    }

    #[serial_test::serial]
    #[test]
    fn an_absent_registry_suggests_init() {
        let (_guard, _absent) = ConfigPathGuard::at_tempfile("profiles.json");
        let check = check_profile_registry();
        assert_eq!(check.status, Status::Fail);
        assert!(check.hint.as_deref().is_some_and(|h| h.contains("darkmux init")), "{:?}", check.hint);
    }

    #[serial_test::serial]
    #[test]
    fn every_refused_shape_in_an_unloadable_registry_is_named_in_one_run() {
        let (_guard, config_path) = ConfigPathGuard::at_tempfile("profiles.json");
        std::fs::write(
            &config_path,
            serde_json::json!({
                "profiles": {"p": {"models": [
                    {"id": "m", "n_ctx": 1, "role": "primary"},
                    {"id": "g", "endpoint": {"url": "https://api.example/v1"}}
                ]}},
                "internal": {"utility": "util-4b"}
            })
            .to_string(),
        )
        .unwrap();
        let rows = check_user_file_keys();
        let text: String = rows.iter().map(|r| r.message.as_str()).collect::<Vec<_>>().join("\n");
        assert!(text.contains("internal.utility") && text.contains("bare string"), "{text}");
        assert!(text.contains("profiles.p.models[0].role"), "{text}");
        assert!(text.contains("profiles.p.models[1].endpoint"), "{text}");
    }


    #[serial_test::serial]
    #[test]
    fn check_unmanaged_endpoint_credentials_passes_when_no_endpoint_declared() {
        let (_guard, config_path) = ConfigPathGuard::at_tempfile("profiles.json");
        let registry_json = r#"{
            "profiles": {
                "local-profile": {
                    "models": [{"id": "primary-x", "n_ctx": 100000}]
                }
            }
        }"#;
        std::fs::write(&config_path, registry_json).unwrap();

        let check = checks_credentials::check_unmanaged_endpoint_credentials();
        assert_eq!(check.status, Status::Pass);
        assert!(check.message.contains("no profile models declare a remote endpoint"));
    }

    #[serial_test::serial]
    #[test]
    fn check_unmanaged_endpoint_credentials_passes_when_endpoint_has_no_auth() {
        // No auth block is valid: an unauthenticated proxy has none.
        let (_guard, config_path) = ConfigPathGuard::at_tempfile("profiles.json");
        let registry_json = r#"{
            "profiles": {
                "proxy-profile": {
                    "models": [{
                        "id": "proxy-model",
                        "n_ctx": 32768,
                        "endpoint": "proxy"
                    }]
                }
            },
            "endpoints": { "proxy": { "url": "http://localhost:8080/v1" } }
        }"#;
        std::fs::write(&config_path, registry_json).unwrap();

        let check = checks_credentials::check_unmanaged_endpoint_credentials();
        assert_eq!(check.status, Status::Pass);
        assert!(check.message.contains("no profile models declare a remote endpoint"));
    }

    #[serial_test::serial]
    #[test]
    fn check_unmanaged_endpoint_credentials_warns_when_keychain_field_missing() {
        let (_guard, config_path) = ConfigPathGuard::at_tempfile("profiles.json");
        let registry_json = r#"{
            "profiles": {
                "azure-profile": {
                    "models": [{
                        "id": "gpt-4o",
                        "n_ctx": 128000,
                        "endpoint": "azure"
                    }]
                }
            },
            "endpoints": { "azure": {
                "url": "https://x.cognitiveservices.azure.com/openai/deployments/gpt-4o",
                "auth": { "type": "api-key" }
            } }
        }"#;
        std::fs::write(&config_path, registry_json).unwrap();

        let check = checks_credentials::check_unmanaged_endpoint_credentials();
        assert_eq!(check.status, Status::Warn);
        assert!(check.message.contains("endpoint `azure`"), "{}", check.message);
        assert!(check.message.contains("no credential source resolved"), "{}", check.message);
        assert!(check.message.contains("endpoint.auth.keychain"), "{}", check.message);
        assert!(check.message.contains("key_env"), "{}", check.message);
    }

    #[serial_test::serial]
    #[test]
    fn check_unmanaged_endpoint_credentials_warns_when_keychain_item_absent() {
        let (_guard, config_path) = ConfigPathGuard::at_tempfile("profiles.json");
        let registry_json = r#"{
            "profiles": {
                "azure-profile": {
                    "models": [{
                        "id": "gpt-4o",
                        "n_ctx": 128000,
                        "endpoint": "azure"
                    }]
                }
            },
            "endpoints": { "azure": {
                "url": "https://x.cognitiveservices.azure.com/openai/deployments/gpt-4o",
                "auth": {
                    "type": "api-key",
                    "keychain": "darkmux-doctor-test-definitely-nonexistent-item-xyz123"
                }
            } }
        }"#;
        std::fs::write(&config_path, registry_json).unwrap();

        let check = checks_credentials::check_unmanaged_endpoint_credentials();
        assert_eq!(check.status, Status::Warn);
        assert!(check.message.contains("`darkmux-doctor-test-definitely-nonexistent-item-xyz123`"), "{}", check.message);
        assert!(check.hint.is_some(), "with or without a Keychain, it says what to do");
    }

    #[serial_test::serial]
    #[test]
    fn check_unmanaged_endpoint_credentials_satisfied_by_present_key_env() {
        // A present env var is enough, whatever the keychain holds: #1312.
        let var = "DARKMUX_DOCTOR_TEST_KEY_ENV_1312";
        let prev = std::env::var(var).ok();
        unsafe { std::env::set_var(var, "present-value"); }

        let (_guard, config_path) = ConfigPathGuard::at_tempfile("profiles.json");
        let registry_json = format!(
            r#"{{
            "profiles": {{
                "azure-profile": {{
                    "models": [{{
                        "id": "gpt-4o",
                        "n_ctx": 128000,
                        "endpoint": "azure"
                    }}]
                }}
            }},
            "endpoints": {{ "azure": {{
                "url": "https://x.cognitiveservices.azure.com/openai/deployments/gpt-4o",
                "auth": {{
                    "type": "api-key",
                    "keychain": "darkmux-doctor-test-definitely-nonexistent-item-xyz123",
                    "key_env": "{var}"
                }}
            }} }}
        }}"#
        );
        std::fs::write(&config_path, registry_json).unwrap();

        let check = checks_credentials::check_unmanaged_endpoint_credentials();
        assert_eq!(check.status, Status::Pass, "present key_env should satisfy: {}", check.message);

        unsafe {
            match prev {
                Some(v) => std::env::set_var(var, v),
                None => std::env::remove_var(var),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn probe_unmanaged_endpoints_reports_nothing_to_probe() {
        let (_guard, config_path) = ConfigPathGuard::at_tempfile("profiles.json");
        let registry_json = r#"{
            "profiles": {
                "local-profile": {
                    "models": [{"id": "primary-x", "n_ctx": 100000}]
                }
            }
        }"#;
        std::fs::write(&config_path, registry_json).unwrap();

        let checks = probe_unmanaged_endpoints();
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].status, Status::Pass);
        assert!(checks[0].message.contains("nothing to probe"));
    }

    #[serial_test::serial]
    #[test]
    fn probe_unmanaged_endpoints_probes_once_per_distinct_endpoint_and_reports_cost() {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        // Counts connections, so a dedup regression shows as a second billed call: #1177.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        std::thread::spawn(move || {
            let body = r#"{"model":"served-y","usage":{"total_tokens":9},"choices":[{"message":{"content":"ok"}}]}"#;
            for stream in listener.incoming().take(2) {
                let Ok(mut stream) = stream else { break };
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 8192];
                let _ = stream.read(&mut buf); // request fits one read for this body size
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let (_guard, config_path) = ConfigPathGuard::at_tempfile("profiles.json");
        // The same endpoint and model twice; no auth, so the Keychain is untouched.
        let registry_json = format!(
            r#"{{
            "profiles": {{
                "review-a": {{
                    "models": [{{
                        "id": "gpt-probe",
                        "n_ctx": 128000,
                        "endpoint": "mock"
                    }}]
                }},
                "review-b": {{
                    "models": [{{
                        "id": "gpt-probe",
                        "n_ctx": 128000,
                        "endpoint": "mock"
                    }}]
                }}
            }},
            "endpoints": {{ "mock": {{ "url": "http://127.0.0.1:{port}/v1" }} }}
        }}"#
        );
        std::fs::write(&config_path, registry_json).unwrap();

        let checks = probe_unmanaged_endpoints();
        assert_eq!(checks.len(), 1, "shared endpoint+model probes exactly once");
        assert_eq!(checks[0].status, Status::Pass);
        assert!(checks[0].message.contains("round-trip ok"), "{}", checks[0].message);
        assert!(checks[0].message.contains("served by `served-y`"), "{}", checks[0].message);
        assert!(checks[0].message.contains("probe cost 9 tokens"), "{}", checks[0].message);
        assert_eq!(hits.load(Ordering::SeqCst), 1, "exactly one billed call");
    }


    #[serial_test::serial]
    #[test]
    fn mission_envelope_readability_passes_with_no_missions_dir_at_all() {
        let _guard = CrewRootGuard::new();
        let check = check_mission_envelope_readability();
        assert_eq!(check.status, Status::Pass);
        assert!(check.hint.is_none());
    }

    #[serial_test::serial]
    #[test]
    fn mission_envelope_readability_ignores_a_mission_with_no_envelope_written_yet() {
        let guard = CrewRootGuard::new();
        std::fs::create_dir_all(guard.path().join("missions").join("m-no-envelope")).unwrap();
        let check = check_mission_envelope_readability();
        assert_eq!(check.status, Status::Pass, "{}", check.message);
    }

    #[serial_test::serial]
    #[test]
    fn mission_envelope_readability_passes_on_a_well_formed_envelope() {
        let guard = CrewRootGuard::new();
        let mission_dir = guard.path().join("missions").join("m-good");
        std::fs::create_dir_all(&mission_dir).unwrap();
        std::fs::write(
            mission_dir.join("envelope.json"),
            r#"{"mission_id":"m-good","status":"clean","phases":[]}"#,
        )
        .unwrap();
        let check = check_mission_envelope_readability();
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        // Exact, since `contains('1')` would also pass on 10 or 21.
        assert_eq!(check.message, "1 mission envelope(s) parsed cleanly");
    }

    /// Why: #1881.
    #[serial_test::serial]
    #[test]
    fn mission_envelope_readability_warns_and_names_the_mission_on_a_malformed_envelope() {
        let guard = CrewRootGuard::new();
        let mission_dir = guard.path().join("missions").join("m-broken");
        std::fs::create_dir_all(&mission_dir).unwrap();
        std::fs::write(mission_dir.join("envelope.json"), "{not valid json at all").unwrap();

        let check = check_mission_envelope_readability();
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.message.contains("m-broken"), "{}", check.message);
        assert!(check.hint.is_some());
    }

    /// It parses, but is still drift to name. Why: #1881.
    #[serial_test::serial]
    #[test]
    fn mission_envelope_readability_warns_on_an_envelope_that_parses_with_an_unrecognized_status() {
        let guard = CrewRootGuard::new();
        let mission_dir = guard.path().join("missions").join("m-future-status");
        std::fs::create_dir_all(&mission_dir).unwrap();
        std::fs::write(
            mission_dir.join("envelope.json"),
            r#"{"mission_id":"m-future-status","status":"throttled","phases":[]}"#,
        )
        .unwrap();

        let loaded = darkmux_crew::lifecycle::load_envelope("m-future-status");
        assert!(matches!(loaded, Ok(Some(_))), "fixture must parse leniently, got {loaded:?}");

        let check = check_mission_envelope_readability();
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.message.contains("m-future-status"), "{}", check.message);
    }

    /// Why: #1881.
    #[serial_test::serial]
    #[test]
    fn mission_envelope_readability_warns_on_a_known_status_with_an_unrecognized_outcome_detail() {
        let guard = CrewRootGuard::new();
        let mission_dir = guard.path().join("missions").join("m-outcome-drift");
        std::fs::create_dir_all(&mission_dir).unwrap();
        std::fs::write(
            mission_dir.join("envelope.json"),
            r#"{"mission_id":"m-outcome-drift","status":"degraded","outcome":{"state":"throttled"},"phases":[]}"#,
        )
        .unwrap();

        let loaded = darkmux_crew::lifecycle::load_envelope("m-outcome-drift").unwrap().unwrap();
        assert_eq!(loaded.status, darkmux_crew::envelope::MissionOutcomeStatus::Degraded, "fixture's status must be known");
        assert!(loaded.outcome.as_ref().unwrap().is_unknown(), "fixture's outcome must be unrecognized");

        let check = check_mission_envelope_readability();
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.message.contains("m-outcome-drift"), "{}", check.message);
    }

    #[serial_test::serial]
    #[test]
    fn mission_envelope_readability_names_every_unreadable_mission_alongside_the_readable_ones() {
        let guard = CrewRootGuard::new();
        let good_dir = guard.path().join("missions").join("m-good2");
        std::fs::create_dir_all(&good_dir).unwrap();
        std::fs::write(
            good_dir.join("envelope.json"),
            r#"{"mission_id":"m-good2","status":"clean","phases":[]}"#,
        )
        .unwrap();
        let bad_dir = guard.path().join("missions").join("m-broken2");
        std::fs::create_dir_all(&bad_dir).unwrap();
        std::fs::write(bad_dir.join("envelope.json"), "not json").unwrap();

        let check = check_mission_envelope_readability();
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.message.contains("m-broken2"), "{}", check.message);
        assert!(
            !check.message.contains("m-good2"),
            "a readable envelope must not be named among the unreadable ones: {}",
            check.message
        );
    }


    // The shipped rule count is read from the registry, never a literal: #2206.
    #[test]
    fn rules_check_passes_with_only_the_builtins_and_no_user_tier() {
        let n = darkmux_crew::rules::load_all(None).0.len();
        assert!(n >= 4, "expected the builtin rules to be present, got {n}");
        let check = build_rules_check(None);
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        let expected = format!("{n} rule(s) loaded ({n} built-in, no user tier)");
        assert_eq!(check.message, expected);
    }

    #[test]
    fn rules_check_reports_user_tier_provenance() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("custom-rule.json"),
            serde_json::json!({"id": "custom-rule", "kind": "read", "applies_to": ["**/*.py"]})
                .to_string(),
        )
        .unwrap();

        let n = darkmux_crew::rules::load_all(None).0.len();
        let check = build_rules_check(Some(tmp.path()));
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        let expected_prefix = format!("{} rule(s) loaded ({n} built-in, 1 user-tier file(s) at ", n + 1);
        assert!(check.message.starts_with(&expected_prefix), "{}", check.message);
        assert!(check.message.contains("1 user-tier file"), "{}", check.message);
    }

    #[test]
    fn rules_check_warns_on_a_malformed_user_file_naming_it() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(tmp.path().join("broken.json"), "{ not json").unwrap();

        let check = build_rules_check(Some(tmp.path()));
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.message.contains("broken.json"), "{}", check.message);
    }

    #[test]
    fn rules_check_warns_on_empty_applies_to_and_site_with_no_prefilter() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("thin-site.json"),
            serde_json::json!({"id": "thin-site", "kind": "site"}).to_string(),
        )
        .unwrap();

        let check = build_rules_check(Some(tmp.path()));
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.message.contains("thin-site"), "{}", check.message);
        assert!(check.message.contains("applies_to"), "{}", check.message);
        assert!(check.message.contains("prefilter"), "{}", check.message);
    }

    /// `thin-alpha` shares no text with the check, so the id cannot satisfy the assertion. Why: #2310.
    #[test]
    fn rules_check_warns_on_a_search_rule_with_no_recipe() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("thin-alpha.json"),
            serde_json::json!({
                "id": "thin-alpha", "kind": "site", "confirm": "search",
                "applies_to": ["**/*.rs"], "prefilter": ["x"]
            })
            .to_string(),
        )
        .unwrap();

        let check = build_rules_check(Some(tmp.path()));
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.message.contains("thin-alpha"), "{}", check.message);
        assert!(check.message.contains("recipe"), "{}", check.message);
    }

    /// A bad value fails the parse, which `load_all` folds into these same warnings: #2310.
    #[test]
    fn rules_check_warns_on_an_unrecognized_confirm_value() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("bad-confirm.json"),
            serde_json::json!({"id": "bad-confirm", "kind": "site", "confirm": "shrug"}).to_string(),
        )
        .unwrap();

        let check = build_rules_check(Some(tmp.path()));
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.message.contains("bad-confirm"), "{}", check.message);
        assert!(check.message.contains("failed to parse"), "{}", check.message);
    }


    #[test]
    fn quarantined_mirrors_reports_none_on_a_clean_workspaces_root() {
        let home = tempfile::TempDir::new().unwrap();
        let workspaces = home.path().join("workspaces");
        std::fs::create_dir_all(workspaces.join("w1").join("mirror").join("app.git")).unwrap();
        let check = quarantined_mirrors_check_at(&workspaces);
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.starts_with("none"), "{}", check.message);
        assert!(check.hint.is_none(), "{:?}", check.hint);
    }

    #[test]
    fn quarantined_mirrors_lists_each_corrupt_sibling_with_its_size() {
        let home = tempfile::TempDir::new().unwrap();
        let workspaces = home.path().join("workspaces");
        let quarantined = workspaces.join("review-v2-live").join("mirror").join("app.git.corrupt-1788610000");
        std::fs::create_dir_all(quarantined.join("objects")).unwrap();
        std::fs::write(quarantined.join("objects").join("blob"), vec![7u8; 4096]).unwrap();
        // A healthy mirror, which must not be listed.
        std::fs::create_dir_all(workspaces.join("review-v2-live").join("mirror").join("app.git")).unwrap();

        let check = quarantined_mirrors_check_at(&workspaces);
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.contains("1 quarantined mirror(s)"), "{}", check.message);
        assert!(check.message.contains("app.git.corrupt-1788610000"), "{}", check.message);
        assert!(check.message.contains("4.0 KB"), "the size is reported: {}", check.message);
        assert!(!check.message.contains("mirror/app.git ("), "a healthy mirror is not listed: {}", check.message);
        assert!(check.hint.as_deref().is_some_and(|h| h.contains("#2399")), "{:?}", check.hint);
    }

}


#[derive(Debug, Clone)]
pub struct RosterEntryView {
    pub id: String,
    /// `machine add` records one only for this machine's own entry, so an ordinary peer has none.
    pub machine_uid: Option<String>,
    /// What the peer's own card last stated; `@name` addresses resolve against it too: #3028.
    pub current_name: Option<String>,
    pub address: String,
    /// `address` reaches only the machine that reads it: `darkmux_fleet::address_host_is_loopback`.
    pub address_is_loopback: bool,
    /// Added with `--allow-loopback` (a same-host test fleet).
    pub loopback_intended: bool,
}

pub use darkmux_fleet::{FleetIdentityKnowledge, PresenceState};

/// Only `DeclaredLive` licenses a repair that reuses the entry's address or renames a machine: #2924.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Evidence {
    /// The current name comes from a live source: this machine, or a presence beat.
    DeclaredLive,
    /// The current name is only the last one flow history saw.
    DeclaredHistory,
    /// No declared uid: flow history links the name to exactly one machine.
    History,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RosterNameIssue {
    /// `name_held_by_other`: the entry's id now names another machine, so it must not go back to `current`.
    Renamed { current: String, evidence: Evidence, name_held_by_other: bool },
    /// The declared machine already has its own entry under its current name.
    Duplicate { current: String },
    /// A note, not evidence: history links the name to a machine with its own entry, or to this one
    /// (where session names collect) while the entry points elsewhere.
    WeakTrace { current: String, to_self: bool },
    /// Flow history saw this name on several machines; nothing says which.
    Ambiguous { machines: usize },
    /// No machine this machine can see has gone by this name.
    Unknown,
}

/// An entry's id must be its machine's `machine_id`, the name records and addresses join on: #2924.
/// `roster_ids` keeps a repair from re-adding over an existing entry.
fn roster_name_issue(
    e: &RosterEntryView,
    known: &FleetIdentityKnowledge,
    roster_ids: &std::collections::BTreeSet<&str>,
) -> Option<RosterNameIssue> {
    // An unknown uid is a peer not seen yet, not evidence against the entry.
    if let Some(uid) = &e.machine_uid {
        let current = known.current_name_by_uid.get(uid)?;
        if *current == e.id {
            return None;
        }
        // A name from a per-shell override is never this machine's roster name: #2924.
        if known.local_name_from_env && known.local_uid.as_deref() == Some(uid.as_str()) {
            return None;
        }
        if roster_ids.contains(current.as_str()) {
            return Some(RosterNameIssue::Duplicate { current: current.clone() });
        }
        let evidence =
            if known.live_uids.contains(uid) { Evidence::DeclaredLive } else { Evidence::DeclaredHistory };
        return Some(RosterNameIssue::Renamed {
            current: current.clone(),
            evidence,
            name_held_by_other: known.is_current_name(&e.id),
        });
    }
    if known.is_current_name(&e.id) {
        return None;
    }
    match known.uids_by_name.get(&e.id).map(|u| u.len()).unwrap_or(0) {
        0 => {}
        1 => {
            let uid = known.uids_by_name[&e.id].iter().next().expect("len 1");
            if let Some(current) = known.current_name_by_uid.get(uid) {
                let to_self = known.local_uid.as_deref() == Some(uid.as_str());
                // Only this machine's own loopback entry is provably it; a peer may share a session name: #2924.
                if (to_self && !e.address_is_loopback) || roster_ids.contains(current.as_str()) {
                    return Some(RosterNameIssue::WeakTrace { current: current.clone(), to_self });
                }
                return Some(RosterNameIssue::Renamed {
                    current: current.clone(),
                    evidence: Evidence::History,
                    name_held_by_other: false,
                });
            }
        }
        n => return Some(RosterNameIssue::Ambiguous { machines: n }),
    }
    Some(RosterNameIssue::Unknown)
}

/// What the machine's own card calls it, when that differs from the roster id: #3028.
fn learned_name(e: &RosterEntryView) -> Option<&str> {
    e.current_name.as_deref().filter(|n| !n.eq_ignore_ascii_case(&e.id))
}

/// Both names address the one entry, so this is a note unless another entry holds the name: #3028.
fn relabeled_findings(
    entries: &[&RosterEntryView],
    roster_ids: &std::collections::BTreeSet<&str>,
) -> (Vec<String>, Vec<String>) {
    let mut warns = Vec::new();
    let mut hints = Vec::new();
    for e in entries {
        let (id, current) = (e.id.as_str(), learned_name(e).unwrap_or_default());
        if roster_ids.iter().any(|r| r.eq_ignore_ascii_case(current)) {
            warns.push(format!(
                "`{id}` is the machine that now goes by `{current}`, which already has its own roster entry, \
                 so `@{current}` is ambiguous"
            ));
            hints.push(format!("For `{id}`: it is a second entry for `{current}`; remove it with `darkmux machine remove {id}`."));
            continue;
        }
        let addr = if e.address_is_loopback { "<tailnet-dns-name>" } else { e.address.as_str() };
        warns.push(format!("`{id}` is a machine whose own card now says it goes by `{current}`"));
        hints.push(format!(
            "For `{id}`: addresses using either name work (`host@{id}` and `host@{current}` reach the same \
             machine), so nothing needs changing. To make the roster say the machine's own name: `darkmux \
             machine remove {id}` then `darkmux machine add {current} --address {addr}`."
        ));
    }
    (warns, hints)
}

/// The canonical name is the machine's own `machine_id`. Only evidence warns: an unknown peer is a note.
/// Never rewrites anything, and never suggests reusing an address on history alone. Why: #2924.
pub fn check_roster_identity(
    entries: &[RosterEntryView],
    known: &FleetIdentityKnowledge,
) -> Check {
    let roster_ids: std::collections::BTreeSet<&str> = entries.iter().map(|e| e.id.as_str()).collect();
    let (relabeled, entries): (Vec<&RosterEntryView>, Vec<&RosterEntryView>) =
        entries.iter().partition(|e| learned_name(e).is_some());
    let (mut warn_msg, mut hint) = relabeled_findings(&relabeled, &roster_ids);
    let mut note_msg: Vec<String> = Vec::new();
    for e in entries.iter().copied() {
        let id = e.id.as_str();
        let addr = if e.address_is_loopback { "<tailnet-dns-name>" } else { e.address.as_str() };
        match roster_name_issue(e, known, &roster_ids) {
            None => {}
            Some(RosterNameIssue::Renamed { current, evidence: Evidence::DeclaredLive, name_held_by_other: false }) => {
                warn_msg.push(format!("`{id}` declares the hardware identity of the machine now called `{current}`"));
                hint.push(format!(
                    "For `{id}`: rename the entry to the machine's own name (`darkmux machine remove {id}` \
                     then `darkmux machine add {current} --address {addr}`), or keep `{id}` by running \
                     `darkmux config set machine_id {id}` on that machine and restarting its daemon \
                     (presence reads the name once, at daemon start)."
                ));
            }
            Some(RosterNameIssue::Renamed { current, evidence: Evidence::DeclaredLive | Evidence::DeclaredHistory, name_held_by_other: true }) => {
                warn_msg.push(format!(
                    "`{id}` declares the hardware identity of the machine now called `{current}`, while \
                     another machine currently goes by `{id}` (a replaced machine?)"
                ));
                hint.push(format!(
                    "For `{id}`: if it means the machine that goes by `{id}` now, re-add it so it drops the \
                     old identity (`darkmux machine remove {id}` then `darkmux machine add {id} --address \
                     {addr}`); if it means `{current}`, rename it (`darkmux machine remove {id}` then \
                     `darkmux machine add {current} --address <its-tailnet-dns-name>`)."
                ));
            }
            Some(RosterNameIssue::Renamed { current, evidence, .. }) => {
                let how = if evidence == Evidence::History {
                    "was last used, in this machine's flow history, by the machine now called"
                } else {
                    "declares the hardware identity of a machine not live now, last seen in flow history as"
                };
                warn_msg.push(format!("`{id}` {how} `{current}`"));
                hint.push(format!(
                    "For `{id}`: flow history is the only source of that name, and a name set for one \
                     session (`DARKMUX_MACHINE_ID`) lands there too, so confirm which machine the entry \
                     means. If it means `{current}`: `darkmux machine remove {id}` then `darkmux machine \
                     add {current} --address <its-tailnet-dns-name>`. If it means another machine, re-add \
                     it under that machine's machine_id (its `darkmux doctor` prints it)."
                ));
            }
            Some(RosterNameIssue::Duplicate { current }) => {
                warn_msg.push(format!(
                    "`{id}` declares the hardware identity of `{current}`, which already has its own roster entry"
                ));
                hint.push(format!(
                    "For `{id}`: it is a second entry for `{current}`; remove it with `darkmux machine remove {id}`."
                ));
            }
            Some(RosterNameIssue::WeakTrace { current, to_self: true }) => {
                note_msg.push(format!(
                    "`{id}` is a name this machine (`{current}`) once used, likely for one session; nothing \
                     links it to another machine"
                ));
            }
            Some(RosterNameIssue::WeakTrace { current, to_self: false }) => {
                note_msg.push(format!(
                    "`{id}` was last used in flow history by `{current}`, which already has its own roster entry"
                ));
            }
            Some(RosterNameIssue::Ambiguous { machines }) => {
                note_msg.push(format!(
                    "`{id}` was used by {machines} different machines in flow history, so nothing says which \
                     this entry means"
                ));
            }
            Some(RosterNameIssue::Unknown) => {
                let window = match known.history_truncated_to {
                    Some(n) => format!("; only the last {n} flow files were read, so an older name is not checked"),
                    None => String::new(),
                };
                note_msg.push(format!(
                    "`{id}` matches no machine_id this machine can see (normal for a peer that is off, or \
                     whose records do not reach here{window})"
                ));
            }
        }
    }
    if known.local_name_from_env {
        note_msg.push(format!(
            "this machine's machine_id `{}` comes from DARKMUX_MACHINE_ID in this shell, so it is not used \
             to judge this machine's own entry",
            known.local_name.as_deref().unwrap_or("?")
        ));
    }
    let presence_note = match known.presence {
        PresenceState::Read => None,
        PresenceState::NotConfigured => Some("presence not read: no Redis configured"),
        PresenceState::Unreadable => Some("presence not read: Redis unreachable"),
    };
    let plural = |n: usize| if n == 1 { "y is" } else { "ies are" };
    let mut message = if warn_msg.is_empty() {
        format!(
            "{} roster entr{} not contradicted by anything this machine knows",
            entries.len(),
            plural(entries.len())
        )
    } else {
        format!(
            "{} of {} roster entr{} not named by the machine's machine_id: {}. Roster, presence and flow \
             records join on that one name.",
            warn_msg.len(),
            entries.len(),
            plural(entries.len()),
            warn_msg.join("; ")
        )
    };
    if !note_msg.is_empty() {
        message.push_str(&format!(" Note: {}.", note_msg.join("; ")));
    }
    if let Some(p) = presence_note {
        message.push_str(&format!(" ({p}.)"));
    }
    if warn_msg.is_empty() && !note_msg.is_empty() {
        hint.push(
            "A note is not a problem by itself. If an entry names a machine you know by another name, run \
             `darkmux doctor` there: its `machine_id` row prints the name the roster should use."
                .into(),
        );
    }
    Check {
        name: "roster identity".into(),
        status: if warn_msg.is_empty() { Status::Pass } else { Status::Warn },
        message,
        hint: if hint.is_empty() { None } else { Some(hint.join(" ")) },
    }
}

/// Other machines read the roster, and loopback there means whichever one is reading. Why: #2924.
pub fn check_roster_addresses(entries: &[RosterEntryView], known: &FleetIdentityKnowledge) -> Check {
    let roster_ids: std::collections::BTreeSet<&str> = entries.iter().map(|e| e.id.as_str()).collect();
    let loopback: Vec<&RosterEntryView> =
        entries.iter().filter(|e| e.address_is_loopback && !e.loopback_intended).collect();
    let intended: Vec<&str> = entries
        .iter()
        .filter(|e| e.address_is_loopback && e.loopback_intended)
        .map(|e| e.id.as_str())
        .collect();
    let intended_note = if intended.is_empty() {
        String::new()
    } else {
        format!(
            " {} added with --allow-loopback (a same-host fleet), so intentional: {}.",
            if intended.len() == 1 { "One entry was" } else { "Some entries were" },
            intended.iter().map(|i| format!("`{i}`")).collect::<Vec<_>>().join(", ")
        )
    };
    if loopback.is_empty() {
        return Check {
            name: "roster addresses".into(),
            status: Status::Pass,
            message: format!(
                "{} roster entr{} no unintended loopback address.{intended_note}",
                entries.len(),
                if entries.len() == 1 { "y has" } else { "ies have" }
            ),
            hint: None,
        };
    }
    let named: Vec<String> = loopback.iter().map(|e| format!("`{}` at {}", e.id, e.address)).collect();
    let fixes: Vec<String> = loopback
        .iter()
        .map(|e| match roster_name_issue(e, known, &roster_ids) {
            // Must agree with the identity row's repair: #2924.
            Some(RosterNameIssue::Renamed { current, evidence: Evidence::DeclaredLive, name_held_by_other: false }) => format!(
                "`darkmux machine remove {}` then `darkmux machine add {current} --address <tailnet-dns-name>`",
                e.id
            ),
            Some(RosterNameIssue::Duplicate { .. }) => format!("`darkmux machine remove {}`", e.id),
            Some(RosterNameIssue::Renamed { current, .. }) => format!(
                "`darkmux machine add {id} --address <tailnet-dns-name>` (or, if `roster identity`'s \
                 rename applies, `darkmux machine remove {id}` then `darkmux machine add {current} \
                 --address <tailnet-dns-name>`)",
                id = e.id
            ),
            _ => format!("`darkmux machine add {} --address <tailnet-dns-name>`", e.id),
        })
        .collect();
    Check {
        name: "roster addresses".into(),
        status: Status::Warn,
        message: format!(
            "{} roster entr{} a loopback address: {}. A loopback address reaches whichever machine \
             reads it, never the machine the entry describes, so no peer can use it.{intended_note}",
            loopback.len(),
            if loopback.len() == 1 { "y has" } else { "ies have" },
            named.join(", ")
        ),
        hint: Some(format!(
            "Re-add each with the machine's tailnet DNS name (re-adding keeps the entry's added time): {}. \
             `tailscale status` on that machine prints its DNS name.",
            fixes.join(", ")
        )),
    }
}

#[cfg(test)]
mod roster_identity_tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};

    /// `current`: (uid, current name). `seen`: (name, uid) pairs from history.
    fn known(current: &[(&str, &str)], seen: &[(&str, &str)]) -> FleetIdentityKnowledge {
        let mut uids_by_name: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (n, u) in seen {
            uids_by_name.entry(n.to_string()).or_default().insert(u.to_string());
        }
        for (u, n) in current {
            uids_by_name.entry(n.to_string()).or_default().insert(u.to_string());
        }
        FleetIdentityKnowledge {
            current_name_by_uid: current.iter().map(|(u, n)| (u.to_string(), n.to_string())).collect(),
            uids_by_name,
            local_name: None,
            presence: PresenceState::Read,
            ..Default::default()
        }
    }

    fn entry(id: &str, uid: Option<&str>) -> RosterEntryView {
        RosterEntryView {
            id: id.into(),
            machine_uid: uid.map(str::to_string),
            current_name: None,
            address: format!("{id}.tailnet.example:8765"),
            address_is_loopback: false,
            loopback_intended: false,
        }
    }

    fn loopback(mut e: RosterEntryView) -> RosterEntryView {
        e.address = "127.0.0.1:8765".into();
        e.address_is_loopback = true;
        e
    }

    /// Why: #3028.
    #[test]
    fn an_entry_whose_machine_goes_by_a_learned_name_warns_and_says_either_name_works() {
        let mut e = entry("m1-max-32gb-studio", Some("UID-S"));
        e.current_name = Some("studio".into());
        let check = check_roster_identity(&[e], &known(&[], &[]));
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.message.contains("`m1-max-32gb-studio`") && check.message.contains("`studio`"), "{}", check.message);
        let hint = check.hint.unwrap();
        assert!(hint.contains("either name") && hint.contains("host@m1-max-32gb-studio") && hint.contains("host@studio"), "{hint}");
        assert!(hint.contains("darkmux machine remove m1-max-32gb-studio"), "the optional tidy-up is offered: {hint}");
    }

    #[test]
    fn a_learned_name_equal_to_the_id_is_not_a_warning() {
        let mut e = entry("Studio", Some("UID-S"));
        e.current_name = Some("studio".into());
        let check = check_roster_identity(&[e, entry("mini", None)], &known(&[], &[]));
        assert_eq!(check.status, Status::Pass, "{}", check.message);
    }

    /// `@name` would be ambiguous. Why: #3028.
    #[test]
    fn a_learned_name_another_entry_already_holds_is_a_duplicate() {
        let mut old = entry("old-studio", Some("UID-S"));
        old.current_name = Some("studio".into());
        let check = check_roster_identity(&[old, entry("studio", Some("UID-S"))], &known(&[], &[]));
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.hint.unwrap().contains("darkmux machine remove old-studio"));
    }

    #[test]
    fn an_entry_whose_declared_uid_now_goes_by_another_name_gets_both_repairs() {
        let mut k = known(&[("UID-A", "MacBook-Pro")], &[]);
        k.live_uids.insert("UID-A".into());
        let check = check_roster_identity(&[entry("laptop", Some("UID-A"))], &k);
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.message.contains("`laptop`") && check.message.contains("`MacBook-Pro`"), "{}", check.message);
        let hint = check.hint.unwrap();
        assert!(hint.contains("darkmux machine remove laptop"), "{hint}");
        assert!(hint.contains("darkmux machine add MacBook-Pro --address laptop.tailnet.example:8765"), "{hint}");
        assert!(hint.contains("darkmux config set machine_id laptop"), "{hint}");
        assert!(hint.contains("restart"), "the new name reaches presence only after a restart: {hint}");
    }

    /// Why: #2924.
    #[test]
    fn a_uidless_entry_traced_by_history_to_one_machine_is_reported_without_risky_repairs() {
        let check = check_roster_identity(
            &[entry("laptop", None)],
            &known(&[("UID-A", "MacBook-Pro")], &[("laptop", "UID-A")]),
        );
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.message.contains("machine now called `MacBook-Pro`"), "{}", check.message);
        let hint = check.hint.unwrap();
        assert!(hint.contains("--address <its-tailnet-dns-name>"), "{hint}");
        assert!(!hint.contains("laptop.tailnet.example"), "history never licenses reusing the address: {hint}");
        assert!(!hint.contains("config set machine_id"), "history never licenses renaming a machine: {hint}");
    }

    /// Why: #2924.
    #[test]
    fn a_throwaway_session_name_never_yields_a_corrupting_repair() {
        let check = check_roster_identity(
            &[entry("m5-ultra-256gb", None)],
            &known(
                &[("UID-A", "MacBook-Pro")],
                &[("m5-ultra-256gb", "UID-A"), ("review-scratch", "UID-A"), ("w7-smoke-test", "UID-A")]),
        );
        let hint = check.hint.unwrap_or_default();
        assert!(!hint.contains("m5-ultra-256gb.tailnet.example"), "{hint}");
        assert!(!hint.contains("config set machine_id m5-ultra-256gb"), "{hint}");
    }

    /// Two machines can share a hostname-derived id.
    #[test]
    fn a_name_two_machines_have_used_is_ambiguous_not_traced() {
        let check = check_roster_identity(
            &[entry("MacBook-Pro-old", None)],
            &known(
                &[("UID-A", "laptop-a"), ("UID-B", "laptop-b")],
                &[("MacBook-Pro-old", "UID-A"), ("MacBook-Pro-old", "UID-B")]),
        );
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.contains("2 different machines"), "{}", check.message);
        assert!(!check.message.contains("now called"), "{}", check.message);
    }

    /// The retired machine's uid, under a name a live machine now uses.
    #[test]
    fn a_replaced_machines_entry_never_offers_a_duplicate_machine_id() {
        let mut k = known(&[("UID-OLD", "studio-retired"), ("UID-NEW", "studio")], &[]);
        k.live_uids.extend(["UID-OLD".to_string(), "UID-NEW".to_string()]);
        let check = check_roster_identity(&[entry("studio", Some("UID-OLD"))], &k);
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.message.contains("another machine currently goes by `studio`"), "{}", check.message);
        let hint = check.hint.unwrap();
        assert!(!hint.contains("config set machine_id"), "{hint}");
        assert!(hint.contains("darkmux machine add studio --address studio.tailnet.example:8765"), "{hint}");
    }

    /// The ordinary peer shape: `machine add` records no uid for a peer.
    #[test]
    fn a_uidless_offline_peer_is_a_note_not_a_warning() {
        let check = check_roster_identity(&[entry("studio", None)], &known(&[("UID-A", "MacBook-Pro")], &[]));
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.contains("`studio` matches no machine_id"), "{}", check.message);
        assert!(!check.hint.unwrap_or_default().contains("machine remove"), "no removal advice without evidence");
    }

    #[test]
    fn the_row_says_when_presence_was_not_read() {
        let mut k = known(&[], &[]);
        k.presence = PresenceState::Unreadable;
        let check = check_roster_identity(&[entry("studio", None)], &k);
        assert!(check.message.contains("Redis unreachable"), "{}", check.message);
        k.presence = PresenceState::NotConfigured;
        let check = check_roster_identity(&[entry("studio", None)], &k);
        assert!(check.message.contains("no Redis configured"), "{}", check.message);
        k.presence = PresenceState::Read;
        let check = check_roster_identity(&[entry("studio", None)], &k);
        assert!(!check.message.contains("presence not read"), "{}", check.message);
    }

    #[test]
    fn this_machines_entry_passes_without_a_readable_uid() {
        let mut k = known(&[], &[]);
        k.local_name = Some("studio".into());
        let check = check_roster_identity(&[entry("studio", None)], &k);
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(!check.message.contains("matches no machine_id"), "{}", check.message);
    }

    #[test]
    fn a_rename_repair_never_suggests_a_loopback_address() {
        let mut k = known(&[("UID-A", "MacBook-Pro")], &[]);
        k.live_uids.insert("UID-A".into());
        let check = check_roster_identity(&[loopback(entry("laptop", Some("UID-A")))], &k);
        let hint = check.hint.unwrap();
        assert!(hint.contains("--address <tailnet-dns-name>"), "{hint}");
        assert!(!hint.contains("127.0.0.1"), "{hint}");
    }

    #[test]
    fn an_entry_named_by_its_machines_current_machine_id_passes() {
        let check = check_roster_identity(
            &[entry("MacBook-Pro", None), entry("studio", Some("UID-B"))],
            &known(&[("UID-A", "MacBook-Pro"), ("UID-B", "studio")], &[]),
        );
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(!check.message.contains("Note:"), "{}", check.message);
    }

    #[test]
    fn a_declared_uid_nobody_has_seen_is_not_a_warning() {
        let check = check_roster_identity(&[entry("studio", Some("UID-B"))], &known(&[("UID-A", "MacBook-Pro")], &[]));
        assert_eq!(check.status, Status::Pass, "{}", check.message);
    }

    #[test]
    fn an_empty_roster_passes_without_claiming_anything() {
        let check = check_roster_identity(&[], &known(&[], &[]));
        assert_eq!(check.status, Status::Pass);
    }


    fn with_local(mut k: FleetIdentityKnowledge, uid: &str, name: &str) -> FleetIdentityKnowledge {
        k.local_uid = Some(uid.into());
        k.local_name = Some(name.into());
        k.live_uids.insert(uid.into());
        k.current_name_by_uid.insert(uid.into(), name.into());
        k
    }

    /// A real peer with that name must not warn whenever it is off. Why: #2924.
    #[test]
    fn a_history_trace_to_this_machines_own_uid_is_a_note() {
        let k = with_local(known(&[], &[("review-scratch", "UID-SELF")]), "UID-SELF", "MacBook-Pro");
        let check = check_roster_identity(&[entry("review-scratch", None)], &k);
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.contains("`review-scratch`"), "{}", check.message);
        assert!(!check.hint.unwrap_or_default().contains("machine add MacBook-Pro"));
    }

    /// Loopback reaches only this machine.
    #[test]
    fn a_loopback_entry_traced_to_this_machine_still_warns() {
        let k = with_local(known(&[], &[("laptop", "UID-SELF")]), "UID-SELF", "MacBook-Pro");
        let check = check_roster_identity(&[loopback(entry("laptop", None))], &k);
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.message.contains("now called `MacBook-Pro`"), "{}", check.message);
    }

    /// Adding the current name again would overwrite its correct entry.
    #[test]
    fn a_history_trace_to_an_already_rostered_name_is_a_note() {
        let k = known(&[("UID-A", "MacBook-Pro")], &[("laptop", "UID-A")]);
        let check = check_roster_identity(&[entry("laptop", None), entry("MacBook-Pro", None)], &k);
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.contains("already has its own roster entry"), "{}", check.message);
        assert!(!check.hint.unwrap_or_default().contains("machine add MacBook-Pro"));
    }

    #[test]
    fn a_declared_uid_duplicate_of_a_rostered_machine_is_removed_not_re_added() {
        let mut k = known(&[("UID-A", "MacBook-Pro")], &[]);
        k.live_uids.insert("UID-A".into());
        let check = check_roster_identity(&[entry("laptop", Some("UID-A")), entry("MacBook-Pro", None)], &k);
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        let hint = check.hint.unwrap();
        assert!(hint.contains("darkmux machine remove laptop"), "{hint}");
        assert!(!hint.contains("machine add MacBook-Pro"), "{hint}");
        assert!(!hint.contains("config set machine_id"), "{hint}");
    }

    /// Not live, so the evidence is as weak as a history trace.
    #[test]
    fn a_declared_uid_whose_current_name_is_only_historical_gets_the_conservative_repair() {
        let check = check_roster_identity(
            &[entry("laptop", Some("UID-A"))],
            &known(&[("UID-A", "MacBook-Pro")], &[]),
        );
        let hint = check.hint.unwrap();
        assert!(!hint.contains("laptop.tailnet.example"), "{hint}");
        assert!(!hint.contains("config set machine_id"), "{hint}");
        assert!(hint.contains("--address <its-tailnet-dns-name>"), "{hint}");
    }

    #[test]
    fn the_row_names_a_session_machine_id_override() {
        let mut k = known(&[], &[]);
        k.local_name = Some("review-scratch".into());
        k.local_name_from_env = true;
        let check = check_roster_identity(&[entry("studio", None)], &k);
        assert!(check.message.contains("DARKMUX_MACHINE_ID"), "{}", check.message);
    }

    #[test]
    fn a_session_override_never_renames_this_machines_entry() {
        let mut k = with_local(known(&[], &[]), "UID-SELF", "review-scratch");
        k.local_name_from_env = true;
        let check = check_roster_identity(&[entry("MacBook-Pro", Some("UID-SELF"))], &k);
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(!check.hint.unwrap_or_default().contains("review-scratch --address"));
    }

    #[test]
    fn an_unknown_names_note_mentions_a_truncated_history_window() {
        let mut k = known(&[], &[]);
        k.history_truncated_to = Some(120);
        let check = check_roster_identity(&[entry("studio", None)], &k);
        assert!(check.message.contains("last 120 flow files"), "{}", check.message);
        k.history_truncated_to = None;
        let check = check_roster_identity(&[entry("studio", None)], &k);
        assert!(!check.message.contains("flow files"), "{}", check.message);
    }


    #[test]
    fn a_loopback_roster_address_is_reported_with_the_re_add_command() {
        let check = check_roster_addresses(&[loopback(entry("studio", None)), entry("laptop", None)], &known(&[], &[]));
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.message.contains("`studio` at 127.0.0.1:8765"), "{}", check.message);
        assert!(!check.message.contains("`laptop`"), "{}", check.message);
        let hint = check.hint.unwrap();
        assert!(hint.contains("darkmux machine add studio --address <tailnet-dns-name>"), "{hint}");
    }

    /// The two rows must agree on one command: #2924.
    #[test]
    fn a_renamed_loopback_entrys_re_add_uses_the_current_name() {
        let mut k = known(&[("UID-A", "MacBook-Pro")], &[]);
        k.live_uids.insert("UID-A".into());
        let e = loopback(entry("laptop", Some("UID-A")));
        let check = check_roster_addresses(std::slice::from_ref(&e), &k);
        let hint = check.hint.unwrap();
        assert!(hint.contains("darkmux machine remove laptop"), "{hint}");
        assert!(hint.contains("darkmux machine add MacBook-Pro --address <tailnet-dns-name>"), "{hint}");
        assert!(!hint.contains("machine add laptop"), "{hint}");
    }

    /// The hint must not contradict the identity row: #2924.
    #[test]
    fn a_history_renamed_loopback_entrys_hint_names_the_rename_too() {
        let k = known(&[("UID-A", "MacBook-Pro")], &[("laptop", "UID-A")]);
        let check = check_roster_addresses(&[loopback(entry("laptop", None))], &k);
        let hint = check.hint.unwrap();
        assert!(hint.contains("darkmux machine add laptop --address <tailnet-dns-name>"), "{hint}");
        assert!(hint.contains("darkmux machine add MacBook-Pro --address <tailnet-dns-name>"), "{hint}");
    }

    #[test]
    fn an_intended_loopback_entry_is_not_a_warning() {
        let mut e = loopback(entry("peer-a", None));
        e.loopback_intended = true;
        let check = check_roster_addresses(&[e], &known(&[], &[]));
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.contains("--allow-loopback"), "{}", check.message);
    }

    #[test]
    fn non_loopback_roster_addresses_pass() {
        let check = check_roster_addresses(&[entry("studio", None), entry("laptop", None)], &known(&[], &[]));
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.contains("2 roster"), "{}", check.message);
    }
}

#[cfg(all(test, unix))]
mod lms_checks_tests;

#[cfg(test)]
mod lmstudio_url_row_tests {
    use super::*;
    use darkmux_types::config_access::Source;

    /// Why: #3827.
    #[test]
    fn a_scheme_less_lmstudio_url_fails_naming_the_form_and_one_with_a_scheme_passes() {
        let bad = lmstudio_url_row("localhost:1234", Source::Config);
        assert_eq!(bad.status, Status::Fail, "{bad:?}");
        assert!(bad.message.contains("config.json key `lmstudio_url`") && bad.message.contains("`http://localhost:1234`"), "{}", bad.message);
        let env = lmstudio_url_row("10.0.0.2:1234", Source::Env);
        assert_eq!(env.status, Status::Fail);
        assert!(env.message.contains("DARKMUX_LMSTUDIO_URL"), "{}", env.message);
        let good = lmstudio_url_row("http://localhost:1234", Source::BuiltIn);
        assert_eq!(good.status, Status::Pass, "{good:?}");
        assert!(good.message.contains("the built-in default"), "{}", good.message);
        assert_eq!(lmstudio_url_row("http://h:1", Source::Config).status, Status::Pass);
    }

    /// Why: #3726.
    #[test]
    fn a_credential_in_either_url_never_appears_in_the_openai_row() {
        let lms = "http://user:s3cret@10.0.0.2:1234";
        for base in ["http://user:s3cret@10.0.0.2:1234/v1", "https://h.example/v1?api_key=s3cret"] {
            let row = classify_openai_base_url(Some(base), lms);
            assert!(!format!("{row:?}").contains("s3cret") && row.1.contains("http://redacted-by-darkmux@10.0.0.2:1234"), "{row:?}");
        }
    }

    /// Why: #3827.
    #[test]
    fn a_credential_in_lmstudio_url_never_appears_in_the_row() {
        for (value, source, status) in [
            ("http://user:s3cret@10.0.0.2:1234", Source::Config, Status::Pass),
            ("http://user:s3cret@10.0.0.2:1234/v1", Source::Env, Status::Pass),
            ("https://s3cret@lms.example.com", Source::BuiltIn, Status::Pass),
            ("user:s3cret@10.0.0.2:1234", Source::Config, Status::Fail),
            ("http://user:s3cret@:1234", Source::Env, Status::Fail),
        ] {
            let row = lmstudio_url_row(value, source);
            assert_eq!(row.status, status, "{value}: {row:?}");
            assert!(!format!("{row:?}").contains("s3cret"), "{value}: {row:?}");
        }
        let pass = lmstudio_url_row("http://user:s3cret@10.0.0.2:1234", Source::Config);
        assert!(pass.message.contains("`http://10.0.0.2:1234`"), "the address is still named: {}", pass.message);
    }
}

#[cfg(test)]
mod machine_uid_row_tests {
    use super::*;

    #[test]
    fn an_unreadable_uid_warns_with_its_consequence_and_a_readable_one_passes() {
        let warn = machine_uid_check(None);
        assert_eq!(warn.status, Status::Warn);
        assert!(warn.message.contains("refused here") && warn.message.contains("unreadable"), "{}", warn.message);
        let pass = machine_uid_check(Some("A1B2-SECRET-UID"));
        assert_eq!(pass.status, Status::Pass);
        assert!(!format!("{pass:?}{warn:?}").contains("SECRET-UID"), "the uid is never printed");
    }
}

#[cfg(test)]
mod machine_id_provenance_tests {
    //! Why: #2924.
    use super::*;
    use darkmux_types::config::DarkmuxConfig;

    fn run_with(env: Option<&str>, cfg_id: Option<&str>) -> Check {
        let prev = std::env::var("DARKMUX_MACHINE_ID").ok();
        unsafe {
            match env {
                Some(v) => std::env::set_var("DARKMUX_MACHINE_ID", v),
                None => std::env::remove_var("DARKMUX_MACHINE_ID"),
            }
        }
        let cfg = DarkmuxConfig { machine_id: cfg_id.map(str::to_string), ..Default::default() };
        let guard = darkmux_types::config_access::set_config_for_test(cfg);
        let check = check_machine_id_resolution();
        drop(guard);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_MACHINE_ID", v),
                None => std::env::remove_var("DARKMUX_MACHINE_ID"),
            }
        }
        check
    }

    #[serial_test::serial]
    #[test]
    fn a_config_json_machine_id_is_labeled_as_config_not_hostname() {
        let check = run_with(None, Some("from-config-id"));
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.contains("`from-config-id`"), "{}", check.message);
        assert!(check.message.contains("config.json"), "{}", check.message);
        assert!(!check.message.contains("hostname"), "{}", check.message);
        assert!(check.hint.is_none(), "a named id needs no nudge: {:?}", check.hint);
    }

    #[serial_test::serial]
    #[test]
    fn the_env_tier_wins_over_config_and_is_labeled_env() {
        let check = run_with(Some("from-env-id"), Some("from-config-id"));
        assert!(check.message.contains("`from-env-id`"), "{}", check.message);
        assert!(check.message.contains("DARKMUX_MACHINE_ID"), "{}", check.message);
        assert!(!check.message.contains("config.json"), "{}", check.message);
    }

    #[serial_test::serial]
    #[test]
    fn with_neither_tier_set_the_value_is_labeled_hostname() {
        let check = run_with(None, None);
        if check.status == Status::Warn {
            // A sandbox without `hostname(1)`: nothing resolves at all.
            return;
        }
        assert!(check.message.contains("(from hostname)"), "{}", check.message);
        assert!(
            check.hint.as_deref().is_some_and(|h| h.contains("darkmux config set machine_id")),
            "{:?}",
            check.hint
        );
    }
}

#[cfg(test)]
mod user_file_key_tests {
    use super::*;
    use darkmux_types::test_isolation::IsolatedState;

    fn rows_named(checks: &[Check]) -> Vec<&Check> {
        checks.iter().filter(|c| c.name.starts_with(USER_FILE_KEYS_CHECK_NAME)).collect()
    }

    #[test]
    fn a_clean_set_is_one_pass_row() {
        let rows = user_file_key_rows(&[], &[]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, Status::Pass);
    }

    #[test]
    fn a_bad_config_json_is_a_fail_row_naming_the_key_and_the_closest() {
        let dir = tempfile::tempdir().unwrap();
        let typo = dir.path().join("typo.json");
        std::fs::write(&typo, r#"{"redis": {"hots": "127.0.0.1"}}"#).unwrap();
        let broken = dir.path().join("broken.json");
        std::fs::write(&broken, r#"{"redis": "#).unwrap();
        let problems: Vec<_> = [&typo, &broken]
            .iter()
            .filter_map(|p| darkmux_types::user_files::config_json_problem_at(p))
            .collect();
        let rows = user_file_key_rows(&problems, &[]);
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!(rows.iter().all(|r| r.status == Status::Fail));
        assert_eq!(rows[0].name, "user file keys: typo.json");
        assert!(rows[0].message.contains(&typo.display().to_string()), "the message names the full path");
        assert!(rows[0].message.contains("unknown key `redis.hots`: did you mean `redis.host`?"), "{}", rows[0].message);
        assert!(
            rows[0].message.contains("Refused at preflight by: dispatch, mission launch, lab run, fleet work submission"),
            "{}",
            rows[0].message
        );
        assert!(rows[1].message.contains("not valid JSON"), "{}", rows[1].message);
    }

    /// Every retired key `init` wrote, at the value it wrote. Why: #3057.
    #[test]
    fn retired_keys_at_their_old_defaults_are_warn_rows_not_fail_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{"runtime": {"log_level": "info"},
                "remote": {"max_tokens_per_step": null, "step_budget_policy": "warn", "concurrent_cap": 1},
                "machine_rollup": {"enabled": false, "period_seconds": 60}}"#,
        )
        .unwrap();
        let check = darkmux_types::user_files::config_check_at(&path);
        assert_eq!(check.refusal, None);
        let rows = user_file_key_rows(&[], &check.warnings);
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert!(rows.iter().all(|r| r.status == Status::Warn), "{rows:?}");
        assert!(rows.iter().any(|r| r.message.contains("remote in config.json is ignored: removed in 5.0")), "{rows:?}");
        assert!(rows.iter().all(|r| r.hint.as_deref().is_some_and(|h| h.contains("safe to remove"))), "{rows:?}");
    }

    /// Why: #3724.
    #[test]
    fn a_leftover_dirs_audit_is_a_warn_row_with_the_command_that_moves_the_folder() {
        let from_init = serde_json::to_value(darkmux_types::config::DarkmuxConfig::with_defaults()).unwrap();
        for mut doc in [from_init, serde_json::json!({})] {
            doc["dirs"]["audit"] = "/vol/audit".into();
            let check = darkmux_types::user_files::config_check_text(std::path::Path::new("config.json"), &doc.to_string());
            assert_eq!(check.refusal, None);
            let rows = user_file_key_rows(&[], &check.warnings);
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert_eq!(rows[0].status, Status::Warn);
            let says = &rows[0].message;
            assert!(says.contains("dirs.audit in config.json is ignored"), "{says}");
            assert!(says.contains("`darkmux config set audit.dir '/vol/audit'`"), "{says}");
            assert!(says.contains("stay where they are"), "{says}");
            assert!(!says.contains("old default"), "the user set it: {says}");
        }
    }

    /// Why: #3987.
    #[test]
    fn no_audit_files_reads_by_whether_auditing_is_on() {
        let off = no_audit_files_check(false, "/a");
        assert_eq!((off.status, off.message.as_str()), (Status::Warn, "no audit files under /a"));
        assert!(off.hint.unwrap().contains("opt-in"));
        let on = no_audit_files_check(true, "/a");
        assert_eq!(on.status, Status::Warn);
        assert_eq!(on.message, darkmux_flow::no_audit_files_line(true, "/a"), "the verb's own sentence");
        let hint = on.hint.unwrap();
        assert!(!hint.contains("opt-in") && hint.contains("exits 1"), "{hint}");
    }

    /// Why: #3057.
    #[test]
    fn a_retired_key_holding_a_set_value_is_still_a_fail_row() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"remote": {"max_tokens_per_step": 50000}}"#).unwrap();
        let problem = darkmux_types::user_files::config_json_problem_at(&path).expect("a set cap refuses");
        let rows = user_file_key_rows(&[problem], &[]);
        assert_eq!(rows[0].status, Status::Fail);
    }

    #[test]
    fn a_mistyped_config_value_is_a_fail_row() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"redis": {"enabled": true, "port": "x"}}"#).unwrap();
        let problem = darkmux_types::user_files::config_json_problem_at(&path).unwrap();
        let rows = user_file_key_rows(&[problem], &[]);
        assert_eq!(rows[0].status, Status::Fail);
        assert!(rows[0].message.contains("`redis.port` must be an integer from 0 to 65535, got a string"), "{}", rows[0].message);
    }

    /// `config.json` drops every setting to its default over one. Why: #3642.
    #[test]
    fn a_duplicate_config_key_is_a_fail_row_whose_fix_says_the_file_fails_to_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"machine_id": "a", "redis": {"enabled": true}, "machine_id": "b"}"#).unwrap();
        let problem = darkmux_types::user_files::config_json_problem_at(&path).expect("a duplicate key is a problem");
        let rows = user_file_key_rows(&[problem], &[]);
        assert_eq!(rows[0].status, Status::Fail);
        assert!(rows[0].message.contains("duplicate key `machine_id`"), "{}", rows[0].message);
        let hint = rows[0].hint.clone().unwrap_or_default();
        assert!(hint.contains("delete") && hint.contains("every setting falls back to its default"), "{hint}");
        assert!(!hint.contains("it does nothing"), "{hint}");
    }

    #[test]
    fn a_duplicate_map_entry_is_a_fail_row_whose_fix_says_the_last_copy_is_used() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"role_profiles": {"coder": "p", "coder": "q"}}"#).unwrap();
        let problem = darkmux_types::user_files::config_json_problem_at(&path).expect("a duplicate entry is a problem");
        let rows = user_file_key_rows(&[problem], &[]);
        assert_eq!(rows[0].status, Status::Fail);
        assert!(rows[0].message.contains("duplicate key `role_profiles.coder`") && rows[0].message.contains("only the last copy is used"), "{}", rows[0].message);
        let hint = rows[0].hint.clone().unwrap_or_default();
        assert!(hint.contains("delete") && hint.contains("only the last copy of each used"), "{hint}");
        assert!(!hint.contains("falls back") && !hint.contains("fails to load"), "{hint}");
    }

    #[test]
    fn past_the_trial_cap_the_fix_says_the_file_may_fail_to_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let n = darkmux_types::user_files::MAX_REPEAT_TRIALS + 1;
        let entries: Vec<String> = (0..n).map(|i| format!(r#""r{i}": "p", "r{i}": "q""#)).collect();
        std::fs::write(&path, format!(r#"{{"role_profiles": {{{}}}}}"#, entries.join(", "))).unwrap();
        let problem = darkmux_types::user_files::config_json_problem_at(&path).expect("refused");
        let hint = user_file_key_rows(&[problem], &[])[0].hint.clone().unwrap_or_default();
        assert!(hint.contains("may fail to load, or load with only the last copy"), "{hint}");
    }

    #[test]
    fn a_file_name_cannot_forge_a_doctor_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a\n  \u{202e}ok.json");
        std::fs::write(&path, r#"{"rediss": 1}"#).unwrap();
        let problem = darkmux_types::user_files::config_json_problem_at(&path).unwrap();
        let row = &user_file_key_rows(&[problem], &[])[0];
        for text in [&row.name, &row.message] {
            assert!(!text.contains('\n') && !text.contains('\u{202e}'), "{text:?}");
        }
    }

    #[test]
    fn an_inline_endpoint_object_is_a_fail_row_naming_the_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        std::fs::write(
            &path,
            r#"{"profiles":{"p":{"models":[{"id":"gpt","endpoint":{"url":"https://api.example/v1"}}]}}}"#,
        )
        .unwrap();
        let problem = darkmux_profiles::profiles::user_file_problem(&path).unwrap();
        let row = &user_file_key_rows(&[problem], &[])[0];
        assert_eq!(row.status, Status::Fail);
        assert!(row.message.contains("profiles.p.models[0].endpoint"), "{}", row.message);
        assert!(row.message.contains("endpoints.\"api.example\""), "{}", row.message);
        assert!(row.message.contains("Refused at preflight by"), "{}", row.message);
        assert!(row.hint.as_deref().is_some_and(|h| h.contains("rewrite")), "{:?}", row.hint);
    }

    #[serial_test::serial]
    #[test]
    fn doctor_runs_to_completion_against_broken_user_files() {
        let state = IsolatedState::new();
        std::fs::create_dir_all(state.join("roles")).unwrap();
        std::fs::write(state.join("roles/broken.json"), "{\"id\": ").unwrap();
        std::fs::create_dir_all(state.join("crews")).unwrap();
        std::fs::write(state.join("crews/c.json"), r#"{"id": "c", "description": "d", "membrs": []}"#).unwrap();
        let report = run();
        let rows = rows_named(&report.checks);
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!(rows.iter().all(|r| r.status == Status::Fail));
        let text: String = rows.iter().map(|r| r.message.as_str()).collect();
        assert!(text.contains("broken.json: not valid JSON"), "{text}");
        assert!(text.contains("unknown key `membrs`: did you mean `members`?"), "{text}");
        assert!(text.contains("Nothing that starts work reads this file"), "a crew manifest refuses nothing: {text}");
    }
}

#[cfg(test)]
mod user_file_hint_tests {
    use super::*;

    fn row_for(text: &str) -> Check {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, text).unwrap();
        let problem = darkmux_types::user_files::config_json_problem_at(&path).unwrap();
        user_file_key_rows(&[problem], &[]).remove(0)
    }

    #[test]
    fn each_problem_kind_names_its_own_consequence() {
        let unknown = row_for(r#"{"redis": {"hots": "h"}}"#).hint.unwrap();
        assert!(unknown.contains("does nothing"), "{unknown}");
        for text in [r#"{"redis": {"port": "x"}}"#, r#"{"redis": "#] {
            let hint = row_for(text).hint.unwrap();
            assert!(!hint.contains("ignores") && !hint.contains("does nothing"), "{text}: {hint}");
            assert!(hint.contains("every setting falls back to its default"), "{text}: {hint}");
        }
    }
}
