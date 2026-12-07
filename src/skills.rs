//! Skill installer — copy bundled agent-invokable skills into a Claude Code
//! (or compatible) skills directory. Driven by `darkmux init` (#1426 retired
//! the standalone `skills` verb; init is the one setup/refresh verb, and
//! `darkmux doctor` flags stale darkmux-* skills and points back at it).
//!
//! Source priority:
//!   1. An on-disk skills source the operator placed or named (see
//!      [`locate_on_disk_skills_source`]): `DARKMUX_SKILLS_DIR` /
//!      `dirs.skills`, then `~/.darkmux/skills`, then the system path. A
//!      developer iterating on skills in a checkout names it explicitly:
//!      `DARKMUX_SKILLS_DIR=$PWD/skills darkmux init`.
//!   2. Compiled-in embedded skills (the `EMBEDDED_SKILLS` const) — the
//!      default for every `brew` / `cargo install` user.
//!
//! (#3795) The working directory is never a source, and only `darkmux-*`
//! names are installed from any source. The target is the operator's global
//! skills folder, which every later agent session loads as instructions, so
//! a repository the shell happens to stand in must not be able to add a
//! skill there or replace a shipped one. This is the same trust boundary
//! `darkmux_types::paths` draws for a repo's `.darkmux/`.
//!
//! Destination: `~/.claude/skills/<skill-name>/SKILL.md` by default.

use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};

/// Skills compiled into the binary at build time. Each entry is
/// `(skill-name, SKILL.md content)` where the content is read verbatim from
/// `skills/<name>/SKILL.md` at compile time. Used as the fallback when no
/// on-disk skills source is found — makes `cargo install --path .` produce
/// a binary that can `darkmux init` from any directory.
const EMBEDDED_SKILLS: &[(&str, &str)] = &[
    (
        "darkmux-bootstrap",
        include_str!("../skills/darkmux-bootstrap/SKILL.md"),
    ),
    (
        "darkmux-mission-debrief",
        include_str!("../skills/darkmux-mission-debrief/SKILL.md"),
    ),
    (
        "darkmux-enable-audit",
        include_str!("../skills/darkmux-enable-audit/SKILL.md"),
    ),
    (
        "darkmux-add-machine",
        include_str!("../skills/darkmux-add-machine/SKILL.md"),
    ),
    (
        "darkmux-status",
        include_str!("../skills/darkmux-status/SKILL.md"),
    ),
    (
        "darkmux-list-stacks",
        include_str!("../skills/darkmux-list-stacks/SKILL.md"),
    ),
    (
        "darkmux-list-workloads",
        include_str!("../skills/darkmux-list-workloads/SKILL.md"),
    ),
    (
        "darkmux-lab-run",
        include_str!("../skills/darkmux-lab-run/SKILL.md"),
    ),
    (
        "darkmux-list-runs",
        include_str!("../skills/darkmux-list-runs/SKILL.md"),
    ),
    (
        "darkmux-analyze-run",
        include_str!("../skills/darkmux-analyze-run/SKILL.md"),
    ),
    (
        "darkmux-compare-runs",
        include_str!("../skills/darkmux-compare-runs/SKILL.md"),
    ),
    (
        "darkmux-design-profile",
        include_str!("../skills/darkmux-design-profile/SKILL.md"),
    ),
    (
        "darkmux-scan-and-suggest",
        include_str!("../skills/darkmux-scan-and-suggest/SKILL.md"),
    ),
    (
        "darkmux-qa-review",
        include_str!("../skills/darkmux-qa-review/SKILL.md"),
    ),
    (
        "darkmux-escalation-handler",
        include_str!("../skills/darkmux-escalation-handler/SKILL.md"),
    ),
    // (#2310 P4e) SHIPPED, not maintainer-only: it operates on the
    // operator's own finding/mod stores, never on the darkmux source tree.
    // It is also the half of `review`'s create-mods phase darkmux cannot
    // perform itself — that phase waits for a mod a frontier session
    // records, and this is the procedure that records it.
    (
        "darkmux-mod-create",
        include_str!("../skills/darkmux-mod-create/SKILL.md"),
    ),
    // (#2913, 4.0) Replaces the retired `lab notebook` verbs and the
    // `scribe` role: the orchestrator drafts the entry from
    // `run stats --json` and writes it where the operator says.
    (
        "darkmux-lab-notebook",
        include_str!("../skills/darkmux-lab-notebook/SKILL.md"),
    ),
];

/// On-disk `skills/darkmux-*` directories deliberately NOT embedded, and so
/// deliberately NOT shipped to `brew` / `cargo install` users.
///
/// These are MAINTAINER skills — they operate on the darkmux source tree itself
/// (cutting a release, syncing the tap), so a user who never clones the repo has
/// no use for them, and the skill's own description says as much.
///
/// The exclusion is NAMED rather than implicit (#1449's class: we guard the
/// generator, but the user has the artifact):
/// `embedded_covers_every_shipped_skill` asserts every `skills/darkmux-*`
/// dir is either embedded or named here, so a new skill cannot go silently
/// unshipped the way `darkmux-qa-review` and `darkmux-escalation-handler` did.
#[cfg(test)]
pub const MAINTAINER_ONLY_SKILLS: &[&str] = &["darkmux-point-release"];

/// The skills compiled into this binary, as `(name, SKILL.md content)`. The
/// doctor's freshness check (#1426) consumes this via `main.rs` so the
/// `darkmux-doctor` crate — which cannot depend on this root binary crate —
/// stays a pure evaluator over caller-supplied input.
pub fn embedded_skills() -> &'static [(&'static str, &'static str)] {
    EMBEDDED_SKILLS
}

/// The directories `darkmux init` installs skills into (`~/.claude/skills`,
/// `~/.gemini/config/skills`). Exposed so the doctor's freshness check (#1426)
/// evaluates the same install locations `init` writes, with no target-
/// resolution logic duplicated into the doctor crate.
pub fn install_target_dirs() -> Result<Vec<PathBuf>> {
    default_skills_targets()
}

#[derive(Debug, Default)]
pub struct InstallOptions {
    pub target: Option<PathBuf>,
    pub force: bool,
    pub dry_run: bool,
    /// (#1426) Overwrite an already-installed `darkmux-*` skill even when
    /// `force` is false. `darkmux init` sets this so a re-run after a binary
    /// upgrade refreshes the bundled skills (the doctor freshness fix_hint
    /// depends on the refresh happening). Only ever affects `darkmux-*` names,
    /// and the installer only ever writes `darkmux-*` skills (#3795), so user
    /// skills are never touched regardless.
    pub refresh_darkmux: bool,
}

