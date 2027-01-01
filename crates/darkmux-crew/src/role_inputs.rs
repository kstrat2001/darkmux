//! (#3363) The one role resolution every dispatch path makes, and what it records. A lab run's role comes
//! only from pinned inputs read once; the home folder is never read.

use anyhow::{anyhow, bail, Context, Result};
use darkmux_flow::payload::{DispatchRoleInputs, DispatchStartPayload, PromptAdditions, RoleInputSource};
use darkmux_flow::sha256_hex;
use std::path::Path;

use crate::dispatch::{DispatchOpts, LabInputs};
use crate::types::Role;

#[derive(Debug, Clone)]
struct LabRole {
    source: RoleInputSource,
    json: String,
    md: String,
}

/// (#3363) An eval's role, read once before the run starts.
#[derive(Debug, Clone)]
pub struct EvalRole {
    role: Role,
    json: String,
    md: String,
    source: RoleInputSource,
}

impl PartialEq for EvalRole {
    fn eq(&self, other: &Self) -> bool {
        (&self.json, &self.md, self.source) == (&other.json, &other.md, other.source)
    }
}

impl EvalRole {
    pub(crate) fn source(&self) -> RoleInputSource {
        self.source
    }

    pub(crate) fn files(&self, eval_dir: &str) -> Vec<(String, String)> {
        let hashes = [sha256_hex(self.json.as_bytes()), sha256_hex(self.md.as_bytes())];
        role_file_paths(self.source, eval_dir, &self.role.id).into_iter().flatten().zip(hashes).collect()
    }
}

/// `<id>.json`, then `<id>.md`, in the fixture. `None` when the role came from no eval file. Why: #3775.
pub fn role_file_paths(source: RoleInputSource, eval_dir: &str, role_id: &str) -> Option<[String; 2]> {
    let dir = match source {
        RoleInputSource::Eval => format!("{eval_dir}/roles"),
        RoleInputSource::LegacyRoot => "roles".to_string(),
        RoleInputSource::Builtin | RoleInputSource::Project | RoleInputSource::Unknown => return None,
    };
    Some(["json", "md"].map(|ext| format!("{dir}/{role_id}.{ext}")))
}

/// (#3363) The eval's fixture schema decides the layout, not darkmux's version, so every older eval keeps running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoleLayout {
    /// Fixture schema 1.2 or newer: only `<eval_dir>/roles/<id>.json` and `.md`; a missing file refuses the run.
    Eval { eval_dir: String },
    /// Below 1.2, or none: the fixture root's `roles/` when present, else darkmux's compiled-in role.
    Legacy { eval_dir: Option<String> },
}

/// Whatever the layout, the home folder's `roles/` is never read (#3363).
pub(crate) fn read_fixture_role(fixture_dir: &Path, layout: &RoleLayout, role_id: &str) -> Result<LabInputs> {
    let eval = |role| Ok(LabInputs::Eval(Box::new(role)));
    match layout {
        RoleLayout::Eval { eval_dir } => {
            eval(load_role_files(fixture_dir, &[eval_dir, "roles"], role_id, RoleInputSource::Eval)?)
        }
        RoleLayout::Legacy { eval_dir } => {
            if let Some(dir) = eval_dir.as_deref().filter(|d| carries_role(fixture_dir, &[d, "roles"], role_id)) {
                bail!(
                    "{} carries {dir}/roles/{role_id}.json or .md, but its .fixture.json declares a fixture schema \
                     below 1.2, or none, so a lab run would never read them. Declare `\"schema_version\": \"1.2\"`: \
                     the eval then owns its roles in {dir}/roles/",
                    fixture_dir.display()
                );
            }
            // A linked root `roles/` is refused even when its target lacks the role. Why: #3363.
            let linked = has_entry(fixture_dir, "roles") && is_symlink(&fixture_dir.join("roles"));
            if linked || carries_role(fixture_dir, &["roles"], role_id) {
                return eval(load_role_files(fixture_dir, &["roles"], role_id, RoleInputSource::LegacyRoot)?);
            }
            builtin_role_text(role_id).map(|_| LabInputs::Builtin).ok_or_else(|| {
                anyhow!(
                    "role `{role_id}` is not in the eval (roles/{role_id}.json and roles/{role_id}.md at {}) and is \
                     not one of darkmux's built-in roles. The eval declares a fixture schema below 1.2, or none, so a \
                     lab run takes its role from the fixture root's roles/ when there, else from darkmux's compiled-in \
                     roles; never from the home folder's roles/. To measure this role, add it to the eval: \
                     {}roles/{role_id}.json and .md, with `\"schema_version\": \"1.2\"`.",
                    fixture_dir.display(),
                    eval_dir.as_deref().map(|d| format!("{d}/")).unwrap_or_else(|| "<eval_dir>/".into())
                )
            })
        }
    }
}

