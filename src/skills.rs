//! The working directory is never a source, and only `darkmux-*` names install: the target is the global
//! skills folder every later agent session loads as instructions. Why: #3795.

use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};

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
    // Shipped, not maintainer-only: it runs on the operator's own stores, and `review`'s create-mods phase waits on it. Why: #2310.
    (
        "darkmux-mod-create",
        include_str!("../skills/darkmux-mod-create/SKILL.md"),
    ),
    (
        "darkmux-lab-notebook",
        include_str!("../skills/darkmux-lab-notebook/SKILL.md"),
    ),
];

/// Maintainer skills operate on the darkmux source tree, so they are not shipped. Named, so
/// `embedded_covers_every_shipped_skill` catches a skill left out. Why: #1449.
#[cfg(test)]
pub const MAINTAINER_ONLY_SKILLS: &[&str] = &["darkmux-point-release"];

/// The doctor crate cannot depend on this binary crate, so its freshness check takes this as input. Why: #1426.
pub fn embedded_skills() -> &'static [(&'static str, &'static str)] {
    EMBEDDED_SKILLS
}

pub fn install_target_dirs() -> Result<Vec<PathBuf>> {
    default_skills_targets()
}

#[derive(Debug, Default)]
pub struct InstallOptions {
    pub target: Option<PathBuf>,
    pub force: bool,
    pub dry_run: bool,
    /// Lets `darkmux init` refresh bundled skills after an upgrade; only ever `darkmux-*` names. Why: #1426.
    pub refresh_darkmux: bool,
}

