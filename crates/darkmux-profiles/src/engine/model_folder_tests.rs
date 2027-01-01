use super::*;
use darkmux_types::engine_record::EngineRecord;
use std::ffi::OsString;

const MAIN: &str = "38740b847e4cb78f352aba30aa41c76e08e6eb46";

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A cache as Hugging Face lays it out: two revisions, `main` naming the first.
fn hub(root: &Path) -> PathBuf {
    let repo = root.join("hub").join("models--mlx-community--Qwen-4bit");
    write(&repo.join("refs/main"), &format!("{MAIN}\n"));
    write(&repo.join("snapshots").join(MAIN).join("config.json"), "{}");
    write(&repo.join("snapshots").join("b".repeat(40)).join("config.json"), "{}");
    root.join("hub")
}

/// Why: #1257. Seen of `tensorfold-native serve` 1.2.5.
#[test]
fn tensorfold_serves_the_main_revision_of_the_cache_and_nothing_else_is_guessed() {
    let dir = tempfile::tempdir().unwrap();
    let hub = hub(dir.path());
    let repo = hub.join("models--mlx-community--Qwen-4bit");
    let at = |id: &str| huggingface_folder(id, Some(&hub));
    assert_eq!(at("mlx-community/Qwen-4bit"), Some(repo.join("snapshots").join(MAIN)));
    let folder = repo.join("snapshots").join("b".repeat(40));
    assert_eq!(at(folder.to_str().unwrap()), Some(folder), "a folder is itself");
    for id in ["mlx-community/Other", "Qwen-4bit", "mlx-community/Qwen-4bit/", "../mlx-community/Qwen-4bit", "./Qwen-4bit", "/no/such/folder", "mlx-community/..", ""] {
        assert_eq!(at(id), None, "{id}");
    }
    assert_eq!(huggingface_folder("mlx-community/Qwen-4bit", None), None);
    std::fs::create_dir_all(repo.join("snapshots/cccc")).unwrap();
    for said in ["..", "cccc", &"c".repeat(40)] {
        write(&repo.join("refs/main"), said);
        assert_eq!(at("mlx-community/Qwen-4bit"), None, "{said}");
    }
    std::fs::remove_file(repo.join("refs/main")).unwrap();
    assert_eq!(at("mlx-community/Qwen-4bit"), None, "the engine refuses a repo with no `main`, even with one revision");
}

#[test]
fn the_cache_is_found_as_the_engine_finds_it() {
    let with = |vars: &[(&str, &str)]| {
        let vars: Vec<(String, OsString)> = vars.iter().map(|(k, v)| (k.to_string(), v.into())).collect();
        huggingface_hub(|k| vars.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()), Some("/home/u".into()))
    };
    assert_eq!(with(&[("XDG_CACHE_HOME", "/xdg")]), Some("/home/u/.cache/huggingface/hub".into()));
    assert_eq!(with(&[("HF_HOME", "/hf")]), Some("/hf/hub".into()));
    assert_eq!(with(&[("HF_HOME", "/hf"), ("HF_HUB_CACHE", "/cache")]), Some("/cache".into()));
    assert_eq!((with(&[("HF_HUB_CACHE", "")]), with(&[("HF_HOME", "")]), with(&[("HF_HOME", "hf")])), (None, None, None));
    assert_eq!(huggingface_hub(|_| None, None), None);
}