/// By exact names: a link counts, and is then refused by the read.
fn carries_role(base: &Path, dirs: &[&str], role_id: &str) -> bool {
    ["json", "md"].iter().any(|ext| exact_path(base, dirs, &format!("{role_id}.{ext}")))
}

/// Matches directory entries by name, so a case-folding filesystem (macOS) resolves an eval like every
/// other OS.
fn exact_path(base: &Path, dirs: &[&str], file: &str) -> bool {
    let mut here = base.to_path_buf();
    dirs.iter().chain([&file]).all(|name| {
        let found = has_entry(&here, name);
        here.push(name);
        found
    })
}

fn has_entry(dir: &Path, name: &str) -> bool {
    std::fs::read_dir(dir).is_ok_and(|entries| entries.flatten().any(|e| e.file_name() == name))
}

/// The fixture checkout may hold links, and one could deliver a role from anywhere.
fn refuse_symlink(path: &Path, what: &str) -> Result<()> {
    if is_symlink(path) {
        bail!(
            "the eval's `{}` is a symlink; a lab run takes its role from the eval itself, and a link could \
             deliver a role from anywhere. Make it a real {what}",
            path.display()
        );
    }
    Ok(())
}

/// A lab role carries the bytes it was loaded from; a non-lab role's prompt is read at assembly.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedRole {
    pub(crate) role: Role,
    lab: Option<LabRole>,
    project: Option<crate::project_roles::ProjectRole>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PromptProvenance {
    pub(crate) additions: PromptAdditions,
    pub(crate) role: Option<DispatchRoleInputs>,
}

/// `Ok(None)` when a non-lab dispatch names a role nobody defines; a lab role that cannot load from its
/// pinned inputs is refused.
pub(crate) fn resolve_role(opts: &DispatchOpts) -> Result<Option<ResolvedRole>> {
    if let Some(commit) = &opts.project_role_commit {
        let project = read_project_role(opts, commit)?;
        return Ok(Some(ResolvedRole { role: project.role.clone(), lab: None, project: Some(project) }));
    }
    if let Some(inputs) = &opts.lab_inputs {
        let (role, lab) = load_lab_role(inputs, &opts.role_id)?;
        return Ok(Some(ResolvedRole { role, lab: Some(lab), project: None }));
    }
    let roles = crate::loader::load_roles().context("loading crew roles for internal dispatch")?;
    Ok(roles.into_iter().find(|r| r.id == opts.role_id).map(|role| ResolvedRole { role, lab: None, project: None }))
}

/// A lab run never runs one; a project role is read from its project's repository, never from a fresh tempdir.
fn read_project_role(opts: &DispatchOpts, commit: &str) -> Result<crate::project_roles::ProjectRole> {
    if opts.lab_inputs.is_some() {
        bail!("a lab run takes its role from its eval, never from a project");
    }
    let Some(workdir) = &opts.workdir else {
        bail!("project role `{}` needs the project it belongs to as --workdir", opts.role_id);
    };
    crate::project_roles::load(workdir, commit, &opts.role_id)
}

/// The lab calls it before any model loads.
pub(crate) fn check_lab_role(inputs: &LabInputs, role_id: &str) -> Result<()> {
    lab_role(inputs, role_id).map(|_| ())
}

pub(crate) fn lab_role(inputs: &LabInputs, role_id: &str) -> Result<Role> {
    load_lab_role(inputs, role_id).map(|(role, _)| role)
}

fn load_lab_role(inputs: &LabInputs, role_id: &str) -> Result<(Role, LabRole)> {
    match inputs {
        LabInputs::Eval(eval) => {
            if eval.role.id != role_id {
                bail!(
                    "the lab run loaded role `{}` from the eval, but this dispatch runs `{role_id}`",
                    eval.role.id
                );
            }
            let lab = LabRole { source: eval.source, json: eval.json.clone(), md: eval.md.clone() };
            Ok((eval.role.clone(), lab))
        }
        LabInputs::Builtin => load_builtin_role(role_id),
    }
}