#[derive(Debug, Default)]
pub struct InstallReport {
    pub source: PathBuf,
    pub targets: Vec<PathBuf>,
    pub installed: Vec<String>,
    pub skipped: Vec<String>,
    pub overwritten: Vec<String>,
    /// Unknown provenance is protected like a modified copy; `--force` moves a name to `force_overwrote_modified`. Why: #1927.
    pub protected: Vec<String>,
    pub force_overwrote_modified: Vec<String>,
    /// Never installed, even with `--force`. Why: #3795.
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

fn merge_unique(into: &mut Vec<String>, from: Vec<String>) {
    for s in from {
        if !into.contains(&s) {
            into.push(s);
        }
    }
}

/// The name and `blake3:` prefix state the algorithm: a 64-hex digest in a `.sha256` file would fail `shasum`.
/// No stamp, or one that no longer matches, is unknown-or-modified: only `--force` overwrites it. Why: #1927.
const PROVENANCE_FILE: &str = ".darkmux-installed.blake3";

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

/// Content identical to what would be written is never modified: nothing is lost by rewriting it. Why: #1927.
fn is_locally_modified(skill_dir: &Path, installed_content: &str, bundled_content: &str) -> bool {
    if installed_content == bundled_content {
        return false;
    }
    match read_provenance_hash(skill_dir) {
        Some(stored) => stored != content_hash(installed_content),
        None => true,
    }
}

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

struct DiskSkills {
    installable: Vec<(String, String)>,
    ignored: Vec<String>,
}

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

fn skill_dir_name(path: &Path) -> Option<String> {
    if !path.is_dir() || !path.join("SKILL.md").exists() {
        return None;
    }
    path.file_name().and_then(|n| n.to_str()).filter(|n| !n.is_empty()).map(str::to_string)
}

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

fn write_installed_skill(dst_skill_dir: &Path, name: &str, body: &str) -> Result<()> {
    fs::create_dir_all(dst_skill_dir).with_context(|| format!("creating {}", dst_skill_dir.display()))?;
    let dst_skill_md = dst_skill_dir.join("SKILL.md");
    fs::write(&dst_skill_md, body).with_context(|| format!("writing {}", dst_skill_md.display()))?;
    if name.starts_with(DARKMUX_PREFIX) {
        write_provenance_hash(dst_skill_dir, body)?;
    }
    Ok(())
}

const SENTINEL: &str = ".darkmux-skills";

/// The working directory is not a candidate: any repository can ship the sentinel. A relative override is
/// refused, since it would name the working directory again. Why: #3795.
fn locate_on_disk_skills_source() -> Result<Option<PathBuf>> {
    if let Some(problem) = darkmux_types::config_access::relative_skills_dir_problem() {
        anyhow::bail!(problem);
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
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

    /// Why: #1426, #1927.
    #[serial_test::serial]
    #[test]
    fn refresh_darkmux_overwrites_unmodified_darkmux_skill_without_force() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("skills");
        write_skill(&src, "darkmux-alpha", "v1-source");
        let target = tmp.path().join("dest");

        unsafe { env::set_var("DARKMUX_SKILLS_DIR", src.to_str().unwrap()) };
        install_skills(&InstallOptions {
            target: Some(target.clone()),
            force: false,
            dry_run: false,
            refresh_darkmux: false,
        })
        .unwrap();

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

    /// Why: #1927.
    #[serial_test::serial]
    #[test]
    fn refresh_darkmux_protects_operator_edit_but_force_overwrites_it() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("skills");
        write_skill(&src, "darkmux-alpha", "v1-source");
        let target = tmp.path().join("dest");

        unsafe { env::set_var("DARKMUX_SKILLS_DIR", src.to_str().unwrap()) };
        install_skills(&InstallOptions {
            target: Some(target.clone()),
            force: false,
            dry_run: false,
            refresh_darkmux: false,
        })
        .unwrap();

        fs::write(target.join("darkmux-alpha/SKILL.md"), "operator-customized").unwrap();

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

    /// Why: #1927.
    #[serial_test::serial]
    #[test]
    fn refresh_darkmux_protects_skill_with_no_recorded_provenance() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("skills");
        write_skill(&src, "darkmux-alpha", "v2-source");
        let target = tmp.path().join("dest");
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

    /// Why: #1927.
    #[serial_test::serial]
    #[test]
    fn embedded_install_protects_operator_edit_and_refreshes_a_darkmux_written_copy() {
        unsafe { env::set_var("DARKMUX_SKILLS_DIR", "/no/such/path") };
        let prev = env::current_dir().unwrap();
        let tmp = TempDir::new().unwrap();
        env::set_current_dir(tmp.path()).unwrap();
        let target = tmp.path().join("dest");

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

        fs::write(target.join(edited).join("SKILL.md"), "operator-customized").unwrap();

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

    /// Why: #1927, #3795.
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

    /// Why: #1927.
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

    /// Why: #1927.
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

    /// Why: #1426, #3795.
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

    /// Why: #3795.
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

    /// Why: #3795.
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
        assert!(!target.exists() || !target.join("darkmux-alpha/SKILL.md").exists());
    }

    #[serial_test::serial]
    #[test]
    fn install_skips_dirs_without_skill_md() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("skills");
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

    /// Why: #1449.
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

    fn expand_braces(token: &str) -> Vec<String> {
        match (token.find('{'), token.find('}')) {
            (Some(open), Some(close)) if open < close => token[open + 1..close]
                .split(',')
                .map(|alt| format!("{}{}{}", &token[..open], alt.trim(), &token[close + 1..]))
                .collect(),
            _ => vec![token.to_string()],
        }
    }

    /// Backticked path tokens on the field list's bullets; quoted values do not match.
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

    /// Why: #2913.
    #[test]
    fn lab_notebook_skill_documents_only_real_run_stats_fields() {
        let skill_md = EMBEDDED_SKILLS
            .iter()
            .find(|(name, _)| *name == "darkmux-lab-notebook")
            .map(|(_, body)| *body)
            .expect("darkmux-lab-notebook is embedded");
        let paths = documented_run_stats_paths(skill_md);
        // Non-vacuity: the extractor found the list rather than passing on an empty set.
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
