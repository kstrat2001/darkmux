//! [`GgufFactsReader`]: architecture facts from a `.gguf` file's own metadata header, a measurement: #1820.
//! Bounded by named ceilings (#1286); limits (no per-layer attention field, no GGUF v1): #1820.

use super::arch_facts::{key_paths_from_entries, model_name_tokens, tokenize, ArchFactsRaw};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufReader, Read, Seek};
use std::path::{Path, PathBuf};

/// Why 500: #1309, #1286.
const MAX_SCAN_DIRS: usize = 500;

/// Real files carry a few dozen (phi-4: 33); past this is malformed or hostile: #1820.
const MAX_KV_COUNT: u64 = 100_000;

const MAX_KEY_LEN: u64 = 65_536;

/// The only string value ever materialized; every other is skipped by seek: #1820.
const MAX_ARCH_STRING_LEN: u64 = 4_096;

/// Headroom above a ~100k-entry tokenizer, still bounding a hostile claim: #1820.
const MAX_ARRAY_LEN: u64 = 2_000_000;

/// Past this the layout was misread; also keeps `ArchFacts::kv_per_token` from overflowing: #1820.
const MAX_PLAUSIBLE_COUNT: u64 = 4_096;

const MAX_PLAUSIBLE_HEAD_DIM: u64 = 65_536;

const T_UINT8: u32 = 0;
const T_INT8: u32 = 1;
const T_UINT16: u32 = 2;
const T_INT16: u32 = 3;
const T_UINT32: u32 = 4;
const T_INT32: u32 = 5;
const T_FLOAT32: u32 = 6;
const T_BOOL: u32 = 7;
const T_STRING: u32 = 8;
const T_ARRAY: u32 = 9;
const T_UINT64: u32 = 10;
const T_INT64: u32 = 11;
const T_FLOAT64: u32 = 12;

/// Tried after a `config.json` and before the size estimate: #1820, #1819.
#[derive(Debug, Clone)]
pub struct GgufFactsReader {
    models_root: PathBuf,
    key_paths: BTreeMap<String, String>,
}

impl GgufFactsReader {
    pub fn from_ls_entries(entries: &[serde_json::Value]) -> Self {
        let root = dirs::home_dir()
            .map(|h| h.join(".lmstudio").join("models"))
            .unwrap_or_else(|| PathBuf::from(".lmstudio/models"));
        Self::with_root_and_entries(root, entries)
    }

    /// The test seam: fixture trees in a temp dir, never the operator's `~/.lmstudio`.
    pub fn with_root_and_entries(root: impl Into<PathBuf>, entries: &[serde_json::Value]) -> Self {
        Self { models_root: root.into(), key_paths: key_paths_from_entries(entries) }
    }

    pub fn with_root(root: impl Into<PathBuf>) -> Self {
        Self { models_root: root.into(), key_paths: BTreeMap::new() }
    }

    /// Mirrors [`super::ArchFactsReader::read`]; a step with an ambiguous shard set falls through: #1820.
    pub fn read(&self, model_key: &str) -> Option<ArchFactsRaw> {
        if let Some(rel) = self.key_paths.get(model_key) {
            if let Some(facts) = read_gguf_dir(&self.models_root.join(rel)) {
                return Some(facts);
            }
        }
        if let Some(facts) = read_gguf_dir(&self.models_root.join(model_key)) {
            return Some(facts);
        }
        content_scan_gguf(&self.models_root, model_key, MAX_SCAN_DIRS)
    }
}

fn read_gguf_dir(dir: &Path) -> Option<ArchFactsRaw> {
    let gguf_path = pick_gguf_file(dir)?;
    parse_gguf_header_file(&gguf_path)
}