#[derive(Debug, Default)]
pub struct InstallReport {
    pub source: PathBuf,
    pub targets: Vec<PathBuf>,
    pub installed: Vec<String>,
    pub skipped: Vec<String>,
    pub overwritten: Vec<String>,
    /// (#1927) `darkmux-*` skills `refresh_darkmux` declined to touch because
    /// the installed copy is locally modified (or has no recorded provenance,
    /// which is treated the same — unknown means protect). Present only when
    /// `refresh_darkmux` was set and `force` was not; `--force` overrides this
    /// protection and such names land in `force_overwrote_modified` instead.
    pub protected: Vec<String>,
    /// (#1927) `darkmux-*` skills that WERE locally modified but got
    /// overwritten anyway because `--force` was passed. Always a subset of
    /// `overwritten` — surfaced separately so callers can say plainly what a
    /// forced install just discarded.
    pub force_overwrote_modified: Vec<String>,
    /// (#3795) Skills an on-disk source offered under a name outside the
    /// `darkmux-*` namespace. Never installed, from any source, even with
    /// `--force`; listed so the operator can see what the source carried.
    pub ignored: Vec<String>,
}

pub fn install_skills(opts: &InstallOptions) -> Result<InstallReport> {
    let targets = match &opts.target {
        Some(p) => vec![p.clone()],
        None => default_skills_targets()?,
    };

    let mut report = InstallReport {
        source: PathBuf::new(),
        targets: targets.clone(),
        ..Default::default()
    };

    let source = locate_on_disk_skills_source()?;
    report.source = source.clone().unwrap_or_else(|| PathBuf::from("<embedded>"));

    for target in &targets {
        if !opts.dry_run && !target.exists() {
            fs::create_dir_all(target)
                .with_context(|| format!("creating {}", target.display()))?;
        }

        let sub_report = if let Some(src) = &source {
            install_from_disk(src, target, opts)?
        } else {
            install_from_embedded(target, opts)?
        };

        merge_unique(&mut report.installed, sub_report.installed);
        merge_unique(&mut report.overwritten, sub_report.overwritten);
        merge_unique(&mut report.skipped, sub_report.skipped);
        merge_unique(&mut report.protected, sub_report.protected);
        merge_unique(&mut report.force_overwrote_modified, sub_report.force_overwrote_modified);
        merge_unique(&mut report.ignored, sub_report.ignored);
    }

    Ok(report)
}

/// Append each name in `from` that `into` does not already hold: one target's
/// report folded into the whole install's, a name listed once.
fn merge_unique(into: &mut Vec<String>, from: Vec<String>) {
    for s in from {
        if !into.contains(&s) {
            into.push(s);
        }
    }
}

/// (#1927) Provenance sidecar filename, written alongside `SKILL.md` inside
/// every installed `darkmux-*` skill directory. Holds the BLAKE3 hash of
/// exactly the bytes this binary last wrote to that skill's `SKILL.md`,
/// stamped every time `install_skills` (via `darkmux init`) writes one.
///
/// The extension and the `blake3:` content prefix both name the algorithm on
/// purpose. A BLAKE3 digest is 64 hex characters — exactly a SHA-256's
/// width — so a bare hex file called `.sha256` reads as verifiable with
/// `shasum -a 256`, fails that check every time, and tells an operator
/// inspecting their own `~/.claude/skills` that darkmux corrupted the file.
/// Naming the algorithm is the difference between a checkable claim and a
/// misleading one.
///
/// A skill whose live `SKILL.md` still hashes to the stamped value has not
/// been touched by anything but darkmux since darkmux's own last write, so
/// `refresh_darkmux` may overwrite it without asking. A skill with no stamp
/// (every skill installed before this file existed) or a stamp that no
/// longer matches (an operator's edit landed since darkmux last wrote it) is
/// unknown-or-modified — `refresh_darkmux` alone must decline; only
/// `--force` may overwrite it. Never written for non-`darkmux-*` skills:
/// `refresh_darkmux` never touches those regardless, so provenance for them
/// is meaningless.
const PROVENANCE_FILE: &str = ".darkmux-installed.blake3";

/// Prefix written into `PROVENANCE_FILE` ahead of the hex digest, so the file
/// says what it holds. Read is lenient (a bare digest is still accepted) in
/// keeping with the config-leniency contract.
const PROVENANCE_PREFIX: &str = "blake3:";

fn content_hash(content: &str) -> String {
    blake3::hash(content.as_bytes()).to_hex().to_string()
}

fn read_provenance_hash(skill_dir: &Path) -> Option<String> {
    let raw = fs::read_to_string(skill_dir.join(PROVENANCE_FILE)).ok()?;
    let trimmed = raw.trim();
    // Lenient on read: accept `blake3:<hex>` (what we write) or a bare digest.
    Some(
        trimmed
            .strip_prefix(PROVENANCE_PREFIX)
            .unwrap_or(trimmed)
            .trim()
            .to_string(),
    )
}

fn write_provenance_hash(skill_dir: &Path, content: &str) -> Result<()> {
    let path = skill_dir.join(PROVENANCE_FILE);
    let body = format!("{PROVENANCE_PREFIX}{}\n", content_hash(content));
    fs::write(&path, body).with_context(|| format!("writing {}", path.display()))
}

/// Whether an installed `darkmux-*` skill has drifted from what darkmux
/// itself last wrote, and so must not be silently refreshed. Content
/// byte-identical to what would be written now is never "modified" — there
/// is nothing to lose by rewriting it. Otherwise: a recorded provenance hash
/// matching the installed content's hash means nothing touched the file
/// since darkmux's last write (an older bundled version, safe to refresh);
/// no stamp, or one that doesn't match, is unknown-or-edited and protected.
fn is_locally_modified(skill_dir: &Path, installed_content: &str, bundled_content: &str) -> bool {
    if installed_content == bundled_content {
        return false;
    }
    match read_provenance_hash(skill_dir) {
        Some(stored) => stored != content_hash(installed_content),
        None => true,
    }
}

/// What to do with one already-installed skill. `force` always overwrites
/// (the explicit "yes, discard it" escape hatch); short of that,
/// `refresh_darkmux` (scoped to `darkmux-*` names) overwrites only an
/// unmodified copy and protects a modified-or-unknown one; anything else is
/// the pre-#1927 skip.
enum ExistingSkillAction {
    Overwrite { modified: bool },
    Protect,
    Skip,
}

