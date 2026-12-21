//! [`ArchFactsReader`]: architecture facts from a model's `config.json`, located by its ls entry,
//! then the key as a directory, then a bounded single-match content scan: #1286, #1290, #1309.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Why 500: #1309, #1286.
const MAX_SCAN_DIRS: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchFactsRaw {
    pub num_hidden_layers: u64,
    pub num_key_value_heads: u64,
    pub head_dim: u64,
    /// Absent `layer_types` means every layer keeps a full KV cache (the dense default): #1286.
    pub full_attention_layers: u64,
    pub quantization_bits: u64,
}

/// The `modelKey` is not the directory for most models; the ls entries locate them: #1290.
#[derive(Debug, Clone)]
pub struct ArchFactsReader {
    models_root: PathBuf,
    key_paths: BTreeMap<String, String>,
}

impl ArchFactsReader {
    pub fn from_ls_entries(entries: &[serde_json::Value]) -> Self {
        let root = dirs::home_dir()
            .map(|h| h.join(".lmstudio").join("models"))
            .unwrap_or_else(|| PathBuf::from(".lmstudio/models"));
        Self::with_root_and_entries(root, entries)
    }

    /// The test seam (fixture trees, never the operator's `~/.lmstudio`) and a relocated LM Studio home.
    pub fn with_root_and_entries(root: impl Into<PathBuf>, entries: &[serde_json::Value]) -> Self {
        Self { models_root: root.into(), key_paths: key_paths_from_entries(entries) }
    }

    /// No entry map: only the key-as-directory fallback, which most real models miss: #1290.
    pub fn with_root(root: impl Into<PathBuf>) -> Self {
        Self { models_root: root.into(), key_paths: BTreeMap::new() }
    }

    /// Steps 1-2 are the fast path (#1290); the scan runs only when the reported path is wrong (#1309).
    pub fn read(&self, model_key: &str) -> Option<ArchFactsRaw> {
        if let Some(rel) = self.key_paths.get(model_key) {
            if let Some(facts) =
                read_config_file(&self.models_root.join(rel).join("config.json"))
            {
                return Some(facts);
            }
        }
        if let Some(facts) =
            read_config_file(&self.models_root.join(model_key).join("config.json"))
        {
            return Some(facts);
        }
        content_scan_match(&self.models_root, model_key, MAX_SCAN_DIRS)
    }
}

/// Exactly one match or `None`: a wrong directory is worse than unpriced. Bounded walk: #1309.
fn content_scan_match(root: &Path, model_key: &str, max_scan_dirs: usize) -> Option<ArchFactsRaw> {
    let wanted = model_name_tokens(model_key);
    if wanted.is_empty() {
        return None;
    }
    let mut matches: Vec<PathBuf> = Vec::new();
    let mut scanned: usize = 0;
    // Iterative, so depth is bounded by the tree, not the stack.
    let mut stack: Vec<PathBuf> = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let read = match std::fs::read_dir(&dir) {
            Ok(r) => r,
            Err(_) => continue,
        };
        scanned += 1;
        if scanned > max_scan_dirs {
            // Unpriced rather than an unbounded walk on the observed machine: #1309.
            eprintln!(
                "darkmux: arch content-scan exceeded {max_scan_dirs} dirs; \
                 leaving '{model_key}' unpriced"
            );
            return None;
        }
        let mut has_config = false;
        for entry in read.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if entry.file_name() == "config.json" {
                has_config = true;
            }
        }
        if has_config {
            if let Some(base) = dir.file_name().and_then(|n| n.to_str()) {
                if wanted.is_subset(&tokenize(base)) {
                    matches.push(dir.clone());
                }
            }
        }
    }
    match matches.as_slice() {
        [only] => read_config_file(&only.join("config.json")),
        _ => None,
    }
}

/// One tokenizer for both readers' name match: #1309, #1820.
pub(super) fn tokenize(s: &str) -> BTreeSet<String> {
    s.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(|t| t.to_string())
        .collect()
}

/// The publisher prefix is dropped: the on-disk directory has its own.
pub(super) fn model_name_tokens(model_key: &str) -> BTreeSet<String> {
    let name = model_key.rsplit('/').next().unwrap_or(model_key);
    tokenize(name)
}

/// Shared with the GGUF reader, which looks for `*.gguf` there instead: #1820.
pub(super) fn key_paths_from_entries(entries: &[serde_json::Value]) -> BTreeMap<String, String> {
    entries
        .iter()
        .filter_map(|e| {
            let key = e.get("modelKey").and_then(|v| v.as_str())?;
            let path = e
                .get("path")
                .or_else(|| e.get("indexedModelIdentifier"))
                .and_then(|v| v.as_str())?;
            Some((key.to_string(), path.to_string()))
        })
        .collect()
}