/// Read once, before the run. Missing (by exact names), a symlink, past the size cap, an unknown key or
/// another id refuses it.
fn load_role_files(base: &Path, dirs: &[&str], role_id: &str, source: RoleInputSource) -> Result<EvalRole> {
    let mut roles_dir = base.to_path_buf();
    for dir in dirs {
        roles_dir.push(dir);
        refuse_symlink(&roles_dir, "folder")?;
    }
    let read = |file: String| {
        let path = roles_dir.join(&file);
        let found = exact_path(base, dirs, &file);
        read_eval_role_file(&path, found, role_id, source).map(|text| (path, text))
    };
    let (json_path, json) = read(format!("{role_id}.json"))?;
    let (md_path, md) = read(format!("{role_id}.md"))?;
    use darkmux_types::user_files::{check_text, UserFileKind};
    if let Some(problem) = check_text::<Role>(UserFileKind::Role, &json_path, &json, &crate::user_files::role_retired) {
        bail!("{problem}");
    }
    let mut role: Role =
        serde_json::from_str(&json).with_context(|| format!("parsing JSON at {}", json_path.display()))?;
    if role.id != role_id {
        bail!(
            "role manifest {} declares id `{}`, but the workload runs `{role_id}`: an eval's role file is named for its id",
            json_path.display(),
            role.id
        );
    }
    crate::loader::validate_role_family(&role, crate::loader::RoleSource::Eval)
        .with_context(|| format!("role manifest {}", json_path.display()))?;
    role.prompt_path = Some(md_path);
    Ok(EvalRole { role, json, md, source })
}

fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

/// A missing file has no fallback, and a symlink is refused: one pointing at the home folder would deliver
/// its bytes. Why: #3363.
fn read_eval_role_file(path: &Path, found: bool, role_id: &str, source: RoleInputSource) -> Result<String> {
    let cap = darkmux_types::user_files::MAX_USER_FILE_BYTES;
    if !found {
        return Err(missing_role_file(path, role_id, source));
    }
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(missing_role_file(path, role_id, source)),
        Ok(meta) if meta.file_type().is_symlink() => bail!(
            "the eval's `{}` is a symlink; a lab run takes its role from the eval itself, and a link could \
             deliver a role from anywhere. Make it a real file",
            path.display()
        ),
        Ok(meta) if meta.len() > cap => {
            bail!("{} is {} bytes, past the {cap}-byte cap for a role file", path.display(), meta.len())
        }
        _ => std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display())),
    }
}

fn missing_role_file(path: &Path, role_id: &str, source: RoleInputSource) -> anyhow::Error {
    if source == RoleInputSource::Eval {
        return anyhow!(
            "{} is missing: the eval declares fixture schema 1.2 or newer, under which the eval must carry \
             its roles (<eval_dir>/roles/{role_id}.json and .md). darkmux's built-in role, a roles/ folder at the \
             fixture root and the home folder's roles/ are never used instead.",
            path.display()
        );
    }
    anyhow!(
        "{} is missing: the eval carries roles/{role_id}.* at its root, so both roles/{role_id}.json and \
         roles/{role_id}.md must be there. darkmux's built-in role and the home folder's roles/ are never \
         used in place of one.",
        path.display()
    )
}