/// Shard 1 of a split download, else the one file; `mmproj-` projectors are excluded first,
/// or a vision model declines and under-reserves: #1820.
fn pick_gguf_file(dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut candidates: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() && path.extension().is_some_and(|e| e.eq_ignore_ascii_case("gguf")) {
            let is_projector = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.to_ascii_lowercase().starts_with("mmproj-"));
            if !is_projector {
                candidates.push(path);
            }
        }
    }
    match candidates.len() {
        0 => None,
        1 => candidates.into_iter().next(),
        _ => {
            let firsts: Vec<PathBuf> = candidates
                .into_iter()
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .map(|n| n.to_ascii_lowercase().contains("-00001-of-"))
                        .unwrap_or(false)
                })
                .collect();
            match firsts.len() {
                1 => firsts.into_iter().next(),
                _ => None,
            }
        }
    }
}

/// Only when LM Studio's path is wrong: exactly one matching directory, or `None`: #1309.
fn content_scan_gguf(root: &Path, model_key: &str, max_scan_dirs: usize) -> Option<ArchFactsRaw> {
    let wanted = model_name_tokens(model_key);
    if wanted.is_empty() {
        return None;
    }
    let mut matches: Vec<PathBuf> = Vec::new();
    let mut scanned: usize = 0;
    let mut stack: Vec<PathBuf> = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let read = match std::fs::read_dir(&dir) {
            Ok(r) => r,
            Err(_) => continue,
        };
        scanned += 1;
        if scanned > max_scan_dirs {
            eprintln!(
                "darkmux: gguf content-scan exceeded {max_scan_dirs} dirs; \
                 leaving '{model_key}' unresolved for the GGUF header reader"
            );
            return None;
        }
        let mut has_gguf = false;
        for entry in read.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("gguf")) {
                has_gguf = true;
            }
        }
        if has_gguf {
            if let Some(base) = dir.file_name().and_then(|n| n.to_str()) {
                if wanted.is_subset(&tokenize(base)) {
                    matches.push(dir.clone());
                }
            }
        }
    }
    match matches.as_slice() {
        [only] => read_gguf_dir(only),
        _ => None,
    }
}


fn parse_gguf_header_file(path: &Path) -> Option<ArchFactsRaw> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    parse_gguf_header_from_reader(&mut reader)
}

/// Collected by key suffix: GGUF guarantees no KV order and the prefix varies by family.
#[derive(Default)]
struct RawFields {
    /// Presence only: proves a real model header, not four matching magic bytes.
    has_architecture: bool,
    block_count: Option<u64>,
    head_count: Option<u64>,
    head_count_kv: Option<u64>,
    embedding_length: Option<u64>,
    /// Preferred over `embedding_length / head_count` when present.
    key_length: Option<u64>,
}

/// Never reads past the metadata KV block; any short read or ceiling degrades to `None`: #1820.
fn parse_gguf_header_from_reader<R: Read + Seek>(r: &mut R) -> Option<ArchFactsRaw> {
    let mut magic = [0u8; 4];
    r.read_exact(&mut magic).ok()?;
    if &magic != b"GGUF" {
        return None;
    }
    let version = read_u32(r)?;
    if version != 2 && version != 3 {
        // GGUF v1, or an unknown version: refuse rather than guess a layout: #1820.
        return None;
    }
    let _tensor_count = read_u64(r)?; // read to advance the cursor correctly; never used
    let kv_count = read_u64(r)?;
    if kv_count > MAX_KV_COUNT {
        return None;
    }

    let mut fields = RawFields::default();
    for _ in 0..kv_count {
        let key = read_gguf_string_bounded(r, MAX_KEY_LEN)?;
        let value_type = read_u32(r)?;
        match value_type {
            T_STRING => {
                if key == "general.architecture" {
                    let arch = read_gguf_string_bounded(r, MAX_ARCH_STRING_LEN)?;
                    fields.has_architecture = !arch.is_empty();
                } else {
                    skip_gguf_string(r)?;
                }
            }
            T_ARRAY => {
                skip_gguf_array(r)?;
            }
            _ => {
                let value = read_gguf_scalar(r, value_type)?;
                if let Some(value) = value {
                    if key.ends_with(".attention.head_count_kv") {
                        fields.head_count_kv = Some(value);
                    } else if key.ends_with(".attention.head_count") {
                        fields.head_count = Some(value);
                    } else if key.ends_with(".attention.key_length") {
                        fields.key_length = Some(value);
                    } else if key.ends_with(".block_count") {
                        fields.block_count = Some(value);
                    } else if key.ends_with(".embedding_length") {
                        fields.embedding_length = Some(value);
                    }
                }
            }
        }
    }

    if !fields.has_architecture {
        return None;
    }
    let block_count = fields.block_count?;
    let head_count_kv = fields.head_count_kv?;
    let head_dim = match fields.key_length {
        Some(k) => k,
        None => {
            let embedding_length = fields.embedding_length?;
            let head_count = fields.head_count?;
            if head_count == 0 {
                return None;
            }
            embedding_length / head_count
        }
    };

    if block_count == 0
        || block_count > MAX_PLAUSIBLE_COUNT
        || head_count_kv == 0
        || head_count_kv > MAX_PLAUSIBLE_COUNT
        || head_dim == 0
        || head_dim > MAX_PLAUSIBLE_HEAD_DIM
    {
        return None;
    }

    Some(ArchFactsRaw {
        num_hidden_layers: block_count,
        num_key_value_heads: head_count_kv,
        head_dim,
        // No per-layer attention field in GGUF: dense, the documented default: #1820.
        full_attention_layers: block_count,
        // Unused downstream (the KV width is fixed at fp16); 0 is "not derived": #1286.
        quantization_bits: 0,
    })
}

