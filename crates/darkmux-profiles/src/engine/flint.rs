//! rec's Flint, the second engine darkmux starts servers for: #3453, on Tensorfold's shape (#3448).
//! A server rec started is dispatched to as an external engine (#3574); paths from rec 0.1.0 only.

use super::server::ServerSpec;
use crate::gestalt_host::lms_host::{run_bounded, StdoutMode};
use anyhow::{bail, Context, Result};
use darkmux_gestalt::Deadline;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub const PROBE_BOUND: Duration = Duration::from_secs(5);

/// rec's install layout is its own and undocumented, so only this release is read.
pub const VERIFIED_RELEASE: &str = "0.1.0";

pub const ENGINE: &str = "flint";

/// rec has no `--name`: a server is darkmux's by its record, not its name: #3453.
pub const SERVED_NAME: &str = "flint";

pub fn parse_version(text: &str) -> Result<String> {
    let line = text.lines().next().unwrap_or_default().trim();
    match line.split_once(' ') {
        Some(("rec", v)) if !v.trim().is_empty() && !v.contains(' ') => Ok(v.trim().to_string()),
        _ => bail!("`rec --version` printed {line:?}, not `rec <version>`"),
    }
}

/// `ready: true`, or an `endpoint` something listens on (still loading); a server that has not
/// bound its port yet reads as free, an accepted window: #3453.
pub fn parse_status(stdout: &str, listening: &dyn Fn(u16) -> bool) -> Option<OwnServer> {
    let doc: serde_json::Value = serde_json::from_str(stdout.trim()).ok()?;
    let obj = doc.as_object()?;
    let endpoint = obj.get("endpoint").and_then(|e| e.as_str());
    let ready = obj.get("ready").and_then(|r| r.as_bool()) == Some(true);
    let bound = endpoint.and_then(endpoint_port).is_some_and(listening);
    (ready || bound).then(|| OwnServer {
        address: endpoint.unwrap_or("an endpoint it did not name").to_string(),
        endpoint: endpoint.map(str::to_string),
        ready,
        revision: obj.get("revision").and_then(|r| r.as_str()).map(str::to_string),
        context: obj.get("context").and_then(|c| c.as_u64()),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnServer {
    pub address: String,
    pub endpoint: Option<String>,
    pub ready: bool,
    pub revision: Option<String>,
    pub context: Option<u64>,
}

/// The one decision a dispatch, a listing and doctor read, so they never disagree: #3574.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnServerUse {
    Free,
    /// darkmux never stops, restarts, loads into, evicts or budgets it: #3574.
    Reuse { chat_url: String },
    Refuse { address: String, why: String, remedy: Remedy },
}

/// Why: #3574.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Remedy {
    StopRec,
    WaitReady,
    DispatchAgain,
}

/// Why: #3574 ("No blind runs" needs every run's knobs on record).
pub const LAB_NEVER_REUSES: &str = "a lab run never uses a server darkmux did not start: rec's other launch flags are \
     not in `rec status`, so the run's knob snapshot could not describe what it measured";

impl OwnServerUse {
    /// Why: #3574.
    pub fn for_lab(self) -> Self {
        match self {
            OwnServerUse::Reuse { chat_url } => OwnServerUse::Refuse {
                address: chat_url,
                why: LAB_NEVER_REUSES.to_string(),
                remedy: Remedy::StopRec,
            },
            other => other,
        }
    }
}

pub fn own_server_use(
    own: Option<&OwnServer>,
    model: &darkmux_types::ProfileModel,
    darkmuxs: Option<&darkmux_types::engine_record::EngineRecord>,
) -> OwnServerUse {
    let Some(own) = own.filter(|o| !own_server_is_darkmuxs(&o.address, darkmuxs)) else { return OwnServerUse::Free };
    match own.serves(model) {
        Ok(chat_url) => OwnServerUse::Reuse { chat_url },
        Err((why, remedy)) => OwnServerUse::Refuse { address: own.address.clone(), why, remedy },
    }
}

impl OwnServer {
    /// Loopback, the revision, at least `n_ctx`, no unconfirmable `engine_args`, and ready; a server
    /// matching in all but ready is waited for, not stopped: #3574.
    fn serves(&self, model: &darkmux_types::ProfileModel) -> Result<String, (String, Remedy)> {
        let endpoint = self.local_endpoint().map_err(|why| (why, Remedy::StopRec))?;
        if let Some(why) = self.mismatch(model) {
            return Err((why, Remedy::StopRec));
        }
        if !self.ready {
            return Err(("it is still starting (`rec status` says `\"ready\": false`)".into(), Remedy::WaitReady));
        }
        Ok(darkmux_types::endpoint::lmstudio_chat_url(endpoint))
    }

    fn local_endpoint(&self) -> Result<&str, String> {
        let endpoint = self.endpoint.as_deref().ok_or("`rec status` names no endpoint")?;
        if !darkmux_types::endpoint::url_names_this_machine(endpoint) {
            return Err(format!("its endpoint {endpoint} is not this machine's loopback"));
        }
        Ok(endpoint)
    }

    fn mismatch(&self, model: &darkmux_types::ProfileModel) -> Option<String> {
        let Some(revision) = self.revision.as_deref() else {
            return Some("`rec status` names no revision".into());
        };
        if revision != model.id {
            return Some(format!("it serves `{revision}`, not `{}`", model.id));
        }
        // Contract 1: the model's flags are part of what the profile means, and `rec status` shows none.
        if !model.engine_args.is_empty() {
            return Some(format!(
                "the profile model's `engine_args` ({}) are flags `rec status` does not show, so darkmux cannot \
                 confirm rec's server runs with them",
                model.engine_args.join(" ")
            ));
        }
        self.context_mismatch(model)
    }

    fn context_mismatch(&self, model: &darkmux_types::ProfileModel) -> Option<String> {
        let Some(n_ctx) = model.n_ctx else { return Some("the profile model declares no `n_ctx`".into()) };
        match self.context {
            None => Some("`rec status` names no context".into()),
            Some(context) if context < u64::from(n_ctx) => {
                Some(format!("its context is {context}, below the profile model's `n_ctx` of {n_ctx}"))
            }
            Some(_) => None,
        }
    }
}

/// A name or a port alone proves nothing: #3453.
pub fn own_server_is_darkmuxs(address: &str, darkmuxs: Option<&darkmux_types::engine_record::EngineRecord>) -> bool {
    darkmuxs.is_some_and(|r| endpoint_port(address) == Some(r.port) && super::server::listens(r))
}

pub fn own_server_refusal(address: &str, why: &str, remedy: Remedy) -> String {
    match remedy {
        Remedy::StopRec => format!(
            "rec's own server is up or starting (at {address}), and this dispatch cannot use it: {why}. rec runs one \
             server per machine, and darkmux never stops or takes over a server it did not start. Run `rec stop`, \
             then dispatch again"
        ),
        Remedy::WaitReady => format!(
            "rec's own server (at {address}) serves this model as the profile declares it, but {why}. Wait until \
             `rec status` says it is ready, then dispatch again"
        ),
        Remedy::DispatchAgain => format!("rec's own server (at {address}) {why}. Dispatch again to use it"),
    }
}

pub fn endpoint_port(address: &str) -> Option<u16> {
    let rest = address.split_once("://").map_or(address, |(_, r)| r);
    let authority = rest.split('/').next()?;
    authority.rsplit_once(':')?.1.parse().ok()
}

/// `None` when any part cannot be measured. Links are followed: #3731.
pub fn weights_bytes(model_dir: &Path) -> Option<u64> {
    let total: u64 = std::fs::read_dir(model_dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|path| path.extension().is_some_and(|x| x == "safetensors"))
        .map(|path| std::fs::metadata(path).ok().map(|m| m.len()))
        .sum::<Option<u64>>()?;
    (total > 0).then_some(total)
}

/// Why 2 GB, measured on rec 0.1.0 (22 GB ready, 24 GB at 12k and 48k, 28 GB at 144k): #3541.
pub const START_MARGIN_BYTES: u64 = 2_000_000_000;

/// Why 42 KB: the 6 GB between ready and a 144,007-token prompt: #3541.
pub const KV_BYTES_PER_CONTEXT_TOKEN: u64 = 42_000;

/// Priced at the cache its whole context can grow to, though Flint commits it lazily: #3541.
pub fn conservative_commitment(weights_bytes: u64, n_ctx: u32) -> u64 {
    weights_bytes.saturating_add(START_MARGIN_BYTES).saturating_add(KV_BYTES_PER_CONTEXT_TOKEN.saturating_mul(u64::from(n_ctx)))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rec {
    bin: String,
    data: Option<PathBuf>,
}

/// Never the full path, which may leave the machine in a doctor row.
const DATA_DIR: &str = "rec's data directory ($XDG_DATA_HOME/rec, else ~/.local/share/rec)";

impl Rec {
    pub fn installed() -> Self {
        let data = darkmux_platform::current().xdg_data_home().map(|d| d.join("rec"));
        Self::at(darkmux_types::config_access::flint_bin(), data)
    }

    pub fn at(bin: impl Into<String>, data: Option<PathBuf>) -> Self {
        Self { bin: bin.into(), data }
    }

    pub fn label(&self) -> &str {
        self.bin.rsplit('/').next().unwrap_or(&self.bin)
    }

    fn call(&self, args: &[&str]) -> Result<crate::gestalt_host::lms_host::BoundedRun> {
        let mut cmd = Command::new(&self.bin);
        cmd.args(args);
        let shown = format!("`{} {}`", self.label(), args.join(" "));
        run_bounded(cmd, "rec probe", Deadline(PROBE_BOUND), StdoutMode::Capture)
            .map_err(|e| anyhow::anyhow!("{shown} failed: {}", e.to_string().replace(&self.bin, self.label())))
    }

    pub fn version(&self) -> Result<String> {
        let run = self.call(&["--version"])?;
        if !run.status.success() {
            bail!("`{} --version` exited with {}", self.label(), run.status);
        }
        parse_version(&run.stdout)
    }

    pub fn verified_version(&self) -> Result<String> {
        let v = self.version()?;
        if v != VERIFIED_RELEASE {
            bail!(
                "rec {v} is installed; this darkmux supports rec {VERIFIED_RELEASE}, the release whose install layout it \
                 was verified against. Install rec {VERIFIED_RELEASE}, or a darkmux that supports rec {v}"
            );
        }
        Ok(v)
    }

    /// A non-zero exit is no server; an error only when `rec status` could not run.
    pub fn own_server(&self) -> Result<Option<OwnServer>> {
        let run = self.call(&["status"])?;
        let host = darkmux_platform::current();
        // A host that cannot say who listens counts as someone listening: #3453.
        let listening = |port: u16| host.tcp_listeners(port).is_none_or(|pids| !pids.is_empty());
        Ok(if run.status.success() { parse_status(&run.stdout, &listening) } else { None })
    }

    /// Never logged, printed or put in an error: a failure names the command and exit only: #3574.
    pub fn auth_token(&self) -> Result<String> {
        let run = self.call(&["auth", "token"])?;
        let key = run.stdout.trim();
        if !run.status.success() || key.is_empty() {
            bail!("`{} auth token` printed no key (exit {})", self.label(), run.status);
        }
        Ok(key.to_string())
    }

    fn data(&self) -> Result<&Path> {
        self.data.as_deref().with_context(|| format!("this machine has no home directory for {DATA_DIR}"))
    }

    pub fn runtime(&self) -> Result<PathBuf> {
        let runtimes = self.data()?.join("runtimes");
        let found: Vec<PathBuf> = subdirs(&runtimes).into_iter().map(|d| d.join("rec-mlx")).filter(|p| p.is_file()).collect();
        match found.as_slice() {
            [one] => Ok(one.clone()),
            [] => bail!("{DATA_DIR} holds no runtime (`runtimes/<sha256>/rec-mlx`); run `rec pull` to install one"),
            many => bail!(
                "{DATA_DIR} holds {} runtimes ({}), and darkmux runs one only when there is exactly one; remove the \
                 ones rec no longer uses, or reinstall with `rec pull`",
                many.len(),
                many.iter().map(|p| short(p, &runtimes)).collect::<Vec<_>>().join(", ")
            ),
        }
    }

    pub fn model_dir(&self, revision: &str) -> Result<PathBuf> {
        if !is_revision_name(revision) {
            bail!(
                "the profile model's `id` `{}` is not a rec revision (a manifest name such as `flint-int4`)",
                darkmux_types::user_files::escape_text(revision)
            );
        }
        let models = self.data()?.join("models");
        let dirs = subdirs(&models);
        let manifest = format!("{revision}.json");
        let found: Vec<&PathBuf> = dirs.iter().filter(|d| d.join(&manifest).is_file()).collect();
        match found.as_slice() {
            [one] => Ok((*one).clone()),
            [] => {
                let have: Vec<String> = dirs.iter().flat_map(|d| manifests(d)).collect();
                let have = if have.is_empty() { "none".to_string() } else { have.join(", ") };
                bail!(
                    "{DATA_DIR} has no model whose manifest is `{manifest}` (manifests found: {have}); run `rec pull` \
                     to download it, or set the profile model's `id` to a revision rec has"
                )
            }
            many => bail!(
                "{DATA_DIR} has {} model directories with `{manifest}` ({}), and darkmux serves one only when there is \
                 exactly one; remove the stale copies, or reinstall with `rec pull`",
                many.len(),
                many.iter().map(|p| short(p, &models)).collect::<Vec<_>>().join(", ")
            ),
        }
    }

    /// Why: #1135.
    pub fn context_limit(&self, revision: &str) -> Option<u64> {
        let dir = self.model_dir(revision).ok()?;
        let text = std::fs::read_to_string(dir.join(format!("{revision}.json"))).ok()?;
        pulled_revision(revision, &text)?.max_context.map(u64::from)
    }

    /// No `--api-key-file`: loopback only, as Tensorfold's. darkmux's own flags are refused in
    /// `engine_args` before this (`ProfileModel::engine_args_problem`).
    pub fn serve_spec(&self, endpoint: &str, port: u16, model: &darkmux_types::ProfileModel, version: &str) -> Result<ServerSpec> {
        let n_ctx = model.require_n_ctx()?;
        let runtime = self.runtime()?;
        let dir = self.model_dir(&model.id)?;
        let manifest = dir.join(format!("{}.json", model.id));
        let mut argv = vec![runtime.to_string_lossy().into_owned(), "serve".to_string(), "flint".to_string()];
        argv.extend(model.engine_args.iter().cloned());
        for (flag, value) in [
            ("--model-dir", dir.to_string_lossy().into_owned()),
            ("--manifest", manifest.to_string_lossy().into_owned()),
            ("--context-limit", n_ctx.to_string()),
            ("--port", port.to_string()),
        ] {
            argv.push(flag.to_string());
            argv.push(value);
        }
        Ok(ServerSpec {
            endpoint: endpoint.to_string(),
            engine: ENGINE.to_string(),
            model: model.id.clone(),
            n_ctx,
            port,
            served_name: SERVED_NAME.to_string(),
            argv,
            engine_version: format!("rec {version}"),
            model_dir: Some(dir),
        })
    }

    /// Only revisions a dispatch would serve, so detection never offers one it refuses: #3569.
    pub fn pulled(&self) -> Result<Vec<Pulled>> {
        let models = self.data()?.join("models");
        let mut out: Vec<Pulled> = subdirs(&models)
            .iter()
            .flat_map(|d| manifests(d).into_iter().map(move |name| d.join(name)))
            .filter_map(|path| {
                let stem = path.file_stem()?.to_str()?.to_string();
                pulled_revision(&stem, &std::fs::read_to_string(&path).ok()?)
            })
            .collect();
        out.sort_by(|a, b| a.revision.cmp(&b.revision));
        out.dedup_by(|a, b| a.revision == b.revision);
        out.retain(|p| self.model_dir(&p.revision).is_ok());
        Ok(out)
    }
}

/// Why: #3569.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pulled {
    pub revision: String,
    pub max_context: Option<u32>,
}

/// A manifest's `model_id` is its own file name; tokenizer and template files name none.
pub fn pulled_revision(stem: &str, text: &str) -> Option<Pulled> {
    let doc: serde_json::Value = serde_json::from_str(text).ok()?;
    if doc.get("model_id")?.as_str()? != stem {
        return None;
    }
    let max_context = doc.get("max_context").and_then(|c| c.as_u64()).and_then(|c| u32::try_from(c).ok());
    Some(Pulled { revision: stem.to_string(), max_context })
}

/// No control character, which a message would carry to a terminal: #3569.
fn is_revision_name(revision: &str) -> bool {
    !(revision.is_empty()
        || revision.contains('/')
        || revision.contains('\\')
        || revision.starts_with('.')
        || revision.chars().any(char::is_control))
}

fn subdirs(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> =
        std::fs::read_dir(dir).map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect()).unwrap_or_default();
    out.sort();
    out
}