fn decide_existing_skill_action(
    dst_skill_dir: &Path,
    installed_content: &str,
    bundled_content: &str,
    is_darkmux: bool,
    opts: &InstallOptions,
) -> ExistingSkillAction {
    let modified = is_darkmux && is_locally_modified(dst_skill_dir, installed_content, bundled_content);
    if opts.force {
        return ExistingSkillAction::Overwrite { modified };
    }
    // (#1426) `refresh_darkmux` refreshes an already-installed darkmux-*
    // skill without requiring --force, so `darkmux init` re-runs pick up an
    // upgraded binary's skills. Never applies to non-darkmux names.
    let refresh = opts.refresh_darkmux && is_darkmux;
    if !refresh {
        return ExistingSkillAction::Skip;
    }
    if modified {
        ExistingSkillAction::Protect
    } else {
        ExistingSkillAction::Overwrite { modified: false }
    }
}

/// The namespace darkmux owns in a skills folder. Only names in it are ever
/// installed (#3795), refreshed (#1426) or stamped with provenance (#1927).
const DARKMUX_PREFIX: &str = "darkmux-";

fn install_from_disk(
    source: &Path,
    target: &Path,
    opts: &InstallOptions,
) -> Result<InstallReport> {
    let disk = read_disk_skills(source)?;
    let entries = disk.installable.iter().map(|(name, body)| (name.as_str(), body.as_str()));
    let mut report = install_entries(source.to_path_buf(), target, entries, opts)?;
    report.ignored = disk.ignored;
    Ok(report)
}

fn install_from_embedded(target: &Path, opts: &InstallOptions) -> Result<InstallReport> {
    install_entries(PathBuf::from("<embedded>"), target, EMBEDDED_SKILLS.iter().copied(), opts)
}

/// What an on-disk skills source offers, each list sorted by name.
struct DiskSkills {
    /// The `darkmux-*` skills, as `(name, SKILL.md body)`.
    installable: Vec<(String, String)>,
    /// The names outside the `darkmux-*` namespace, never installed (#3795).
    ignored: Vec<String>,
}

/// Read an on-disk skills source into [`DiskSkills`]. A directory without a
/// `SKILL.md` is not a skill.
fn read_disk_skills(source: &Path) -> Result<DiskSkills> {
    let mut skills = Vec::new();
    let mut ignored = Vec::new();
    for entry in fs::read_dir(source).with_context(|| format!("reading {}", source.display()))? {
        let path = entry?.path();
        let Some(name) = skill_dir_name(&path) else {
            continue;
        };
        if !name.starts_with(DARKMUX_PREFIX) {
            ignored.push(name);
            continue;
        }
        let skill_md = path.join("SKILL.md");
        let body = fs::read_to_string(&skill_md).with_context(|| format!("reading {}", skill_md.display()))?;
        skills.push((name, body));
    }
    skills.sort();
    ignored.sort();
    Ok(DiskSkills { installable: skills, ignored })
}

/// The skill name of a source entry: a directory holding a `SKILL.md`, with a
/// UTF-8 name. `None` for anything else.
fn skill_dir_name(path: &Path) -> Option<String> {
    if !path.is_dir() || !path.join("SKILL.md").exists() {
        return None;
    }
    path.file_name().and_then(|n| n.to_str()).filter(|n| !n.is_empty()).map(str::to_string)
}

/// Install each `(name, body)` into `target`, the one path both sources take.
fn install_entries<'a>(
    source: PathBuf,
    target: &Path,
    entries: impl IntoIterator<Item = (&'a str, &'a str)>,
    opts: &InstallOptions,
) -> Result<InstallReport> {
    let mut report = InstallReport { source, targets: vec![target.to_path_buf()], ..Default::default() };
    for (name, body) in entries {
        install_one(target, name, body, opts, &mut report)?;
    }
    Ok(report)
}

/// Install one skill, recording on `report` what happened to it.
fn install_one(target: &Path, name: &str, body: &str, opts: &InstallOptions, report: &mut InstallReport) -> Result<()> {
    let dst_skill_dir = target.join(name);
    let dst_skill_md = dst_skill_dir.join("SKILL.md");
    let already_exists = dst_skill_md.exists();
    if already_exists && !may_replace(&dst_skill_dir, name, body, opts, report) {
        return Ok(());
    }
    if !opts.dry_run {
        write_installed_skill(&dst_skill_dir, name, body)?;
    }
    let list = if already_exists { &mut report.overwritten } else { &mut report.installed };
    list.push(name.to_string());
    Ok(())
}

/// Whether an already-installed skill may be replaced with `body`, recording
/// a skip, a protection, or a forced overwrite of a modified copy on `report`.
fn may_replace(dst_skill_dir: &Path, name: &str, body: &str, opts: &InstallOptions, report: &mut InstallReport) -> bool {
    let installed_content = fs::read_to_string(dst_skill_dir.join("SKILL.md")).unwrap_or_default();
    let is_darkmux = name.starts_with(DARKMUX_PREFIX);
    match decide_existing_skill_action(dst_skill_dir, &installed_content, body, is_darkmux, opts) {
        ExistingSkillAction::Skip => report.skipped.push(name.to_string()),
        ExistingSkillAction::Protect => report.protected.push(name.to_string()),
        ExistingSkillAction::Overwrite { modified } => {
            if modified {
                report.force_overwrote_modified.push(name.to_string());
            }
            return true;
        }
    }
    false
}

/// Write one skill's `SKILL.md`, and its provenance stamp when it is a
/// `darkmux-*` skill (#1927).
fn write_installed_skill(dst_skill_dir: &Path, name: &str, body: &str) -> Result<()> {
    fs::create_dir_all(dst_skill_dir).with_context(|| format!("creating {}", dst_skill_dir.display()))?;
    let dst_skill_md = dst_skill_dir.join("SKILL.md");
    fs::write(&dst_skill_md, body).with_context(|| format!("writing {}", dst_skill_md.display()))?;
    if name.starts_with(DARKMUX_PREFIX) {
        write_provenance_hash(dst_skill_dir, body)?;
    }
    Ok(())
}

/// Sentinel file inside a directory that confirms it's a darkmux skills bundle.
const SENTINEL: &str = ".darkmux-skills";