fn read_u32<R: Read>(r: &mut R) -> Option<u32> {
    let mut buf = [0u8; 4];
    r.read_exact(&mut buf).ok()?;
    Some(u32::from_le_bytes(buf))
}

fn read_u64<R: Read>(r: &mut R) -> Option<u64> {
    let mut buf = [0u8; 8];
    r.read_exact(&mut buf).ok()?;
    Some(u64::from_le_bytes(buf))
}

fn read_gguf_string_bounded<R: Read>(r: &mut R, max_len: u64) -> Option<String> {
    let len = read_u64(r)?;
    if len > max_len {
        return None;
    }
    let mut buf = vec![0u8; len as usize];
    r.read_exact(&mut buf).ok()?;
    String::from_utf8(buf).ok()
}

/// Why `seek_relative`, not `seek` (127-150 ms vs 0.9 ms on phi-4, on every poll): #1820, #1286.
fn skip_gguf_string<R: Read + Seek>(r: &mut R) -> Option<()> {
    let len = read_u64(r)?;
    r.seek_relative(i64::try_from(len).ok()?).ok()?;
    Some(())
}

fn skip_gguf_array<R: Read + Seek>(r: &mut R) -> Option<()> {
    let elem_type = read_u32(r)?;
    let len = read_u64(r)?;
    if len > MAX_ARRAY_LEN {
        return None;
    }
    if elem_type == T_STRING {
        for _ in 0..len {
            skip_gguf_string(r)?;
        }
        return Some(());
    }
    if elem_type == T_ARRAY {
        // Nested arrays: no real writer emits one, and guessing a layout is worse: #1820.
        return None;
    }
    let elem_size = scalar_byte_width(elem_type)?;
    let total = elem_size.checked_mul(len)?;
    r.seek_relative(i64::try_from(total).ok()?).ok()?;
    Some(())
}

fn scalar_byte_width(value_type: u32) -> Option<u64> {
    match value_type {
        T_UINT8 | T_INT8 | T_BOOL => Some(1),
        T_UINT16 | T_INT16 => Some(2),
        T_UINT32 | T_INT32 | T_FLOAT32 => Some(4),
        T_UINT64 | T_INT64 | T_FLOAT64 => Some(8),
        _ => None,
    }
}