fn read_config_file(path: &Path) -> Option<ArchFactsRaw> {
    let raw = std::fs::read_to_string(path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    arch_from_config_json(&v)
}

/// `text_config.<field>` wins: in a multimodal wrapper the text model is what loads.
fn arch_from_config_json(v: &serde_json::Value) -> Option<ArchFactsRaw> {
    let field = |name: &str| -> Option<&serde_json::Value> {
        v.get("text_config")
            .and_then(|t| t.get(name))
            .or_else(|| v.get(name))
    };
    let num_hidden_layers = field("num_hidden_layers")?.as_u64()?;
    let num_key_value_heads = field("num_key_value_heads")?.as_u64()?;
    let head_dim = field("head_dim")?.as_u64()?;
    let full_attention_layers = match field("layer_types").and_then(|l| l.as_array()) {
        Some(types) => types.iter().filter(|t| t.as_str() == Some("full_attention")).count() as u64,
        None => num_hidden_layers,
    };
    let quantization_bits = v
        .get("quantization")
        .and_then(|q| q.get("bits"))
        .and_then(|b| b.as_u64())
        .or_else(|| {
            v.get("quantization_config")
                .and_then(|q| q.get("bits"))
                .and_then(|b| b.as_u64())
        })?;
    Some(ArchFactsRaw {
        num_hidden_layers,
        num_key_value_heads,
        head_dim,
        full_attention_layers,
        quantization_bits,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Real-shape fixtures; the operator's `~/.lmstudio` is never read.
    const FIXTURE_ROOT: &str =
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/lmstudio-models");

    fn fixture_reader() -> ArchFactsReader {
        ArchFactsReader::with_root(FIXTURE_ROOT)
    }

    #[test]
    fn read_resolves_dir_from_ls_entry_path_not_model_key() {
        // Why: #1290.
        let entries = [json!({
            "modelKey": "hybrid-35b-turboquant-mlx",
            "path": "test-pub/hybrid-35b",
            "indexedModelIdentifier": "test-pub/hybrid-35b",
        })];
        let reader = ArchFactsReader::with_root_and_entries(FIXTURE_ROOT, &entries);
        let facts = reader.read("hybrid-35b-turboquant-mlx").expect("resolved via entry path");
        assert_eq!(facts.num_hidden_layers, 40);
        assert_eq!(fixture_reader().read("hybrid-35b-turboquant-mlx"), None);
    }

    #[test]
    fn read_uses_indexed_model_identifier_when_path_absent() {
        let entries = [json!({
            "modelKey": "plain-4b-alias",
            "indexedModelIdentifier": "test-pub/plain-4b",
        })];
        let reader = ArchFactsReader::with_root_and_entries(FIXTURE_ROOT, &entries);
        assert_eq!(reader.read("plain-4b-alias").expect("resolved").num_hidden_layers, 36);
    }

    #[test]
    fn read_falls_back_to_model_key_as_dir_when_entry_path_misses() {
        let entries = [json!({
            "modelKey": "test-pub/plain-4b",
            "path": "elsewhere/not-on-disk",
        })];
        let reader = ArchFactsReader::with_root_and_entries(FIXTURE_ROOT, &entries);
        assert_eq!(reader.read("test-pub/plain-4b").expect("fallback").num_hidden_layers, 36);
    }

    #[test]
    fn catalog_alias_with_no_matching_dir_is_none() {
        // Catalog-alias models: an ls path matching no directory, unknowable, never an error.
        let entries = [json!({
            "modelKey": "qwen/qwen3.6-27b",
            "path": "qwen/qwen3.6-27b",
            "indexedModelIdentifier": "qwen/qwen3.6-27b",
        })];
        let reader = ArchFactsReader::with_root_and_entries(FIXTURE_ROOT, &entries);
        assert_eq!(reader.read("qwen/qwen3.6-27b"), None);
    }

    #[test]
    fn hybrid_text_config_shape_counts_full_attention_layers() {
        // Why: #1286 (hybrid attention, 10 of 40 layers full).
        let facts = fixture_reader().read("test-pub/hybrid-35b").expect("hybrid fixture parses");
        assert_eq!(
            facts,
            ArchFactsRaw {
                num_hidden_layers: 40,
                num_key_value_heads: 2,
                head_dim: 256,
                full_attention_layers: 10,
                quantization_bits: 4,
            }
        );
    }

    #[test]
    fn plain_top_level_shape_defaults_all_layers_full_attention() {
        let facts = fixture_reader().read("test-pub/plain-4b").expect("plain fixture parses");
        assert_eq!(
            facts,
            ArchFactsRaw {
                num_hidden_layers: 36,
                num_key_value_heads: 8,
                head_dim: 128,
                full_attention_layers: 36,
                quantization_bits: 4,
            }
        );
    }

    #[test]
    fn missing_required_field_is_none_for_the_whole_model() {
        assert_eq!(fixture_reader().read("test-pub/missing-fields"), None);
    }

    #[test]
    fn malformed_json_is_none_never_an_error() {
        assert_eq!(fixture_reader().read("test-pub/broken"), None);
    }

    #[test]
    fn absent_model_dir_is_none() {
        assert_eq!(fixture_reader().read("nobody/no-such-model"), None);
    }


    #[test]
    fn content_scan_resolves_dir_when_reported_path_is_wrong() {
        // Why: #1309.
        let entries = [json!({
            "modelKey": "mistralai/devstral-small-2-2512",
            "path": "mistralai/devstral-small-2-2512",
            "indexedModelIdentifier": "mistralai/devstral-small-2-2512",
        })];
        let reader = ArchFactsReader::with_root_and_entries(FIXTURE_ROOT, &entries);
        let reported = Path::new(FIXTURE_ROOT)
            .join("mistralai/devstral-small-2-2512")
            .join("config.json");
        assert!(
            read_config_file(&reported).is_none(),
            "reported path must not resolve — the fallback is what earns the price"
        );
        let facts = reader
            .read("mistralai/devstral-small-2-2512")
            .expect("content-scan fallback prices devstral by token-subset");
        assert_eq!(facts.num_hidden_layers, 40);
        assert_eq!(facts.quantization_bits, 4);
    }

    #[test]
    fn content_scan_ambiguous_match_is_none_never_a_guess() {
        // `phi-4`'s tokens fit both `phi-4` and `phi-4-mini`: a guess is worse than unpriced (#1309).
        assert_eq!(fixture_reader().read("phi-4"), None);
    }

    #[test]
    fn content_scan_no_token_subset_is_none() {
        assert_eq!(fixture_reader().read("nonesuch/zzq-absent-9999"), None);
    }

    #[test]
    fn primary_path_wins_over_content_scan() {
        // A correct entry path pins ambiguous `phi-4` to its own directory, so the scan never ran.
        let entries = [json!({
            "modelKey": "phi-4",
            "path": "phi-pub/phi-4",
        })];
        let reader = ArchFactsReader::with_root_and_entries(FIXTURE_ROOT, &entries);
        let facts = reader.read("phi-4").expect("fast path resolves via correct entry path");
        assert_eq!(facts.num_hidden_layers, 40, "read phi-4, not the ambiguous phi-4-mini");
        assert_eq!(fixture_reader().read("phi-4"), None);
    }

    #[test]
    fn content_scan_version_token_disambiguates() {
        assert_eq!(fixture_reader().read("ver-pub/foo-2512"), None);
    }

    #[test]
    fn content_scan_respects_max_scan_dirs_cap() {
        let key = "mistralai/devstral-small-2-2512";
        assert_eq!(
            content_scan_match(Path::new(FIXTURE_ROOT), key, 1),
            None,
            "cap of 1 must degrade before finding the match"
        );
        assert!(
            content_scan_match(Path::new(FIXTURE_ROOT), key, MAX_SCAN_DIRS).is_some(),
            "the same scan at the real cap does find the match"
        );
    }

    #[test]
    fn model_name_tokens_drops_publisher_prefix() {
        let toks = model_name_tokens("mistralai/devstral-small-2-2512");
        let want: BTreeSet<String> =
            ["devstral", "small", "2", "2512"].iter().map(|s| s.to_string()).collect();
        assert_eq!(toks, want);
    }


    #[test]
    fn text_config_field_wins_over_top_level() {
        let v = json!({
            "num_hidden_layers": 1,
            "num_key_value_heads": 1,
            "head_dim": 1,
            "text_config": {
                "num_hidden_layers": 40,
                "num_key_value_heads": 2,
                "head_dim": 256
            },
            "quantization": { "bits": 4 }
        });
        let facts = arch_from_config_json(&v).expect("parses");
        assert_eq!(facts.num_hidden_layers, 40, "text_config wins");
        assert_eq!(facts.head_dim, 256);
    }

    #[test]
    fn hf_quantization_config_convention_is_accepted() {
        let v = json!({
            "num_hidden_layers": 32,
            "num_key_value_heads": 8,
            "head_dim": 128,
            "quantization_config": { "bits": 8 }
        });
        assert_eq!(arch_from_config_json(&v).unwrap().quantization_bits, 8);
    }

    #[test]
    fn missing_quantization_is_none_for_the_whole_model() {
        let v = json!({
            "num_hidden_layers": 32,
            "num_key_value_heads": 8,
            "head_dim": 128
        });
        assert_eq!(arch_from_config_json(&v), None);
    }

    #[test]
    fn layer_types_counts_only_full_attention_entries() {
        let v = json!({
            "num_hidden_layers": 4,
            "num_key_value_heads": 2,
            "head_dim": 64,
            "layer_types": ["linear_attention", "full_attention", "linear_attention", "full_attention"],
            "quantization": { "bits": 4 }
        });
        assert_eq!(arch_from_config_json(&v).unwrap().full_attention_layers, 2);
    }
}
