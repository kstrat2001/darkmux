//! The folder a model server reads its model from: which files are the model, and what they say of it. Why: #1257.

use serde::{Deserialize, Serialize};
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

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ModelFile {
    pub name: String,
    pub bytes: u64,
    pub modified_ms: u64,
}

impl ServedModel {
    /// A file changed since the server started is not what the server holds, so nothing is said of it.
    pub fn of(server: &darkmux_types::engine_record::EngineRecord) -> Self {
        let held = |f: &ModelFolder| f.files.iter().all(|m| m.modified_ms <= server.started_at_ms);
        let folder = server.model_dir.as_deref().and_then(ModelFolder::read).filter(held);
        ServedModel {
            engine_version: Some(server.engine_version.trim().to_string()).filter(|v| !v.is_empty()),
            quant: folder.as_ref().and_then(|f| quant_in(&f.path)),
            folder,
        }
    }
}

impl ModelFolder {
    /// `None` for a folder with no model in it, or a file that cannot be read.
    pub fn read(path: &Path) -> Option<Self> {
        let mut files: Vec<ModelFile> = model_files(path).iter().map(|f| ModelFile::read(path, f)).collect::<Option<_>>()?;
        files.sort();
        (!files.is_empty()).then(|| ModelFolder { path: path.to_path_buf(), files })
    }

    pub fn is_unchanged(&self) -> bool {
        Self::read(&self.path).as_ref() == Some(self)
    }

    /// The same names and sizes: a copy has its own modification times.
    pub fn could_be(&self, other: &Path) -> bool {
        let shape = |f: &ModelFolder| f.files.iter().map(|m| (m.name.clone(), m.bytes)).collect::<Vec<_>>();
        Self::read(other).is_some_and(|o| shape(&o) == shape(self))
    }
}

impl ModelFile {
    fn read(root: &Path, file: &Path) -> Option<Self> {
        Some(ModelFile { name: rel_path(root, file), bytes: std::fs::metadata(file).ok()?.len(), modified_ms: mtime_ms(file)? })
    }
}

/// The model's own `config.json`, in LM Studio's spelling, so one model on two engines compares. A mode LM Studio
/// was never seen to name is `None`.
pub fn quant_in(folder: &Path) -> Option<String> {
    let text = std::fs::read_to_string(folder.join("config.json")).ok()?;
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
    let said = std::fs::read_to_string(repo.join("refs").join("main")).ok()?;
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

/// Links followed, hidden files left out.
pub fn model_files(path: &Path) -> Vec<PathBuf> {
    let Ok(meta) = std::fs::metadata(path) else {
        return Vec::new();
    };
    if meta.is_file() {
        return vec![path.to_path_buf()];
    }
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(path) else {
        return found;
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let child = e.path();
        match std::fs::metadata(&child) {
            Ok(m) if m.is_dir() => found.extend(model_files(&child)),
            Ok(m) if m.is_file() && is_model_file(&name) => found.push(child),
            _ => {}
        }
    }
    found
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