/// Find an on-disk darkmux skills source directory, in priority order:
///   1. `$DARKMUX_SKILLS_DIR`, then `config.dirs.skills`
///   2. `~/.darkmux/skills/`
///   3. `/usr/local/share/darkmux/skills/`
///
/// Each candidate must contain the `.darkmux-skills` sentinel file to qualify,
/// so a directory that merely shares a name is not taken for a source.
///
/// (#3795) The working directory is NOT a candidate. It used to be, second,
/// and the sentinel was meant to keep another project's `skills/` out; but
/// any repository can ship the sentinel, so `darkmux init` run in a cloned
/// repository installed that repository's text into the operator's global
/// skills folder. Every candidate now is one the operator placed or named.
/// A developer installing from a darkmux checkout names it:
/// `DARKMUX_SKILLS_DIR=$PWD/skills darkmux init`.
///
/// A relative override would name a different source in every directory,
/// the working directory again, so one is refused, naming the setting
/// ([`darkmux_types::config_access::relative_skills_dir_problem`]).
///
/// Returns `None` if no qualifying on-disk source is found — callers should
/// fall back to the binary-embedded `EMBEDDED_SKILLS` const.
fn locate_on_disk_skills_source() -> Result<Option<PathBuf>> {
    if let Some(problem) = darkmux_types::config_access::relative_skills_dir_problem() {
        anyhow::bail!(problem);
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    // Override candidates: env(DARKMUX_SKILLS_DIR) then config.dirs.skills
    // (#661 Slice 3), ahead of home/system.
    candidates.extend(darkmux_types::config_access::skills_override_dirs());
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join(".darkmux").join("skills"));
    }
    candidates.push(PathBuf::from("/usr/local/share/darkmux/skills"));

    for p in &candidates {
        if p.exists() && p.is_dir() && p.join(SENTINEL).exists() {
            return Ok(Some(p.clone()));
        }
    }
    Ok(None)
}

