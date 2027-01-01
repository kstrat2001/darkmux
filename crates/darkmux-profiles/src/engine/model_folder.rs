//! The folder a model server reads its model from: which files are the model, and what they say of it. Why: #1257.

pub use darkmux_types::engine_record::ModelFile;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// What darkmux knows of the model its own server serves, read when a dispatch starts.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ServedModel {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quant: Option<String>,
    /// For this machine only: it holds a path, which is never shared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<ModelFolder>,
}

/// Enough to tell later that the folder still holds the same files, without the minute their hash takes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelFolder {
    pub path: PathBuf,
    pub files: Vec<ModelFile>,
}

impl ServedModel {
    /// The server holds the files it loaded, so nothing is said of a folder that is not those files now.
    pub fn of(server: &darkmux_types::engine_record::EngineRecord) -> Self {
        let loaded = server.model_dir.clone().zip(server.model_files.clone()).map(|(path, files)| ModelFolder { path, files });
        let quant = loaded.as_ref().and_then(|f| quant_in(&f.path));
        let folder = loaded.filter(ModelFolder::is_unchanged);
        ServedModel {
            engine_version: Some(server.engine_version.trim().to_string()).filter(|v| !v.is_empty()),
            quant: quant.filter(|_| folder.is_some()),
            folder,
        }
    }
}

impl ModelFolder {
    /// Only while the Mac runs: a restart gives its disk another device number. Why: #1257.
    fn is_unchanged(&self) -> bool {
        list(&self.path).as_ref() == Some(&self.files)
    }

    /// The folder's list now, when its files are the recorded ones by what outlasts a restart.
    pub fn kept(&self) -> Option<Vec<ModelFile>> {
        let lasting = |files: &[ModelFile]| files.iter().map(|f| ModelFile { device: 0, changed_ns: 0, ..f.clone() }).collect::<Vec<_>>();
        list(&self.path).filter(|now| lasting(now) == lasting(&self.files))
    }

    /// The same names and sizes: a copy is other files.
    pub fn could_be(&self, other: &Path) -> bool {
        let shape = |files: &[ModelFile]| files.iter().map(|m| (m.name.clone(), m.bytes)).collect::<Vec<_>>();
        list(other).is_some_and(|o| shape(&o) == shape(&self.files))
    }
}

/// The model files in `folder`, sorted. `None` when there are none, or when one cannot be told from another.
pub fn list(folder: &Path) -> Option<Vec<ModelFile>> {
    let mut files: Vec<ModelFile> = model_files(folder)?.iter().map(|f| identity(folder, f)).collect::<Option<_>>()?;
    files.sort();
    (!files.is_empty()).then_some(files)
}

/// A file system that numbers no files says nothing of which one it is.
fn told_apart(file: ModelFile) -> Option<ModelFile> {
    (file.inode != 0).then_some(file)
}

fn identity(root: &Path, file: &Path) -> Option<ModelFile> {
    let meta = std::fs::metadata(file).ok()?;
    let ns = |secs: i64, nanos: i64| u64::try_from(secs.checked_mul(1_000_000_000)?.checked_add(nanos)?).ok();
    told_apart(ModelFile {
        name: rel_path(root, file),
        bytes: meta.len(),
        device: meta.dev(),
        inode: meta.ino(),
        modified_ns: ns(meta.mtime(), meta.mtime_nsec())?,
        changed_ns: ns(meta.ctime(), meta.ctime_nsec())?,
    })
}

/// A pipe or a device would never end, and a file this large is no config.
fn read_text(path: &Path) -> Option<String> {
    const MOST: u64 = 16 << 20;
    std::fs::metadata(path).ok().filter(|m| m.is_file() && m.len() <= MOST)?;
    std::fs::read_to_string(path).ok()
}

/// The model's own `config.json`, in LM Studio's spelling, so one model on two engines compares. A mode LM Studio
/// was never seen to name is `None`.
pub fn quant_in(folder: &Path) -> Option<String> {
    let text = read_text(&folder.join("config.json"))?;
    let config: serde_json::Value = serde_json::from_str(&text).ok()?;
    let said = config.get("quantization")?;
    let bits = said.get("bits")?.as_u64()?;
    match said.get("mode").map(|m| m.as_str()) {
        None | Some(Some("affine")) => Some(format!("{bits}bit")),
        Some(Some("mxfp4")) => Some("MXFP4".to_string()),
        _ => None,
    }
}