/// The spellings LM Studio's own index gives these configs. Why: #1257.
#[test]
fn a_quantization_is_spelled_as_lm_studio_spells_it() {
    let dir = tempfile::tempdir().unwrap();
    let of = |config: &str| {
        write(&dir.path().join("config.json"), config);
        quant_in(dir.path())
    };
    let some = |s: &str| Some(s.to_string());
    assert_eq!(of(r#"{"quantization": {"group_size": 64, "bits": 4, "mode": "affine"}}"#), some("4bit"));
    assert_eq!(of(r#"{"quantization": {"bits": 8, "group_size": 64, "model.layers.0.mlp": {"bits": 4}}}"#), some("8bit"));
    assert_eq!(of(r#"{"quantization": {"group_size": 32, "bits": 4, "mode": "mxfp4"}}"#), some("MXFP4"));
    for unnamed in [
        r#"{"quantization": {"group_size": 32, "bits": 8, "mode": "mxfp8"}}"#,
        r#"{"quantization": {"bits": 4, "mode": null}}"#,
        r#"{"quantization_config": {"quant_method": "modelopt", "quant_algo": "MIXED_PRECISION"}}"#,
        r#"{"dtype": "bfloat16"}"#,
        "not json",
    ] {
        assert_eq!(of(unnamed), None, "{unnamed}");
    }
    assert_eq!(quant_in(Path::new("/no/such/folder")), None);
}

fn served(dir: Option<&Path>, started_at_ms: u64) -> ServedModel {
    let record: EngineRecord = serde_json::from_value(serde_json::json!({
        "schema": 1, "endpoint": "tf", "engine": "tensorfold", "model": "m", "n_ctx": 1, "port": 1, "pid": 1, "start_stamp": 1,
        "owner_pid": 1, "argv": [], "log": "l", "started_at_ms": started_at_ms, "engine_version": "tensorfold-native 1.2.5",
    }))
    .expect("a record from before `model_dir` still reads");
    ServedModel::of(&EngineRecord { model_dir: dir.map(Path::to_path_buf), ..record })
}

/// Why: #1257.
#[test]
fn a_server_says_its_version_its_models_quantization_and_which_files_it_read() {
    let dir = tempfile::tempdir().unwrap();
    let model = dir.path().join("model");
    write(&model.join("config.json"), r#"{"quantization": {"bits": 4}}"#);
    write(&model.join("model.safetensors"), "tensors");
    write(&model.join("verified.json"), "the engine's own");
    let got = served(Some(&model), u64::MAX);
    assert_eq!((got.engine_version.as_deref(), got.quant.as_deref()), (Some("tensorfold-native 1.2.5"), Some("4bit")));
    let folder = got.folder.unwrap();
    assert_eq!(folder.files.iter().map(|f| (f.name.as_str(), f.bytes)).collect::<Vec<_>>(), [("config.json", 29), ("model.safetensors", 7)]);
    assert!(folder.is_unchanged());

    let copy = dir.path().join("copy");
    write(&copy.join("config.json"), r#"{"quantization": {"bits": 4}}"#);
    write(&copy.join("model.safetensors"), "TENSORS");
    assert!(folder.could_be(&copy) && !folder.could_be(dir.path()));
    write(&copy.join("model.safetensors"), "other tensors");
    assert!(!folder.could_be(&copy));

    let file = std::fs::File::options().append(true).open(model.join("model.safetensors")).unwrap();
    file.set_modified(UNIX_EPOCH + std::time::Duration::from_secs(5)).unwrap();
    assert!(!folder.is_unchanged(), "a file written again with the same size");
    std::fs::remove_dir_all(&model).unwrap();
    assert!(!folder.is_unchanged());
}

#[test]
fn nothing_is_said_of_a_folder_that_is_unknown_empty_or_changed_since_the_server_started() {
    let dir = tempfile::tempdir().unwrap();
    write(&dir.path().join("README.md"), "no model");
    let unknown = ServedModel { engine_version: Some("tensorfold-native 1.2.5".into()), ..Default::default() };
    assert_eq!(served(None, u64::MAX), unknown);
    assert_eq!(served(Some(dir.path()), u64::MAX), unknown);
    write(&dir.path().join("config.json"), r#"{"quantization": {"bits": 4}}"#);
    let written = mtime_ms(&dir.path().join("config.json")).unwrap();
    assert!(served(Some(dir.path()), written).folder.is_some());
    assert_eq!(served(Some(dir.path()), written - 1), unknown);
}