fn manifests(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| e.file_name().to_str().map(str::to_string))
                .filter(|n| n.ends_with(".json") && n != "config.json" && n != "generation_config.json")
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

fn short(path: &Path, root: &Path) -> String {
    path.strip_prefix(root).unwrap_or(path).display().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    pub(crate) fn fake_install(root: &Path, version: &str, status: &str) -> Rec {
        let data = root.join("share").join("rec");
        let runtime = data.join("runtimes").join("0906aa");
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::write(runtime.join("rec-mlx"), "#!/bin/sh\nexit 0\n").unwrap();
        let model = data.join("models").join("fdc852");
        std::fs::create_dir_all(&model).unwrap();
        std::fs::write(model.join("flint-int4.json"), r#"{"model_id":"flint-int4","max_context":262144}"#).unwrap();
        std::fs::write(model.join("config.json"), "{}").unwrap();
        std::fs::write(model.join("tokenizer_config.json"), r#"{"model_max_length":1}"#).unwrap();
        std::fs::write(model.join("model-00000.safetensors"), vec![0u8; 1000]).unwrap();
        std::fs::write(model.join("model-00001.safetensors"), vec![0u8; 24]).unwrap();
        let bin = root.join("rec");
        std::fs::write(
            &bin,
            format!(
                "#!/bin/sh\ncase \"$1\" in\n  --version) echo 'rec {version}' ;;\n  status) echo '{status}' ;;\n  auth) echo 'placeholder-key-for-tests' ;;\nesac\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        Rec::at(bin.to_string_lossy().into_owned(), Some(data))
    }

    /// Why: #3731. The Hugging Face cache keeps weights as links.
    #[test]
    fn weights_kept_as_links_are_measured_as_what_they_link_to() {
        let dir = tempfile::tempdir().unwrap();
        let (blob, model) = (dir.path().join("blob"), dir.path().join("model"));
        std::fs::create_dir(&model).unwrap();
        std::fs::File::create(&blob).unwrap().set_len(3_000_000_000).unwrap();
        std::os::unix::fs::symlink(&blob, model.join("model.safetensors")).unwrap();
        assert_eq!(weights_bytes(&model), Some(3_000_000_000));
        std::os::unix::fs::symlink(dir.path().join("gone"), model.join("b.safetensors")).unwrap();
        assert_eq!(weights_bytes(&model), None, "a part that cannot be measured is no figure, never a smaller one");
    }

    /// Why: #1135.
    #[test]
    fn context_limit_is_the_manifests_max_context() {
        let dir = tempfile::TempDir::new().unwrap();
        let rec = fake_install(dir.path(), "0.1.0", "");
        assert_eq!(rec.context_limit("flint-int4"), Some(262_144));
        assert_eq!(rec.context_limit("flint-int8"), None, "not held");
        let manifest = dir.path().join("share/rec/models/fdc852/flint-int4.json");
        std::fs::write(&manifest, r#"{"model_id":"flint-int4"}"#).unwrap();
        assert_eq!(rec.context_limit("flint-int4"), None, "states none");
    }

    const RUNNING: &str = r#"{"engine":"mlx","ready":true,"version":"0.1.0","model":"flint","revision":"flint-int4","endpoint":"http://127.0.0.1:11500/v1","context":262144}"#;

    fn model(id: &str, args: &[&str]) -> darkmux_types::ProfileModel {
        serde_json::from_value(serde_json::json!({"id": id, "n_ctx": 262144, "engine_args": args})).unwrap()
    }

    #[test]
    fn only_rec_0_1_0_is_verified_and_another_is_refused_by_name() {
        assert_eq!(parse_version("rec 0.1.0\n").unwrap(), "0.1.0");
        for bad in ["", "rec", "tensorfold-native 1.2.4", "rec 0.1.0 extra"] {
            assert!(parse_version(bad).unwrap_err().to_string().contains("rec --version"), "{bad:?}");
        }
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(fake_install(dir.path(), "0.1.0", "").verified_version().unwrap(), "0.1.0");
        let dir = tempfile::tempdir().unwrap();
        let err = fake_install(dir.path(), "0.2.0", "").verified_version().unwrap_err().to_string();
        assert!(err.contains("rec 0.2.0 is installed") && err.contains("rec 0.1.0"), "{err}");
    }

    /// Why: #3453.
    #[test]
    fn rec_status_is_ready_true_or_a_listener_on_its_endpoint() {
        let listening = |port: u16| port == 11500;
        let nobody = |_: u16| false;
        let parse = |out: &str, l: &dyn Fn(u16) -> bool| parse_status(out, l).map(|o| o.address);
        assert_eq!(parse(RUNNING, &nobody).as_deref(), Some("http://127.0.0.1:11500/v1"), "ready:true, whatever listens");
        assert_eq!(parse(r#"{"ready":true}"#, &nobody).as_deref(), Some("an endpoint it did not name"));
        let not_ready = r#"{"ready":false,"endpoint":"http://127.0.0.1:11500/v1"}"#;
        assert_eq!(parse(not_ready, &listening).as_deref(), Some("http://127.0.0.1:11500/v1"), "starting: its port is bound");
        assert_eq!(parse(not_ready, &nobody), None, "stopped: nothing on its port");
        assert_eq!(parse(r#"{"ready":false}"#, &listening), None, "no endpoint, not ready");
        for free in ["", "rec is not running", "[]", "\"stopped\""] {
            assert_eq!(parse(free, &listening), None, "{free:?}");
        }
        assert_eq!(endpoint_port("http://127.0.0.1:11500/v1"), Some(11500));
        assert_eq!(endpoint_port("http://127.0.0.1/v1"), None);
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            fake_install(dir.path(), "0.1.0", RUNNING).own_server().unwrap().map(|o| o.address).as_deref(),
            Some("http://127.0.0.1:11500/v1")
        );
        let dir = tempfile::tempdir().unwrap();
        let failing = dir.path().join("rec-failing");
        std::fs::write(&failing, format!("#!/bin/sh\necho '{RUNNING}'\nexit 1\n")).unwrap();
        std::fs::set_permissions(&failing, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(Rec::at(failing.to_string_lossy().into_owned(), None).own_server().unwrap(), None);
    }

    #[test]
    fn the_runtime_and_model_dir_are_the_one_rec_installed() {
        let dir = tempfile::tempdir().unwrap();
        let rec = fake_install(dir.path(), "0.1.0", "");
        let data = dir.path().join("share").join("rec");
        assert_eq!(rec.runtime().unwrap(), data.join("runtimes/0906aa/rec-mlx"));
        assert_eq!(rec.model_dir("flint-int4").unwrap(), data.join("models/fdc852"));

        let missing = rec.model_dir("flint-int8").unwrap_err().to_string();
        assert!(missing.contains("`flint-int8.json`") && missing.contains("flint-int4.json") && missing.contains("rec pull"), "{missing}");
        assert!(!missing.contains(&*dir.path().to_string_lossy()), "no full path in a message: {missing}");
        for bad in ["../x", "a/b", ""] {
            assert!(rec.model_dir(bad).unwrap_err().to_string().contains("not a rec revision"), "{bad:?}");
        }

        let copy = data.join("models").join("aa11");
        std::fs::create_dir_all(&copy).unwrap();
        std::fs::write(copy.join("flint-int4.json"), "{}").unwrap();
        let two = rec.model_dir("flint-int4").unwrap_err().to_string();
        assert!(two.contains("2 model directories") && two.contains("aa11") && two.contains("fdc852"), "{two}");

        let other = data.join("runtimes").join("77bb");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("rec-mlx"), "").unwrap();
        let runtimes = rec.runtime().unwrap_err().to_string();
        assert!(runtimes.contains("2 runtimes") && runtimes.contains("0906aa") && runtimes.contains("77bb"), "{runtimes}");

        let empty = Rec::at("rec", Some(dir.path().join("nothing")));
        let none = empty.runtime().unwrap_err().to_string();
        assert!(none.contains("no runtime") && none.contains("rec pull"), "{none}");
        assert!(empty.model_dir("flint-int4").unwrap_err().to_string().contains("manifests found: none"));
        assert!(Rec::at("rec", None).runtime().unwrap_err().to_string().contains("no home directory"));
    }

    #[test]
    fn the_serve_command_is_recs_runtime_with_darkmuxs_flags_after_engine_args() {
        let dir = tempfile::tempdir().unwrap();
        let rec = fake_install(dir.path(), "0.1.0", "");
        let data = dir.path().join("share").join("rec");
        let spec = rec.serve_spec("fl", 8092, &model("flint-int4", &["--grammar", "flint"]), "0.1.0").unwrap();
        let s = |p: PathBuf| p.to_string_lossy().into_owned();
        assert_eq!(
            spec.argv,
            [
                s(data.join("runtimes/0906aa/rec-mlx")),
                "serve".into(),
                "flint".into(),
                "--grammar".into(),
                "flint".into(),
                "--model-dir".into(),
                s(data.join("models/fdc852")),
                "--manifest".into(),
                s(data.join("models/fdc852/flint-int4.json")),
                "--context-limit".into(),
                "262144".into(),
                "--port".into(),
                "8092".into(),
            ]
        );
        assert!(!spec.argv.iter().any(|a| a.contains("api-key")), "loopback, no key");
        assert_eq!(spec.served_name, "flint");
        assert_eq!(spec.model_dir, Some(data.join("models/fdc852")));
        assert_eq!((spec.engine.as_str(), spec.engine_version.as_str(), spec.port), ("flint", "rec 0.1.0", 8092));
        let no_ctx: darkmux_types::ProfileModel = serde_json::from_value(serde_json::json!({"id": "flint-int4"})).unwrap();
        assert!(rec.serve_spec("fl", 8092, &no_ctx, "0.1.0").is_err(), "n_ctx is the server's --context-limit");
        assert_eq!(weights_bytes(&data.join("models/fdc852")), Some(1024), "the safetensors only");
        assert_eq!(weights_bytes(&data.join("runtimes")), None);
        // Priced at or over every measured footprint: #3541.
        for (tokens, measured_gb) in [(12_007u32, 24u64), (48_007, 24), (144_007, 28)] {
            for n_ctx in [tokens, 262_144] {
                let priced = conservative_commitment(22_600_000_000, n_ctx);
                assert!(priced >= measured_gb * 1_000_000_000, "{tokens} tokens at context {n_ctx}: {priced}");
            }
        }
        assert!(conservative_commitment(22_600_000_000, 262_144) < 36_000_000_000, "and not far over");
    }

    fn status(json: &str) -> OwnServer {
        parse_status(json, &|_| false).unwrap_or_else(|| panic!("a server: {json}"))
    }

    fn at_ctx(n_ctx: Option<u32>) -> darkmux_types::ProfileModel {
        serde_json::from_value(serde_json::json!({"id": "flint-int4", "n_ctx": n_ctx})).unwrap()
    }

    /// Why: #3574.
    #[test]
    fn rec_status_names_the_revision_and_context_its_server_serves() {
        let own = status(RUNNING);
        assert_eq!(own.endpoint.as_deref(), Some("http://127.0.0.1:11500/v1"));
        assert_eq!((own.ready, own.revision.as_deref(), own.context), (true, Some("flint-int4"), Some(262_144)));
        let bare = status(r#"{"ready":true}"#);
        assert_eq!((bare.endpoint, bare.revision, bare.context), (None, None, None));
    }

    /// Why: #3574, contract 4.
    #[test]
    fn recs_own_server_serving_the_model_at_its_context_is_reused() {
        let chat_url = "http://127.0.0.1:11500/v1/chat/completions".to_string();
        for n_ctx in [262_144, 8192] {
            assert_eq!(
                own_server_use(Some(&status(RUNNING)), &at_ctx(Some(n_ctx)), None),
                OwnServerUse::Reuse { chat_url: chat_url.clone() },
                "n_ctx {n_ctx}"
            );
        }
        let localhost = RUNNING.replace("127.0.0.1", "localhost");
        assert!(matches!(own_server_use(Some(&status(&localhost)), &at_ctx(Some(8192)), None), OwnServerUse::Reuse { .. }));
    }

    /// Why: #3574, contract 4.
    #[test]
    fn recs_own_server_that_does_not_serve_the_model_is_refused_naming_why() {
        let case = |json: &str, model: darkmux_types::ProfileModel| {
            own_server_use(parse_status(json, &|_| true).as_ref(), &model, None)
        };
        let refused = |json: &str, model: darkmux_types::ProfileModel, says: &str| match case(json, model) {
            OwnServerUse::Refuse { address, why, remedy } => {
                assert!(why.contains(says), "{json}: {why}");
                assert_eq!(remedy, Remedy::StopRec, "{json}: {why}");
                let message = own_server_refusal(&address, &why, remedy);
                assert!(message.contains("rec stop") && message.contains(&address), "{message}");
            }
            other => panic!("{json}: {other:?}"),
        };
        let at = |n: u32| at_ctx(Some(n));
        refused(&RUNNING.replace(r#""revision":"flint-int4","#, ""), at(8192), "names no revision");
        refused(&RUNNING.replace("flint-int4", "flint-int8"), at(8192), "`flint-int8`, not `flint-int4`");
        refused(RUNNING, at(262_145), "262144");
        refused(&RUNNING.replace(r#","context":262144"#, ""), at(8192), "names no context");
        refused(RUNNING, at_ctx(None), "no `n_ctx`");
        refused(&RUNNING.replace(r#""endpoint":"http://127.0.0.1:11500/v1","#, ""), at(8192), "names no endpoint");
        refused(&RUNNING.replace("127.0.0.1", "10.0.0.7"), at(8192), "not this machine");
        let mut flagged = at(8192);
        flagged.engine_args = vec!["--enforce-tool-schemas".into()];
        refused(RUNNING, flagged, "`engine_args` (--enforce-tool-schemas)");
        let starting_other = RUNNING.replace(r#""ready":true"#, r#""ready":false"#).replace("flint-int4", "flint-int8");
        refused(&starting_other, at(8192), "`flint-int8`");
    }

    /// Why: #3574.
    #[test]
    fn recs_own_server_still_starting_on_the_model_says_wait_not_stop() {
        let starting = RUNNING.replace(r#""ready":true"#, r#""ready":false"#);
        let listening = |_: u16| true;
        match own_server_use(parse_status(&starting, &listening).as_ref(), &at_ctx(Some(8192)), None) {
            OwnServerUse::Refuse { address, why, remedy } => {
                assert_eq!(remedy, Remedy::WaitReady, "{why}");
                let message = own_server_refusal(&address, &why, remedy);
                assert!(message.contains("Wait until `rec status` says it is ready"), "{message}");
                assert!(!message.contains("rec stop"), "{message}");
            }
            other => panic!("starting: {other:?}"),
        }
    }

    /// Why: #3574.
    #[test]
    fn a_lab_run_never_reuses_recs_own_server() {
        let reuse = own_server_use(Some(&status(RUNNING)), &at_ctx(Some(8192)), None);
        match reuse.clone().for_lab() {
            OwnServerUse::Refuse { why, remedy, .. } => {
                assert_eq!((why.as_str(), remedy), (LAB_NEVER_REUSES, Remedy::StopRec));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(OwnServerUse::Free.for_lab(), OwnServerUse::Free);
        let refused = own_server_use(Some(&status(&RUNNING.replace("flint-int4", "x"))), &at_ctx(Some(8192)), None);
        assert_eq!(refused.clone().for_lab(), refused);
    }

    /// Why: #3574.
    #[test]
    fn no_server_of_recs_own_is_free() {
        assert_eq!(own_server_use(None, &at_ctx(Some(8192)), None), OwnServerUse::Free);
    }

    /// Why: #3574.
    #[test]
    fn recs_key_is_what_rec_auth_token_prints_and_a_failure_never_carries_it() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(fake_install(dir.path(), "0.1.0", "").auth_token().unwrap(), "placeholder-key-for-tests");
        for (name, body) in [("failing", "echo 'printed-on-failure'; exit 3"), ("silent", "exit 0")] {
            let bin = dir.path().join(name);
            std::fs::write(&bin, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            let err = Rec::at(bin.to_string_lossy().into_owned(), None).auth_token().unwrap_err().to_string();
            assert!(err.contains("auth token") && !err.contains("printed-on-failure"), "{name}: {err}");
        }
    }

    /// Why: #3569.
    #[test]
    fn the_revisions_rec_holds_are_manifests_naming_themselves() {
        assert_eq!(
            pulled_revision("flint-int4", r#"{"model_id":"flint-int4","max_context":262144,"kv_format":"bf16"}"#),
            Some(Pulled { revision: "flint-int4".into(), max_context: Some(262_144) })
        );
        assert_eq!(
            pulled_revision("flint-int8", r#"{"model_id":"flint-int8"}"#),
            Some(Pulled { revision: "flint-int8".into(), max_context: None })
        );
        for (stem, text) in [
            ("tokenizer_config", r#"{"model_max_length":1}"#),
            ("flint-int4", r#"{"model_id":"flint-int8"}"#),
            ("flint-int4", "not json"),
            ("flint-int4", "[]"),
        ] {
            assert_eq!(pulled_revision(stem, text), None, "{stem}: {text}");
        }
        let dir = tempfile::tempdir().unwrap();
        let rec = fake_install(dir.path(), "0.1.0", "");
        assert_eq!(rec.pulled().unwrap(), vec![Pulled { revision: "flint-int4".into(), max_context: Some(262_144) }]);
        let copy = dir.path().join("share/rec/models/aa11");
        std::fs::create_dir_all(&copy).unwrap();
        std::fs::write(copy.join("flint-int4.json"), r#"{"model_id":"flint-int4","max_context":262144}"#).unwrap();
        std::fs::write(copy.join("flint-int8.json"), r#"{"model_id":"flint-int8"}"#).unwrap();
        // Each is refused by `model_dir`, so a dispatch would refuse it: #3569.
        std::fs::write(copy.join(".flint-hidden.json"), r#"{"model_id":".flint-hidden"}"#).unwrap();
        std::fs::write(copy.join("flint\u{1b}[31m.json"), r#"{"model_id":"flint\u001b[31m"}"#).unwrap();
        let ids: Vec<String> = rec.pulled().unwrap().into_iter().map(|p| p.revision).collect();
        assert_eq!(ids, ["flint-int8"], "only what a dispatch would serve");
        for refused in ["flint-int4", ".flint-hidden", "flint\u{1b}[31m"] {
            assert!(rec.model_dir(refused).is_err(), "{refused:?}: pulled and model_dir agree");
        }
        assert!(rec.model_dir("flint-int8").is_ok());
        assert!(Rec::at("rec", Some(dir.path().join("nothing"))).pulled().unwrap().is_empty());
        assert!(Rec::at("rec", None).pulled().is_err(), "no home directory to look in");
    }
}