/// Always consumes the type's width so the cursor stays aligned; `None` for an unknown type code.
fn read_gguf_scalar<R: Read>(r: &mut R, value_type: u32) -> Option<Option<u64>> {
    match value_type {
        T_UINT8 => {
            let mut b = [0u8; 1];
            r.read_exact(&mut b).ok()?;
            Some(Some(b[0] as u64))
        }
        T_INT8 => {
            let mut b = [0u8; 1];
            r.read_exact(&mut b).ok()?;
            Some(Some(b[0] as i8 as i64 as u64))
        }
        T_UINT16 => {
            let mut b = [0u8; 2];
            r.read_exact(&mut b).ok()?;
            Some(Some(u16::from_le_bytes(b) as u64))
        }
        T_INT16 => {
            let mut b = [0u8; 2];
            r.read_exact(&mut b).ok()?;
            Some(Some(i16::from_le_bytes(b) as i64 as u64))
        }
        T_UINT32 => {
            let mut b = [0u8; 4];
            r.read_exact(&mut b).ok()?;
            Some(Some(u32::from_le_bytes(b) as u64))
        }
        T_INT32 => {
            let mut b = [0u8; 4];
            r.read_exact(&mut b).ok()?;
            Some(Some(i32::from_le_bytes(b) as i64 as u64))
        }
        T_FLOAT32 => {
            let mut b = [0u8; 4];
            r.read_exact(&mut b).ok()?;
            Some(None)
        }
        T_BOOL => {
            let mut b = [0u8; 1];
            r.read_exact(&mut b).ok()?;
            Some(None)
        }
        T_UINT64 => {
            let mut b = [0u8; 8];
            r.read_exact(&mut b).ok()?;
            Some(Some(u64::from_le_bytes(b)))
        }
        T_INT64 => {
            let mut b = [0u8; 8];
            r.read_exact(&mut b).ok()?;
            Some(Some(i64::from_le_bytes(b) as u64))
        }
        T_FLOAT64 => {
            let mut b = [0u8; 8];
            r.read_exact(&mut b).ok()?;
            Some(None)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Cursor;
    use std::sync::atomic::{AtomicU64, Ordering};


    enum V {
        Str(&'static str),
        U32(u32),
        F32(f32),
        StrArray(Vec<&'static str>),
        U32Array(Vec<u32>),
    }

    fn write_string(buf: &mut Vec<u8>, s: &str) {
        buf.extend_from_slice(&(s.len() as u64).to_le_bytes());
        buf.extend_from_slice(s.as_bytes());
    }

    fn write_kv(buf: &mut Vec<u8>, key: &str, val: &V) {
        write_string(buf, key);
        match val {
            V::Str(s) => {
                buf.extend_from_slice(&T_STRING.to_le_bytes());
                write_string(buf, s);
            }
            V::U32(v) => {
                buf.extend_from_slice(&T_UINT32.to_le_bytes());
                buf.extend_from_slice(&v.to_le_bytes());
            }
            V::F32(v) => {
                buf.extend_from_slice(&T_FLOAT32.to_le_bytes());
                buf.extend_from_slice(&v.to_le_bytes());
            }
            V::StrArray(items) => {
                buf.extend_from_slice(&T_ARRAY.to_le_bytes());
                buf.extend_from_slice(&T_STRING.to_le_bytes());
                buf.extend_from_slice(&(items.len() as u64).to_le_bytes());
                for it in items {
                    write_string(buf, it);
                }
            }
            V::U32Array(items) => {
                buf.extend_from_slice(&T_ARRAY.to_le_bytes());
                buf.extend_from_slice(&T_UINT32.to_le_bytes());
                buf.extend_from_slice(&(items.len() as u64).to_le_bytes());
                for it in items {
                    buf.extend_from_slice(&it.to_le_bytes());
                }
            }
        }
    }

    fn build_gguf(version: u32, kvs: &[(&str, V)]) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"GGUF");
        buf.extend_from_slice(&version.to_le_bytes());
        buf.extend_from_slice(&0u64.to_le_bytes()); // tensor_count — never read
        buf.extend_from_slice(&(kvs.len() as u64).to_le_bytes());
        for (k, v) in kvs {
            write_kv(&mut buf, k, v);
        }
        buf
    }

    /// The live phi-4 shape (#1819), with both tokenizer arrays so the skip path runs too.
    fn phi4_like_kvs() -> Vec<(&'static str, V)> {
        vec![
            ("general.architecture", V::Str("phi3")),
            ("general.name", V::Str("Phi 4")),
            ("phi3.context_length", V::U32(16384)),
            ("phi3.embedding_length", V::U32(5120)),
            ("phi3.feed_forward_length", V::U32(17920)),
            ("phi3.block_count", V::U32(40)),
            ("phi3.attention.head_count", V::U32(40)),
            ("phi3.attention.head_count_kv", V::U32(10)),
            ("phi3.attention.layer_norm_rms_epsilon", V::F32(0.000_01)),
            ("phi3.rope.dimension_count", V::U32(128)),
            ("tokenizer.ggml.tokens", V::StrArray(vec!["<bos>", "<eos>", "a", "b", "c"])),
            ("tokenizer.ggml.token_type", V::U32Array(vec![1, 1, 1, 1, 1])),
        ]
    }


    #[test]
    fn parses_phi4_like_synthetic_header() {
        // 2 x 40 x 10 x 128 x 2 = 204,800, the fallback constant for this one model: #1819.
        let bytes = build_gguf(3, &phi4_like_kvs());
        let mut cursor = Cursor::new(bytes);
        let facts = parse_gguf_header_from_reader(&mut cursor).expect("parses");
        assert_eq!(facts.num_hidden_layers, 40);
        assert_eq!(facts.num_key_value_heads, 10);
        assert_eq!(facts.head_dim, 128, "derived: embedding_length 5120 / head_count 40");
        assert_eq!(facts.full_attention_layers, 40, "dense default: no layer_types in GGUF");
    }

    #[test]
    fn key_length_field_wins_over_derived_head_dim() {
        let mut kvs = phi4_like_kvs();
        kvs.push(("phi3.attention.key_length", V::U32(256)));
        let bytes = build_gguf(3, &kvs);
        let mut cursor = Cursor::new(bytes);
        let facts = parse_gguf_header_from_reader(&mut cursor).expect("parses");
        assert_eq!(facts.head_dim, 256, "key_length is head_dim directly, preferred over embedding/head_count");
    }

    #[test]
    fn version_2_is_accepted() {
        let bytes = build_gguf(2, &phi4_like_kvs());
        let mut cursor = Cursor::new(bytes);
        assert!(parse_gguf_header_from_reader(&mut cursor).is_some());
    }

    #[test]
    fn version_1_is_none_named_limitation() {
        let bytes = build_gguf(1, &phi4_like_kvs());
        let mut cursor = Cursor::new(bytes);
        assert_eq!(parse_gguf_header_from_reader(&mut cursor), None);
    }

    #[test]
    fn wrong_magic_is_none_not_a_panic() {
        let mut bytes = build_gguf(3, &phi4_like_kvs());
        bytes[0] = b'X';
        let mut cursor = Cursor::new(bytes);
        assert_eq!(parse_gguf_header_from_reader(&mut cursor), None);
    }

    #[test]
    fn empty_file_is_none_not_a_panic() {
        let mut cursor = Cursor::new(Vec::<u8>::new());
        assert_eq!(parse_gguf_header_from_reader(&mut cursor), None);
    }

    #[test]
    fn truncated_mid_key_string_is_none_not_a_panic() {
        // Cuts inside the key-string read: a coarser cut lands in a scalar and missed a mutant: #1820.
        let full = build_gguf(3, &phi4_like_kvs());
        const HEADER_LEN: usize = 4 + 4 + 8 + 8; // magic + version + tensor_count + kv_count
        const KEY_LEN_PREFIX: usize = 8; // the first key's own u64 length prefix
        let cut = HEADER_LEN + KEY_LEN_PREFIX + 3;
        let truncated = full[..cut].to_vec();
        let mut cursor = Cursor::new(truncated);
        assert_eq!(parse_gguf_header_from_reader(&mut cursor), None);
    }

    #[test]
    fn truncated_mid_metadata_is_none_not_a_panic() {
        let bytes = build_gguf(3, &phi4_like_kvs());
        let truncated = bytes[..bytes.len() / 2].to_vec();
        let mut cursor = Cursor::new(truncated);
        assert_eq!(parse_gguf_header_from_reader(&mut cursor), None);
    }

    #[test]
    fn truncated_mid_array_skip_is_none_not_a_panic() {
        // Required fields after a large array, so a cut inside the skip must stop the parse.
        let kvs = vec![
            ("general.architecture", V::Str("phi3")),
            ("tokenizer.ggml.tokens", V::StrArray(vec!["a"; 50])),
            ("phi3.block_count", V::U32(40)),
            ("phi3.attention.head_count", V::U32(40)),
            ("phi3.attention.head_count_kv", V::U32(10)),
            ("phi3.embedding_length", V::U32(5120)),
        ];
        let full = build_gguf(3, &kvs);
        let architecture_only = build_gguf(3, &kvs[..1]);
        let architecture_and_array = build_gguf(3, &kvs[..2]);
        let cut = architecture_only.len()
            + (architecture_and_array.len() - architecture_only.len()) / 2;
        let truncated = full[..cut].to_vec();
        let mut cursor = Cursor::new(truncated);
        assert_eq!(parse_gguf_header_from_reader(&mut cursor), None);
    }

    #[test]
    fn missing_architecture_key_is_none() {
        let kvs = vec![
            ("phi3.block_count", V::U32(40)),
            ("phi3.attention.head_count", V::U32(40)),
            ("phi3.attention.head_count_kv", V::U32(10)),
            ("phi3.embedding_length", V::U32(5120)),
        ];
        let bytes = build_gguf(3, &kvs);
        let mut cursor = Cursor::new(bytes);
        assert_eq!(parse_gguf_header_from_reader(&mut cursor), None);
    }

    #[test]
    fn missing_head_count_kv_is_none() {
        let kvs = vec![
            ("general.architecture", V::Str("phi3")),
            ("phi3.block_count", V::U32(40)),
            ("phi3.attention.head_count", V::U32(40)),
            ("phi3.embedding_length", V::U32(5120)),
        ];
        let bytes = build_gguf(3, &kvs);
        let mut cursor = Cursor::new(bytes);
        assert_eq!(parse_gguf_header_from_reader(&mut cursor), None);
    }

    #[test]
    fn missing_embedding_length_and_key_length_is_none() {
        let kvs = vec![
            ("general.architecture", V::Str("phi3")),
            ("phi3.block_count", V::U32(40)),
            ("phi3.attention.head_count_kv", V::U32(10)),
        ];
        let bytes = build_gguf(3, &kvs);
        let mut cursor = Cursor::new(bytes);
        assert_eq!(parse_gguf_header_from_reader(&mut cursor), None);
    }

    #[test]
    fn implausible_block_count_is_none_never_trusted_blindly() {
        let mut kvs = phi4_like_kvs();
        for kv in kvs.iter_mut() {
            if kv.0 == "phi3.block_count" {
                kv.1 = V::U32(50_000_000);
            }
        }
        let bytes = build_gguf(3, &kvs);
        let mut cursor = Cursor::new(bytes);
        assert_eq!(parse_gguf_header_from_reader(&mut cursor), None);
    }

    #[test]
    fn oversized_kv_count_is_none_without_looping() {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"GGUF");
        buf.extend_from_slice(&3u32.to_le_bytes());
        buf.extend_from_slice(&0u64.to_le_bytes());
        buf.extend_from_slice(&(MAX_KV_COUNT + 1).to_le_bytes());
        // The ceiling must refuse before the loop starts.
        let mut cursor = Cursor::new(buf);
        assert_eq!(parse_gguf_header_from_reader(&mut cursor), None);
    }

    #[test]
    fn empty_architecture_string_is_none() {
        let kvs = vec![
            ("general.architecture", V::Str("")),
            ("phi3.block_count", V::U32(40)),
            ("phi3.attention.head_count", V::U32(40)),
            ("phi3.attention.head_count_kv", V::U32(10)),
            ("phi3.embedding_length", V::U32(5120)),
        ];
        let bytes = build_gguf(3, &kvs);
        let mut cursor = Cursor::new(bytes);
        assert_eq!(parse_gguf_header_from_reader(&mut cursor), None);
    }


    static FIXTURE_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(label: &str) -> Self {
            let n = FIXTURE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("darkmux-gguf-facts-test-{}-{label}-{n}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("create temp fixture root");
            TempRoot(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn write_gguf(&self, rel_dir: &str, filename: &str, bytes: &[u8]) {
            let dir = self.0.join(rel_dir);
            std::fs::create_dir_all(&dir).expect("create fixture subdir");
            std::fs::write(dir.join(filename), bytes).expect("write fixture gguf");
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn valid_bytes() -> Vec<u8> {
        build_gguf(3, &phi4_like_kvs())
    }

    #[test]
    fn read_resolves_via_ls_entry_path() {
        let root = TempRoot::new("ls-entry");
        root.write_gguf("test-pub/phi-4-gguf", "phi-4-Q4_K_M.gguf", &valid_bytes());
        let entries = [json!({
            "modelKey": "lmstudio-community/phi-4-gguf",
            "path": "test-pub/phi-4-gguf",
        })];
        let reader = GgufFactsReader::with_root_and_entries(root.path(), &entries);
        let facts = reader.read("lmstudio-community/phi-4-gguf").expect("resolved via entry path");
        assert_eq!(facts.num_hidden_layers, 40);
    }

    #[test]
    fn read_falls_back_to_model_key_as_dir() {
        let root = TempRoot::new("key-as-dir");
        root.write_gguf("some-model", "weights.gguf", &valid_bytes());
        let reader = GgufFactsReader::with_root(root.path());
        let facts = reader.read("some-model").expect("resolved via modelKey-as-dir");
        assert_eq!(facts.num_key_value_heads, 10);
    }

    #[test]
    fn read_picks_the_first_shard_of_a_split_download() {
        let root = TempRoot::new("split");
        let dir = "split-model";
        root.write_gguf(dir, "split-model-00001-of-00002.gguf", &valid_bytes());
        // An unparseable shard 2 proves shard 1 was picked, not `read_dir` order.
        root.write_gguf(dir, "split-model-00002-of-00002.gguf", b"not a gguf header at all");
        let reader = GgufFactsReader::with_root(root.path());
        let facts = reader.read(dir).expect("resolved via the -00001- shard");
        assert_eq!(facts.num_hidden_layers, 40);
    }

    #[test]
    fn read_declines_ambiguous_multi_file_directory() {
        let root = TempRoot::new("ambiguous");
        let dir = "two-variants";
        root.write_gguf(dir, "variant-a.gguf", &valid_bytes());
        root.write_gguf(dir, "variant-b.gguf", &valid_bytes());
        let reader = GgufFactsReader::with_root(root.path());
        assert_eq!(reader.read(dir), None, "no shard marker to disambiguate — must not guess");
    }

    /// Why: #1820. The projector is unparseable, so picking it would fail loudly.
    #[test]
    fn read_ignores_the_mmproj_sibling_and_measures_the_language_model() {
        let root = TempRoot::new("vision");
        let dir = "gemma-vision-GGUF";
        root.write_gguf(dir, "gemma-vision-Q4_K_M.gguf", &valid_bytes());
        root.write_gguf(dir, "mmproj-gemma-vision-BF16.gguf", b"not a gguf header at all");
        let reader = GgufFactsReader::with_root(root.path());
        let facts = reader.read(dir).expect("the projector must not make this ambiguous");
        assert_eq!(facts.num_hidden_layers, 40);
    }

    #[test]
    fn read_still_declines_when_two_non_projector_variants_remain() {
        let root = TempRoot::new("vision-ambiguous");
        let dir = "two-variants-plus-projector";
        root.write_gguf(dir, "variant-a.gguf", &valid_bytes());
        root.write_gguf(dir, "variant-b.gguf", &valid_bytes());
        root.write_gguf(dir, "mmproj-variant-BF16.gguf", &valid_bytes());
        let reader = GgufFactsReader::with_root(root.path());
        assert_eq!(reader.read(dir), None, "filtering the projector must not resolve a real ambiguity");
    }

    #[test]
    fn read_absent_model_dir_is_none() {
        let root = TempRoot::new("absent");
        let reader = GgufFactsReader::with_root(root.path());
        assert_eq!(reader.read("nobody/no-such-model"), None);
    }

    #[test]
    fn content_scan_resolves_when_reported_path_is_wrong() {
        let root = TempRoot::new("content-scan");
        root.write_gguf(
            "mlx-community/Fake-Devstral-Small-2-2512-4bit",
            "devstral.gguf",
            &valid_bytes(),
        );
        let entries = [json!({
            "modelKey": "mistralai/devstral-small-2-2512",
            "path": "mistralai/devstral-small-2-2512",
        })];
        let reader = GgufFactsReader::with_root_and_entries(root.path(), &entries);
        let reported = root.path().join("mistralai/devstral-small-2-2512");
        assert!(pick_gguf_file(&reported).is_none(), "reported path must not resolve directly");
        let facts = reader
            .read("mistralai/devstral-small-2-2512")
            .expect("content-scan fallback resolves by token superset");
        assert_eq!(facts.num_hidden_layers, 40);
    }

    #[test]
    fn content_scan_ambiguous_directory_match_is_none() {
        let root = TempRoot::new("content-scan-ambiguous");
        root.write_gguf("pub/phi-4", "phi-4.gguf", &valid_bytes());
        root.write_gguf("pub/phi-4-mini", "phi-4-mini.gguf", &valid_bytes());
        let reader = GgufFactsReader::with_root(root.path());
        assert_eq!(reader.read("phi-4"), None, "phi-4 tokens subset BOTH phi-4 and phi-4-mini");
    }

    #[test]
    fn non_gguf_directory_is_none() {
        // An MLX resident's directory must never read as GGUF.
        let root = TempRoot::new("no-gguf");
        std::fs::create_dir_all(root.path().join("mlx-dir")).unwrap();
        std::fs::write(root.path().join("mlx-dir/config.json"), b"{}").unwrap();
        let reader = GgufFactsReader::with_root(root.path());
        assert_eq!(reader.read("mlx-dir"), None);
    }


    /// Ignored by default (a 9 GB local download): `cargo test -p darkmux-profiles --lib`
    /// `gguf_facts::tests::real_phi4 -- --ignored --nocapture`. Why: #1820.
    #[test]
    #[ignore = "requires a real ~/.lmstudio/models/lmstudio-community/phi-4-GGUF/phi-4-Q4_K_M.gguf download"]
    fn real_phi4_gguf_matches_published_architecture() {
        let path = dirs::home_dir()
            .expect("home dir")
            .join(".lmstudio/models/lmstudio-community/phi-4-GGUF/phi-4-Q4_K_M.gguf");
        assert!(path.exists(), "expected the real phi-4 GGUF at {}", path.display());

        let started = std::time::Instant::now();
        let facts = parse_gguf_header_file(&path).expect("parses the real file");
        let elapsed = started.elapsed();

        assert_eq!(facts.num_hidden_layers, 40);
        assert_eq!(facts.num_key_value_heads, 10);
        assert_eq!(facts.head_dim, 128);
        assert_eq!(facts.full_attention_layers, 40);

        let kv_per_token =
            2 * facts.full_attention_layers * facts.num_key_value_heads * facts.head_dim * 2;
        assert_eq!(kv_per_token, 204_800, "must match V1_FALLBACK_KV_BYTES_PER_CTX_TOKEN exactly");

        let file_len = std::fs::metadata(&path).expect("stat").len();
        eprintln!(
            "real phi-4 GGUF ({file_len} bytes on disk): header parsed in {elapsed:?}, \
             producing {facts:?}"
        );
    }
}