/// Where Tensorfold's `serve` finds the model named `id`: a folder, or the Hugging Face cache's `main` revision,
/// which alone it serves. Any doubt is `None`.
pub fn huggingface_folder(id: &str, hub: Option<&Path>) -> Option<PathBuf> {
    if Path::new(id).is_absolute() {
        return Some(PathBuf::from(id)).filter(|p| p.is_dir());
    }
    let plain = |s: &str| !s.is_empty() && !s.starts_with('.') && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    let (owner, name) = id.split_once('/').filter(|(o, n)| plain(o) && plain(n))?;
    let repo = hub?.join(format!("models--{owner}--{name}"));
    Some(repo.join("snapshots").join(main_revision(&repo)?)).filter(|p| p.is_dir())
}

fn main_revision(repo: &Path) -> Option<String> {
    let said = read_text(&repo.join("refs").join("main"))?;
    Some(said.trim().to_string()).filter(|r| r.len() == 40 && r.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// A variable set to nothing, or to a relative path, names no cache the engine serves from.
pub fn huggingface_hub(var: impl Fn(&str) -> Option<std::ffi::OsString>, home: Option<PathBuf>) -> Option<PathBuf> {
    let hub = match (var("HF_HUB_CACHE"), var("HF_HOME")) {
        (Some(hub), _) => PathBuf::from(hub),
        (None, Some(hf)) => PathBuf::from(hf).join("hub"),
        (None, None) => home?.join(".cache").join("huggingface").join("hub"),
    };
    hub.is_absolute().then_some(hub)
}

/// An engine's own files beside the weights (a lock, a manifest it rewrites) are left out. Why: #3953.
pub fn is_model_file(name: &str) -> bool {
    const TENSORS: [&str; 6] = ["safetensors", "gguf", "bin", "npz", "pt", "pth"];
    const NAMED: [&str; 14] = [
        "model.safetensors.index.json",
        "pytorch_model.bin.index.json",
        "config.json",
        "generation_config.json",
        "tokenizer.json",
        "tokenizer_config.json",
        "special_tokens_map.json",
        "added_tokens.json",
        "tokenizer.model",
        "vocab.json",
        "merges.txt",
        "chat_template.jinja",
        "chat_template.json",
        "preprocessor_config.json",
    ];
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    ext.is_some_and(|e| TENSORS.contains(&e.as_str())) || NAMED.contains(&name)
}

pub fn mtime_ms(path: &Path) -> Option<u64> {
    let t = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(t.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64)
}

const MAX_DEPTH: usize = 8;
const MAX_ENTRIES: usize = 20_000;

/// Links followed, each real folder once, hidden files left out. `None` when the folder is not one a model is in
/// (too deep, too many files) or a model file in it cannot be read, so a part is never taken for the whole.
pub fn model_files(path: &Path) -> Option<Vec<PathBuf>> {
    if std::fs::metadata(path).ok()?.is_file() {
        return Some(vec![path.to_path_buf()]);
    }
    let mut walk = Walk::default();
    walk.folder(path, 0)?;
    Some(walk.files)
}

#[derive(Default)]
struct Walk {
    files: Vec<PathBuf>,
    seen: BTreeSet<(u64, u64)>,
    entries: usize,
}

impl Walk {
    fn folder(&mut self, dir: &Path, depth: usize) -> Option<()> {
        let meta = std::fs::metadata(dir).ok()?;
        if !self.seen.insert((meta.dev(), meta.ino())) {
            return Some(());
        }
        let most = MAX_ENTRIES - self.entries;
        let found: Vec<_> = std::fs::read_dir(dir).ok()?.take(most + 1).collect::<std::io::Result<_>>().ok()?;
        if depth > MAX_DEPTH || found.len() > most {
            return None;
        }
        self.entries += found.len();
        let mut names: Vec<String> = found.iter().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        // A folder two links lead to is always found under the same one.
        names.sort();
        names.iter().filter(|n| !n.starts_with('.')).try_for_each(|n| self.entry(dir.join(n), n, depth))
    }

    fn entry(&mut self, path: PathBuf, name: &str, depth: usize) -> Option<()> {
        match std::fs::metadata(&path) {
            Ok(m) if m.is_dir() => self.folder(&path, depth + 1),
            _ if !is_model_file(name) => Some(()),
            Ok(m) if m.is_file() => {
                self.files.push(path);
                Some(())
            }
            _ => None,
        }
    }
}

pub fn rel_path(root: &Path, file: &Path) -> String {
    match file.strip_prefix(root) {
        Ok(rel) if !rel.as_os_str().is_empty() => {
            rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/")
        }
        _ => file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
    }
}

#[cfg(test)]
#[path = "model_folder_tests.rs"]
mod tests;