fn builtin_role_text(role_id: &str) -> Option<(&'static str, &'static str)> {
    let builtin = |table: &[(&str, &'static str)]| table.iter().find(|(id, _)| *id == role_id).map(|(_, text)| *text);
    Some((builtin(crate::loader::BUILTIN_ROLES)?, builtin(crate::loader::BUILTIN_ROLE_PROMPTS)?))
}

fn load_builtin_role(role_id: &str) -> Result<(Role, LabRole)> {
    let Some((json, md)) = builtin_role_text(role_id) else {
        bail!(
            "role `{role_id}` is not one of darkmux's built-in roles. A lab workload bound to no fixture runs on \
             darkmux's compiled-in roles only, never the home folder's roles/; to measure another role, put \
             <eval_dir>/roles/{role_id}.json and .md in an eval at fixture schema 1.2 and bind the workload to it \
             (requires_fixture)."
        );
    };
    let role: Role = serde_json::from_str(json).with_context(|| format!("builtin role `{role_id}` failed to parse"))?;
    Ok((role, LabRole { source: RoleInputSource::Builtin, json: json.to_string(), md: md.to_string() }))
}

impl ResolvedRole {
    fn is_lab(&self) -> bool {
        self.lab.is_some()
    }

    /// `requires` ends the missing-prompt refusal in each path's own words.
    pub(crate) fn role_and_preamble(&self, requires: &str) -> Result<(String, PromptProvenance)> {
        let role = &self.role;
        let role_prompt = match (&self.lab, &self.project) {
            (Some(lab), _) => Some(lab.md.clone()),
            (None, Some(project)) => Some(project.md.clone()),
            (None, None) => crate::loader::load_role_prompt_for(role),
        }
        .ok_or_else(|| {
            anyhow!(
                "role '{}' has no readable .md system prompt (checked prompt_path={:?}, the \
                 conventional roles dir, and the embedded table){requires}",
                role.id,
                role.prompt_path
            )
        })?;
        let mut prov = self.provenance();
        if !role.is_specialist() {
            return Ok((role_prompt, prov));
        }
        let (preamble, overridden) = match self.is_lab() {
            true => (crate::loader::AUTONOMOUS_DISPATCH_PREAMBLE.to_string(), false),
            false => crate::loader::resolve_autonomous_dispatch_preamble(),
        };
        prov.additions.preamble_override = overridden;
        if let Some(r) = prov.role.as_mut() {
            r.preamble_sha256 = Some(sha256_hex(preamble.as_bytes()));
        }
        Ok((format!("{}\n\n{}", preamble.trim_end(), role_prompt), prov))
    }

    fn provenance(&self) -> PromptProvenance {
        if let Some(project) = &self.project {
            return PromptProvenance {
                additions: PromptAdditions::default(),
                role: Some(DispatchRoleInputs {
                    id: self.role.id.clone(),
                    source: RoleInputSource::Project,
                    json_sha256: sha256_hex(project.json.as_bytes()),
                    md_sha256: sha256_hex(project.md.as_bytes()),
                    preamble_sha256: None,
                    project: Some(project.project.clone()),
                    commit: Some(project.commit.clone()),
                }),
            };
        }
        match &self.lab {
            Some(lab) => PromptProvenance {
                additions: PromptAdditions::default(),
                role: Some(DispatchRoleInputs {
                    id: self.role.id.clone(),
                    source: lab.source,
                    json_sha256: sha256_hex(lab.json.as_bytes()),
                    md_sha256: sha256_hex(lab.md.as_bytes()),
                    preamble_sha256: None,
                    project: None,
                    commit: None,
                }),
            },
            None => PromptProvenance {
                additions: PromptAdditions {
                    role_override: self.role.prompt_path.is_some()
                        || crate::loader::user_role_manifest_path(&self.role.id).is_some(),
                    ..PromptAdditions::default()
                },
                role: None,
            },
        }
    }

    pub(crate) fn with_identity(&self, prompt: String, allowed: bool, prov: &mut PromptProvenance) -> String {
        if self.is_lab() || !allowed {
            return prompt;
        }
        let out = crate::dispatch::augment_prompt_with_identity(&prompt);
        prov.additions.identity = out.len() != prompt.len();
        out
    }

    pub(crate) fn with_workspace_notes(
        &self,
        prompt: String,
        workdir: Option<&Path>,
        found: (&[darkmux_types::workdir::SplitGitdir], darkmux_sandbox::BackendKind),
        prov: &mut PromptProvenance,
    ) -> String {
        if self.is_lab() {
            return prompt;
        }
        let before = prompt.len();
        let (found, kind) = found;
        let out = crate::dispatch_internal::with_workspace_notes(prompt, workdir, found, kind);
        prov.additions.workspace_notes = out.len() != before;
        out
    }
}

pub(crate) fn stamp_prompt_inputs(payload: &mut DispatchStartPayload, system_prompt: &str, prov: &PromptProvenance) {
    payload.system_sha256 = Some(sha256_hex(system_prompt.as_bytes()));
    payload.prompt_additions = Some(prov.additions);
    payload.role = prov.role.clone();
}