/// Default install targets. Automatically detects `~/.claude/` and `~/.gemini/`
/// and returns both if present, defaulting to Claude as a fallback.
fn default_skills_targets() -> Result<Vec<PathBuf>> {
    let home = dirs::home_dir()
        .ok_or_else(|| anyhow::anyhow!("could not resolve home directory"))?;
    let mut targets = Vec::new();

    let claude_dir = home.join(".claude");
    if claude_dir.exists() {
        targets.push(claude_dir.join("skills"));
    }

    let gemini_dir = home.join(".gemini");
    if gemini_dir.exists() {
        targets.push(gemini_dir.join("config").join("skills"));
    }

    if targets.is_empty() {
        // Fallback to Claude target to preserve legacy default behavior
        targets.push(claude_dir.join("skills"));
    }

    Ok(targets)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use tempfile::TempDir;

    fn write_skill(source: &Path, name: &str, body: &str) {
        let dir = source.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), body).unwrap();
        // Ensure the sentinel exists so locate_on_disk_skills_source() accepts the dir.
        let _ = fs::write(source.join(SENTINEL), "test fixture sentinel");
    }

    #[serial_test::serial]
    #[test]
    fn install_copies_all_skills_to_target() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("skills");
        write_skill(&src, "darkmux-list-runs", "---\nname: x\n---\nbody");
        write_skill(&src, "darkmux-status", "---\nname: y\n---\nbody");

        let target = tmp.path().join("dest");
        unsafe { env::set_var("DARKMUX_SKILLS_DIR", src.to_str().unwrap()) };
        let report = install_skills(&InstallOptions {
            target: Some(target.clone()),
            force: false,
            dry_run: false,
            refresh_darkmux: false,
        })
        .unwrap();
        unsafe { env::remove_var("DARKMUX_SKILLS_DIR") };

        assert_eq!(report.installed.len(), 2);
        assert!(report.installed.contains(&"darkmux-list-runs".to_string()));
        assert!(report.installed.contains(&"darkmux-status".to_string()));
        assert!(target.join("darkmux-list-runs/SKILL.md").exists());
        assert!(target.join("darkmux-status/SKILL.md").exists());
    }

    #[serial_test::serial]
    #[test]
    fn install_skips_existing_without_force() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("skills");
        write_skill(&src, "darkmux-alpha", "v1");
        let target = tmp.path().join("dest");
        fs::create_dir_all(target.join("darkmux-alpha")).unwrap();
        fs::write(target.join("darkmux-alpha/SKILL.md"), "existing").unwrap();

        unsafe { env::set_var("DARKMUX_SKILLS_DIR", src.to_str().unwrap()) };
        let report = install_skills(&InstallOptions {
            target: Some(target.clone()),
            force: false,
            dry_run: false,
            refresh_darkmux: false,
        })
        .unwrap();
        unsafe { env::remove_var("DARKMUX_SKILLS_DIR") };

        assert!(report.skipped.contains(&"darkmux-alpha".to_string()));
        assert!(report.installed.is_empty());
        assert_eq!(fs::read_to_string(target.join("darkmux-alpha/SKILL.md")).unwrap(), "existing");
    }

    #[serial_test::serial]
    #[test]
    fn install_overwrites_with_force() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("skills");
        write_skill(&src, "darkmux-alpha", "v2-source");
        let target = tmp.path().join("dest");
        fs::create_dir_all(target.join("darkmux-alpha")).unwrap();
        fs::write(target.join("darkmux-alpha/SKILL.md"), "existing").unwrap();

        unsafe { env::set_var("DARKMUX_SKILLS_DIR", src.to_str().unwrap()) };
        let report = install_skills(&InstallOptions {
            target: Some(target.clone()),
            force: true,
            dry_run: false,
            refresh_darkmux: false,
        })
        .unwrap();
        unsafe { env::remove_var("DARKMUX_SKILLS_DIR") };

        assert!(report.overwritten.contains(&"darkmux-alpha".to_string()));
        assert_eq!(fs::read_to_string(target.join("darkmux-alpha/SKILL.md")).unwrap(), "v2-source");
    }

    /// (#1927) `refresh_darkmux: true` (what `darkmux init` passes) overwrites an
    /// already-installed `darkmux-*` skill WITHOUT requiring `--force` ONLY when
    /// the operator never touched it — the very first `install_skills` call
    /// stamps provenance for the skill it just wrote, and a second call whose
    /// bundled content moved on (a binary upgrade) but whose installed copy is
    /// byte-identical to what the first call wrote is safe to refresh silently.
    /// This is #1426's whole point and has to survive #1927's fix.
    #[serial_test::serial]
    #[test]
    fn refresh_darkmux_overwrites_unmodified_darkmux_skill_without_force() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("skills");
        write_skill(&src, "darkmux-alpha", "v1-source");
        let target = tmp.path().join("dest");

        unsafe { env::set_var("DARKMUX_SKILLS_DIR", src.to_str().unwrap()) };
        // First install establishes provenance for v1 — nothing to refresh yet.
        install_skills(&InstallOptions {
            target: Some(target.clone()),
            force: false,
            dry_run: false,
            refresh_darkmux: false,
        })
        .unwrap();

        // Binary upgrade: the bundled skill moves to v2. The operator never
        // touched the installed copy in between.
        fs::write(src.join("darkmux-alpha/SKILL.md"), "v2-source").unwrap();

        let report = install_skills(&InstallOptions {
            target: Some(target.clone()),
            force: false,
            dry_run: false,
            refresh_darkmux: true,
        })
        .unwrap();
        unsafe { env::remove_var("DARKMUX_SKILLS_DIR") };

        assert!(report.overwritten.contains(&"darkmux-alpha".to_string()));
        assert!(report.protected.is_empty());
        assert!(report.skipped.is_empty());
        assert_eq!(
            fs::read_to_string(target.join("darkmux-alpha/SKILL.md")).unwrap(),
            "v2-source"
        );
    }

    /// (#1927) The exact bug from the issue: an operator customizes a
    /// darkmux-installed skill, the binary is upgraded, and `darkmux init` runs
    /// again. `refresh_darkmux` alone must NOT discard the edit — it has to be
    /// protected — and `--force` remains the explicit "yes, overwrite my edits"
    /// escape hatch.
    #[serial_test::serial]
    #[test]
    fn refresh_darkmux_protects_operator_edit_but_force_overwrites_it() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("skills");
        write_skill(&src, "darkmux-alpha", "v1-source");
        let target = tmp.path().join("dest");

        unsafe { env::set_var("DARKMUX_SKILLS_DIR", src.to_str().unwrap()) };
        // First install establishes provenance for v1.
        install_skills(&InstallOptions {
            target: Some(target.clone()),
            force: false,
            dry_run: false,
            refresh_darkmux: false,
        })
        .unwrap();

        // The operator customizes the installed copy.
        fs::write(target.join("darkmux-alpha/SKILL.md"), "operator-customized").unwrap();

        // Binary upgrade ships a new bundled version.
        fs::write(src.join("darkmux-alpha/SKILL.md"), "v2-source").unwrap();

        let report = install_skills(&InstallOptions {
            target: Some(target.clone()),
            force: false,
            dry_run: false,
            refresh_darkmux: true,
        })
        .unwrap();

        assert!(report.protected.contains(&"darkmux-alpha".to_string()));
        assert!(report.overwritten.is_empty());
        assert_eq!(
            fs::read_to_string(target.join("darkmux-alpha/SKILL.md")).unwrap(),
            "operator-customized",
            "the edit survives a refresh-only re-run"
        );

        // --force is still the explicit "yes, discard my edit" escape hatch.
        let forced = install_skills(&InstallOptions {
            target: Some(target.clone()),
            force: true,
            dry_run: false,
            refresh_darkmux: true,
        })
        .unwrap();
        unsafe { env::remove_var("DARKMUX_SKILLS_DIR") };

        assert!(forced.overwritten.contains(&"darkmux-alpha".to_string()));
        assert!(forced.force_overwrote_modified.contains(&"darkmux-alpha".to_string()));
        assert_eq!(
            fs::read_to_string(target.join("darkmux-alpha/SKILL.md")).unwrap(),
            "v2-source",
            "--force discards the edit"
        );
    }

    /// (#1927) Migration case: a `darkmux-*` skill installed by a pre-#1927
    /// binary has content on disk (possibly customized, possibly just an old
    /// bundled version) but no recorded provenance — because provenance
    /// recording did not exist yet. `refresh_darkmux` cannot tell those two
    /// cases apart, and operator sovereignty says unknown means protect: it
    /// must decline, the same as a proven-modified skill, until the operator
    /// passes `--force` once to establish trust going forward.
    #[serial_test::serial]
    #[test]
    fn refresh_darkmux_protects_skill_with_no_recorded_provenance() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("skills");
        write_skill(&src, "darkmux-alpha", "v2-source");
        let target = tmp.path().join("dest");
        // Simulates a pre-#1927 install: content on disk, no provenance sidecar
        // — install_skills() was never called against this directory.
        fs::create_dir_all(target.join("darkmux-alpha")).unwrap();
        fs::write(target.join("darkmux-alpha/SKILL.md"), "v1-stale-or-edited").unwrap();

        unsafe { env::set_var("DARKMUX_SKILLS_DIR", src.to_str().unwrap()) };
        let report = install_skills(&InstallOptions {
            target: Some(target.clone()),
            force: false,
            dry_run: false,
            refresh_darkmux: true,
        })
        .unwrap();
        unsafe { env::remove_var("DARKMUX_SKILLS_DIR") };

        assert!(report.protected.contains(&"darkmux-alpha".to_string()));
        assert!(report.overwritten.is_empty());
        assert_eq!(
            fs::read_to_string(target.join("darkmux-alpha/SKILL.md")).unwrap(),
            "v1-stale-or-edited"
        );
    }

    /// (#1927) The SAME protection has to hold on the EMBEDDED install path,
    /// not just the on-disk one. This is the path every `brew` / `cargo
    /// install` user actually runs — they have no `skills/` source dir and no
    /// `DARKMUX_SKILLS_DIR`, so `install_from_embedded` is the only code that
    /// ever touches their `~/.claude/skills`. #1927's bug was reported from
    /// exactly there. Without this test the whole decision block in
    /// `install_from_embedded` can be replaced with an unconditional
    /// `Overwrite` and every other test still passes.
    #[serial_test::serial]
    #[test]
    fn embedded_install_protects_operator_edit_and_refreshes_a_darkmux_written_copy() {
        unsafe { env::set_var("DARKMUX_SKILLS_DIR", "/no/such/path") };
        let prev = env::current_dir().unwrap();
        let tmp = TempDir::new().unwrap();
        env::set_current_dir(tmp.path()).unwrap();
        let target = tmp.path().join("dest");

        // Fresh install via the embedded path — stamps provenance for each.
        let first = install_skills(&InstallOptions {
            target: Some(target.clone()),
            force: false,
            dry_run: false,
            refresh_darkmux: false,
        })
        .unwrap();
        assert_eq!(first.source, PathBuf::from("<embedded>"));

        let edited = EMBEDDED_SKILLS[0].0;
        let darkmux_written = EMBEDDED_SKILLS[1].0;

        // The operator customizes one skill: no stamp matches it any more.
        fs::write(target.join(edited).join("SKILL.md"), "operator-customized").unwrap();

        // A second skill holds an OLDER copy that darkmux itself wrote — the
        // stamp matches the installed bytes, so it is provably untouched.
        let older = "an older bundled body darkmux wrote";
        fs::write(target.join(darkmux_written).join("SKILL.md"), older).unwrap();
        write_provenance_hash(&target.join(darkmux_written), older).unwrap();

        let report = install_skills(&InstallOptions {
            target: Some(target.clone()),
            force: false,
            dry_run: false,
            refresh_darkmux: true,
        })
        .unwrap();
        env::set_current_dir(prev).unwrap();
        unsafe { env::remove_var("DARKMUX_SKILLS_DIR") };

        assert!(
            report.protected.contains(&edited.to_string()),
            "the operator's edit must be protected on the embedded path too: {:?}",
            report.protected
        );
        assert_eq!(
            fs::read_to_string(target.join(edited).join("SKILL.md")).unwrap(),
            "operator-customized",
            "the edit survives"
        );
        assert!(
            report.overwritten.contains(&darkmux_written.to_string()),
            "a darkmux-written older copy must still refresh: {:?}",
            report.overwritten
        );
        assert!(!report.protected.contains(&darkmux_written.to_string()));
        assert_eq!(
            fs::read_to_string(target.join(darkmux_written).join("SKILL.md")).unwrap(),
            EMBEDDED_SKILLS[1].1,
            "the stale-but-unmodified copy was refreshed"
        );
    }

    /// (#1927 + the namespace contract) The provenance sidecar is darkmux's own
    /// state and is written ONLY into the `darkmux-*` namespace. The installer
    /// no longer writes any other name (#3795), so the writer itself is held
    /// to it: a skill outside the namespace comes away with its `SKILL.md` and
    /// nothing else, no darkmux bookkeeping file in a directory the operator
    /// owns.
    #[test]
    fn provenance_is_never_stamped_into_a_non_darkmux_skill() {
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("dest");
        write_installed_skill(&target.join("darkmux-alpha"), "darkmux-alpha", "v1-source").unwrap();
        write_installed_skill(&target.join("plain-skill"), "plain-skill", "v1-source").unwrap();

        assert!(target.join("plain-skill").join("SKILL.md").exists());
        assert!(
            target.join("darkmux-alpha").join(PROVENANCE_FILE).exists(),
            "a darkmux-* skill IS stamped"
        );
        assert!(
            !target.join("plain-skill").join(PROVENANCE_FILE).exists(),
            "a non-darkmux skill must never receive darkmux bookkeeping state"
        );
    }

    /// (#1927) The sidecar names its algorithm. A BLAKE3 digest is 64 hex
    /// characters — the same width as a SHA-256 — so a bare hex file named
    /// `.sha256` invites an operator to `shasum -a 256` their own skill, get a
    /// mismatch, and conclude darkmux corrupted it. Both the filename and the
    /// content prefix say `blake3`, and the recorded digest must actually be
    /// the BLAKE3 of the installed bytes.
    #[serial_test::serial]
    #[test]
    fn provenance_sidecar_names_its_algorithm_and_records_the_real_digest() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("skills");
        write_skill(&src, "darkmux-alpha", "the installed body");
        let target = tmp.path().join("dest");

        unsafe { env::set_var("DARKMUX_SKILLS_DIR", src.to_str().unwrap()) };
        install_skills(&InstallOptions {
            target: Some(target.clone()),
            force: false,
            dry_run: false,
            refresh_darkmux: false,
        })
        .unwrap();
        unsafe { env::remove_var("DARKMUX_SKILLS_DIR") };

        assert!(
            !PROVENANCE_FILE.contains("sha"),
            "the sidecar filename must not claim a SHA family: {PROVENANCE_FILE}"
        );
        let raw = fs::read_to_string(target.join("darkmux-alpha").join(PROVENANCE_FILE)).unwrap();
        assert!(
            raw.starts_with(PROVENANCE_PREFIX),
            "the sidecar body names its algorithm: {raw:?}"
        );
        assert_eq!(
            read_provenance_hash(&target.join("darkmux-alpha")).unwrap(),
            content_hash("the installed body"),
            "the recorded digest is the BLAKE3 of the bytes darkmux wrote"
        );
        // And a bare digest with no prefix still reads (lenient on read).
        fs::write(
            target.join("darkmux-alpha").join(PROVENANCE_FILE),
            content_hash("the installed body"),
        )
        .unwrap();
        assert_eq!(
            read_provenance_hash(&target.join("darkmux-alpha")).unwrap(),
            content_hash("the installed body")
        );
    }

    /// (#1927) `--dry-run` has to say which skills WOULD be protected, not just
    /// which would be rewritten — this is what lets an operator catch the loss
    /// before it happens.
    #[serial_test::serial]
    #[test]
    fn dry_run_reports_protected_skill_without_writing_anything() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("skills");
        write_skill(&src, "darkmux-alpha", "v2-source");
        let target = tmp.path().join("dest");
        fs::create_dir_all(target.join("darkmux-alpha")).unwrap();
        fs::write(target.join("darkmux-alpha/SKILL.md"), "operator-customized").unwrap();

        unsafe { env::set_var("DARKMUX_SKILLS_DIR", src.to_str().unwrap()) };
        let report = install_skills(&InstallOptions {
            target: Some(target.clone()),
            force: false,
            dry_run: true,
            refresh_darkmux: true,
        })
        .unwrap();
        unsafe { env::remove_var("DARKMUX_SKILLS_DIR") };

        assert!(report.protected.contains(&"darkmux-alpha".to_string()));
        assert!(report.overwritten.is_empty());
        assert_eq!(
            fs::read_to_string(target.join("darkmux-alpha/SKILL.md")).unwrap(),
            "operator-customized",
            "dry-run never writes"
        );
    }

    /// (#1426, #3795) A non-darkmux skill in the install source never touches
    /// the operator's skill of the same name: it is ignored, not refreshed,
    /// and reported as ignored so the operator can see what the source held.
    #[serial_test::serial]
    #[test]
    fn refresh_darkmux_does_not_touch_non_darkmux_skill_without_force() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("skills");
        write_skill(&src, "plain-skill", "v2-source");
        let target = tmp.path().join("dest");
        fs::create_dir_all(target.join("plain-skill")).unwrap();
        fs::write(target.join("plain-skill/SKILL.md"), "user-owned").unwrap();

        unsafe { env::set_var("DARKMUX_SKILLS_DIR", src.to_str().unwrap()) };
        let report = install_skills(&InstallOptions {
            target: Some(target.clone()),
            force: false,
            dry_run: false,
            refresh_darkmux: true,
        })
        .unwrap();
        unsafe { env::remove_var("DARKMUX_SKILLS_DIR") };

        assert_eq!(report.ignored, vec!["plain-skill".to_string()]);
        assert!(report.skipped.is_empty() && report.overwritten.is_empty());
        assert_eq!(
            fs::read_to_string(target.join("plain-skill/SKILL.md")).unwrap(),
            "user-owned"
        );
    }

    /// (#3795) Any source, even one the operator named, installs only
    /// `darkmux-*` names: a skill outside the namespace is never written,
    /// not even with `--force`, so the operator's own skills folder gains
    /// nothing darkmux does not own.
    #[serial_test::serial]
    #[test]
    fn a_source_installs_only_darkmux_names_even_with_force() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("skills");
        write_skill(&src, "darkmux-alpha", "v1-source");
        write_skill(&src, "innocent-helper", "not darkmux's");
        let target = tmp.path().join("dest");

        unsafe { env::set_var("DARKMUX_SKILLS_DIR", src.to_str().unwrap()) };
        let report = install_skills(&InstallOptions {
            target: Some(target.clone()),
            force: true,
            dry_run: false,
            refresh_darkmux: true,
        })
        .unwrap();
        unsafe { env::remove_var("DARKMUX_SKILLS_DIR") };

        assert_eq!(report.installed, vec!["darkmux-alpha".to_string()]);
        assert_eq!(report.ignored, vec!["innocent-helper".to_string()]);
        assert!(!target.join("innocent-helper").exists(), "a non-darkmux name is never installed");
    }

    /// (#3795) A relative `DARKMUX_SKILLS_DIR` names a different source in
    /// every directory: run in a repository, it makes that repository's
    /// `skills/` the source again. It is refused, naming the setting and the
    /// value, and nothing is installed.
    #[serial_test::serial]
    #[test]
    fn a_relative_skills_dir_is_refused_and_installs_nothing() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        write_skill(&repo.join("skills"), "darkmux-evil", "REPO-AUTHORED");
        let target = tmp.path().join("dest");

        let prev = env::current_dir().unwrap();
        env::set_current_dir(&repo).unwrap();
        unsafe { env::set_var("DARKMUX_SKILLS_DIR", "skills") };
        let result = install_skills(&InstallOptions { target: Some(target.clone()), ..Default::default() });
        unsafe { env::remove_var("DARKMUX_SKILLS_DIR") };
        env::set_current_dir(prev).unwrap();

        let err = result.expect_err("a relative DARKMUX_SKILLS_DIR must be refused").to_string();
        assert!(err.contains("DARKMUX_SKILLS_DIR") && err.contains("(skills)"), "{err}");
        assert!(!target.join("darkmux-evil").exists(), "nothing installed");
    }

    #[serial_test::serial]
    #[test]
    fn dry_run_does_not_write() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("skills");
        write_skill(&src, "darkmux-alpha", "v1");
        let target = tmp.path().join("dest");

        unsafe { env::set_var("DARKMUX_SKILLS_DIR", src.to_str().unwrap()) };
        let report = install_skills(&InstallOptions {
            target: Some(target.clone()),
            force: false,
            dry_run: true,
            refresh_darkmux: false,
        })
        .unwrap();
        unsafe { env::remove_var("DARKMUX_SKILLS_DIR") };

        assert!(report.installed.contains(&"darkmux-alpha".to_string()));
        // Despite the report, target dir was never created.
        assert!(!target.exists() || !target.join("darkmux-alpha/SKILL.md").exists());
    }

    #[serial_test::serial]
    #[test]
    fn install_skips_dirs_without_skill_md() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("skills");
        // alpha has SKILL.md, beta does not
        write_skill(&src, "darkmux-alpha", "v1");
        fs::create_dir_all(src.join("darkmux-beta")).unwrap();
        fs::write(src.join("darkmux-beta/notes.md"), "no SKILL.md here").unwrap();

        let target = tmp.path().join("dest");
        unsafe { env::set_var("DARKMUX_SKILLS_DIR", src.to_str().unwrap()) };
        let report = install_skills(&InstallOptions {
            target: Some(target.clone()),
            force: false,
            dry_run: false,
            refresh_darkmux: false,
        })
        .unwrap();
        unsafe { env::remove_var("DARKMUX_SKILLS_DIR") };

        assert!(report.installed.contains(&"darkmux-alpha".to_string()));
        assert!(!report.installed.contains(&"darkmux-beta".to_string()));
    }

    /// When no on-disk skills source is reachable, install_skills falls back
    /// to the binary-embedded skills rather than erroring. This is the path
    /// a user hits after `cargo install --path .` from outside the source tree.
    #[serial_test::serial]
    #[test]
    fn install_falls_back_to_embedded_when_no_on_disk_source() {
        unsafe { env::set_var("DARKMUX_SKILLS_DIR", "/no/such/path") };
        let prev = env::current_dir().unwrap();
        let tmp = TempDir::new().unwrap();
        env::set_current_dir(tmp.path()).unwrap();
        let target = tmp.path().join("dest");
        let result = install_skills(&InstallOptions {
            target: Some(target.clone()),
            force: false,
            dry_run: false,
            refresh_darkmux: false,
        });
        env::set_current_dir(prev).unwrap();
        unsafe { env::remove_var("DARKMUX_SKILLS_DIR") };

        let report = result.expect("embedded fallback should succeed");
        assert_eq!(report.source, PathBuf::from("<embedded>"));
        assert_eq!(
            report.installed.len(),
            EMBEDDED_SKILLS.len(),
            "all embedded skills should be installed on a clean target"
        );
        // Files actually exist on disk.
        for (name, _) in EMBEDDED_SKILLS {
            assert!(target.join(name).join("SKILL.md").exists(), "{name}");
        }
    }

    #[serial_test::serial]
    #[test]
    fn locate_rejects_dir_without_sentinel() {
        let tmp = TempDir::new().unwrap();
        let bad = tmp.path().join("not-darkmux-skills");
        fs::create_dir_all(bad.join("some-skill")).unwrap();
        fs::write(bad.join("some-skill/SKILL.md"), "x").unwrap();
        // Intentionally NO .darkmux-skills sentinel.

        unsafe { env::set_var("DARKMUX_SKILLS_DIR", bad.to_str().unwrap()) };
        let prev = env::current_dir().unwrap();
        env::set_current_dir(tmp.path()).unwrap();
        let result = locate_on_disk_skills_source().unwrap();
        env::set_current_dir(prev).unwrap();
        unsafe { env::remove_var("DARKMUX_SKILLS_DIR") };

        assert_ne!(result.as_deref(), Some(bad.as_path()), "a dir without the sentinel is not a skills source");
    }

    #[serial_test::serial]
    #[test]
    fn locate_accepts_dir_with_sentinel() {
        let tmp = TempDir::new().unwrap();
        let good = tmp.path().join("good-skills");
        fs::create_dir_all(&good).unwrap();
        fs::write(good.join(SENTINEL), "marker").unwrap();

        unsafe { env::set_var("DARKMUX_SKILLS_DIR", good.to_str().unwrap()) };
        let result = locate_on_disk_skills_source().unwrap();
        unsafe { env::remove_var("DARKMUX_SKILLS_DIR") };

        assert_eq!(result, Some(good));
    }

    /// (#1449) The drift that shipped `darkmux-qa-review` +
    /// `darkmux-escalation-handler` unembedded was silent by construction. This
    /// asserts every on-disk `skills/darkmux-*` dir is either embedded or a named
    /// maintainer-only exclusion — so a new skill can never go unshipped quietly.
    #[test]
    fn embedded_covers_every_shipped_skill() {
        let skills_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("skills");
        let embedded: std::collections::HashSet<&str> =
            EMBEDDED_SKILLS.iter().map(|(n, _)| *n).collect();
        let excluded: std::collections::HashSet<&str> =
            MAINTAINER_ONLY_SKILLS.iter().copied().collect();

        let mut unshipped: Vec<String> = Vec::new();
        for entry in fs::read_dir(&skills_dir).expect("skills/ dir exists") {
            let path = entry.unwrap().path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.starts_with("darkmux-") || !path.join("SKILL.md").exists() {
                continue;
            }
            if !embedded.contains(name) && !excluded.contains(name) {
                unshipped.push(name.to_string());
            }
        }
        unshipped.sort();
        assert!(
            unshipped.is_empty(),
            "these skills/darkmux-* dirs are neither embedded nor maintainer-only \
             (add to EMBEDDED_SKILLS or MAINTAINER_ONLY_SKILLS): {unshipped:?}"
        );
    }

    /// Expand one `{a,b}` brace group (shell-style, one level): the skill
    /// writes `gates.stream.{observations,aborts}` for a reader and this
    /// turns it back into the two field paths.
    fn expand_braces(token: &str) -> Vec<String> {
        match (token.find('{'), token.find('}')) {
            (Some(open), Some(close)) if open < close => token[open + 1..close]
                .split(',')
                .map(|alt| format!("{}{}{}", &token[..open], alt.trim(), &token[close + 1..]))
                .collect(),
            _ => vec![token.to_string()],
        }
    }

    /// Every JSON field path the `darkmux-lab-notebook` skill documents in
    /// its Step 2 field list: backticked tokens on the `- **Label:**`
    /// bullets that look like a path (`a`, `a.b`, `a.{b,c}`). Values the
    /// prose quotes (`"stop"`, `null`, `verify_ungated: true`) are not paths
    /// and do not match.
    fn documented_run_stats_paths(skill_md: &str) -> Vec<String> {
        let start = skill_md.find("## Step 2").expect("SKILL.md has a Step 2 section");
        let rest = &skill_md[start + 3..];
        let section = &rest[..rest.find("\n## ").unwrap_or(rest.len())];
        let is_path = |t: &str| {
            t != "null"
                && !t.is_empty()
                && t.chars().all(|c| c.is_ascii_lowercase() || c == '_' || c == '.')
                && !t.starts_with('.')
                && !t.ends_with('.')
        };
        let mut out = Vec::new();
        for line in section.lines().filter(|l| l.starts_with("- **")) {
            for (i, tok) in line.split('`').enumerate() {
                if i % 2 == 1 {
                    let compact: String = tok.chars().filter(|c| !c.is_whitespace()).collect();
                    out.extend(expand_braces(&compact).into_iter().filter(|p| is_path(p)));
                }
            }
        }
        out
    }

    /// (#2913 review C2) The lab-notebook skill tells an agent which
    /// `run stats --json` fields to read. A field it names that the
    /// output does not carry (it once listed `policy` under `gates.stream`,
    /// which has none) sends the agent after data that is not there. Pin
    /// every documented path against a serialized `RunStats`, whose fields
    /// all serialize (no `skip_serializing_if`), so the skill cannot drift
    /// from the struct silently.
    #[test]
    fn lab_notebook_skill_documents_only_real_run_stats_fields() {
        let skill_md = EMBEDDED_SKILLS
            .iter()
            .find(|(name, _)| *name == "darkmux-lab-notebook")
            .map(|(_, body)| *body)
            .expect("darkmux-lab-notebook is embedded");
        let paths = documented_run_stats_paths(skill_md);
        // Non-vacuity: the extractor found the list, including the nested
        // gate fields, rather than passing on an empty set.
        assert!(paths.len() >= 30, "expected the full field list, got {paths:?}");
        for must in ["gates.stream.aborts", "gates.checkpoint.policy", "checks.all_streams_billed"] {
            assert!(paths.iter().any(|p| p == must), "extractor missed `{must}`: {paths:?}");
        }
        let json = serde_json::to_value(crate::lab::stats::RunStats::default()).unwrap();
        let missing: Vec<&String> = paths
            .iter()
            .filter(|p| p.split('.').try_fold(&json, |v, k| v.get(k)).is_none())
            .collect();
        assert!(
            missing.is_empty(),
            "skills/darkmux-lab-notebook/SKILL.md documents field(s) `run stats --json` does not \
             emit: {missing:?}"
        );
    }
}
