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

/// A server that loaded `dir` as it is now.
fn server(dir: Option<&Path>) -> EngineRecord {
    let record: EngineRecord = serde_json::from_value(serde_json::json!({
        "schema": 1, "endpoint": "tf", "engine": "tensorfold", "model": "m", "n_ctx": 1, "port": 1, "pid": 1, "start_stamp": 1,
        "owner_pid": 1, "argv": [], "log": "l", "started_at_ms": 1, "engine_version": "tensorfold-native 1.2.5",
    }))
    .expect("a record from before `model_dir` still reads");
    EngineRecord { model_dir: dir.map(Path::to_path_buf), model_files: dir.and_then(list), ..record }
}

fn only_the_version() -> ServedModel {
    ServedModel { engine_version: Some("tensorfold-native 1.2.5".into()), ..Default::default() }
}

/// Why: #1257.
#[test]
fn a_server_says_its_version_its_models_quantization_and_which_files_it_read() {
    let dir = tempfile::tempdir().unwrap();
    let model = dir.path().join("model");
    write(&model.join("config.json"), r#"{"quantization": {"bits": 4}}"#);
    write(&model.join("model.safetensors"), "tensors");
    write(&model.join("verified.json"), "the engine's own");
    let got = ServedModel::of(&server(Some(&model)));
    assert_eq!((got.engine_version.as_deref(), got.quant.as_deref()), (Some("tensorfold-native 1.2.5"), Some("4bit")));
    let folder = got.folder.unwrap();
    assert_eq!(folder.files.iter().map(|f| (f.name.as_str(), f.bytes)).collect::<Vec<_>>(), [("config.json", 29), ("model.safetensors", 7)]);

    let meta = std::fs::metadata(model.join("config.json")).unwrap();
    let config = folder.files[0].clone();
    assert_eq!((config.device, config.inode), (meta.dev(), meta.ino()), "which file it is");
    assert_eq!(told_apart(ModelFile { inode: 0, ..config.clone() }), None);
    assert_eq!(told_apart(config.clone()), Some(config));

    let copy = dir.path().join("copy");
    write(&copy.join("config.json"), r#"{"quantization": {"bits": 4}}"#);
    write(&copy.join("model.safetensors"), "TENSORS");
    assert!(folder.could_be(&copy) && !folder.could_be(dir.path()));
    write(&copy.join("model.safetensors"), "other tensors");
    assert!(!folder.could_be(&copy));
    std::fs::remove_dir_all(&model).unwrap();
    assert!(!folder.is_unchanged());
}

/// Why: #1257.
#[test]
fn a_running_servers_files_are_compared_whole_and_a_past_runs_without_what_a_restart_changes() {
    let dir = tempfile::tempdir().unwrap();
    write(&dir.path().join("model.safetensors"), "tensors");
    let today = server(Some(dir.path()));
    let listed = today.model_files.clone().unwrap();
    let after = |change: &dyn Fn(&mut ModelFile)| {
        let mut files = listed.clone();
        change(&mut files[0]);
        let running = EngineRecord { model_files: Some(files.clone()), ..today.clone() };
        let past = ModelFolder { path: dir.path().to_path_buf(), files };
        let kept = past.kept();
        assert!(kept.is_none() || kept.as_ref() == Some(&listed), "what is kept is today's list");
        (ServedModel::of(&running).folder.is_some(), kept.is_some())
    };
    assert_eq!(after(&|_| {}), (true, true));
    assert_eq!(after(&|f| f.device += 1), (false, true), "a restart gives the disk another number");
    assert_eq!(after(&|f| f.changed_ns += 1), (false, true));
    assert_eq!(after(&|f| f.modified_ns += 1), (false, false));
    assert_eq!(after(&|f| f.inode += 1), (false, false));
    assert_eq!(after(&|f| f.bytes += 1), (false, false));
    assert_eq!(after(&|f| f.name.push('x')), (false, false));
}

/// Same names, sizes and times each time, as `rsync -a` leaves them. Why: #1257.
#[test]
fn files_that_only_look_like_the_loaded_ones_are_not_them() {
    let dir = tempfile::tempdir().unwrap();
    let old = UNIX_EPOCH + std::time::Duration::from_secs(5);
    let put = |path: &Path, text: &str| {
        write(path, text);
        std::fs::File::options().append(true).open(path).unwrap().set_modified(old).unwrap();
    };
    let link = |to: &Path, at: &Path| {
        let _ = std::fs::remove_file(at);
        std::os::unix::fs::symlink(to, at).unwrap();
    };
    let build = |name: &str, tensors: &str| {
        let model = dir.path().join(name);
        put(&model.join("config.json"), "{}");
        put(&model.join("model.safetensors"), tensors);
        model
    };
    let (a, b) = (build("a", "tensors"), build("b", "TENSORS"));
    let at = dir.path().join("current");
    let held = |record: &EngineRecord| ServedModel::of(record) != only_the_version();

    link(&a, &at);
    let loaded = server(Some(&at));
    assert!(held(&loaded));
    link(&b, &at);
    assert!(!held(&loaded), "the folder's link moved to another build");
    link(&a, &at);
    assert!(held(&loaded), "and back to the same files");

    let replaced = build("replaced", "tensors");
    let loaded = server(Some(&replaced));
    std::fs::rename(b.join("model.safetensors"), replaced.join("model.safetensors")).unwrap();
    assert!(!held(&loaded), "another file under the same name");

    let written = build("written", "tensors");
    let loaded = server(Some(&written));
    put(&written.join("model.safetensors"), "TENSORS");
    assert!(!held(&loaded), "the same file, written over and its time put back");

    let (one, two) = (dir.path().join("blobs/one"), dir.path().join("blobs/two"));
    put(&one, "tensors");
    put(&two, "TENSORS");
    let snapshot = build("snapshot", "tensors");
    link(&one, &snapshot.join("model.safetensors"));
    let loaded = server(Some(&snapshot));
    link(&two, &snapshot.join("model.safetensors"));
    assert!(!held(&loaded), "a snapshot's link to another blob");
}

#[test]
fn nothing_is_said_of_a_folder_that_is_unknown_empty_or_was_not_listed() {
    let dir = tempfile::tempdir().unwrap();
    write(&dir.path().join("README.md"), "no model");
    assert_eq!(ServedModel::of(&server(None)), only_the_version());
    assert_eq!(ServedModel::of(&server(Some(dir.path()))), only_the_version());
    write(&dir.path().join("config.json"), r#"{"quantization": {"bits": 4}}"#);
    let listed = server(Some(dir.path()));
    assert!(ServedModel::of(&listed).folder.is_some());
    let older = EngineRecord { model_files: None, ..listed.clone() };
    assert_eq!(ServedModel::of(&older), only_the_version(), "a server an older darkmux started");
    let partial: Vec<ModelFile> = serde_json::from_str(r#"[{"name": "config.json", "bytes": 29}]"#).unwrap();
    assert_eq!(ServedModel::of(&EngineRecord { model_files: Some(partial), ..listed }), only_the_version());
}

fn names(dir: &Path) -> Option<Vec<String>> {
    Some(model_files(dir)?.iter().map(|f| rel_path(dir, f)).collect())
}

/// A reader that waits on a pipe fails its test instead of holding it.
fn in_time<T: Send + 'static>(read: impl FnOnce() -> T + Send + 'static) -> T {
    let (done, answer) = std::sync::mpsc::channel();
    std::thread::spawn(move || done.send(read()));
    answer.recv_timeout(std::time::Duration::from_secs(20)).expect("read in time")
}

/// Two links back into the folder doubled the walk at each level. Why: #1257.
#[test]
fn a_walk_ends_whatever_the_folder_holds() {
    let dir = tempfile::tempdir().unwrap();
    let model = dir.path().join("model");
    write(&model.join("sub/model.safetensors"), "t");
    write(&model.join("config.json"), "{}");
    for (to, at) in [(&model, "sub/back"), (&model, "again"), (&model.join("sub"), "a-sub"), (&dir.path().join("nowhere"), "gone")] {
        std::os::unix::fs::symlink(to, model.join(at)).unwrap();
    }
    let of = model.clone();
    assert_eq!(in_time(move || names(&of)).unwrap(), ["a-sub/model.safetensors", "config.json"], "each real folder once, always by the same name");

    let pipe = |at: &Path| assert!(std::process::Command::new("mkfifo").arg(at).status().unwrap().success());
    std::os::unix::fs::symlink("nowhere", model.join("more.safetensors")).unwrap();
    assert_eq!(names(&model), None, "a model file that cannot be read");
    std::fs::remove_file(model.join("more.safetensors")).unwrap();
    std::fs::remove_file(model.join("config.json")).unwrap();
    pipe(&model.join("config.json"));
    let of = model.clone();
    assert_eq!(in_time(move || (names(&of), quant_in(&of))), (None, None), "a pipe never ends");
    let hub = hub(dir.path());
    let main = hub.join("models--mlx-community--Qwen-4bit/refs/main");
    std::fs::remove_file(&main).unwrap();
    pipe(&main);
    assert_eq!(in_time(move || huggingface_folder("mlx-community/Qwen-4bit", Some(&hub))), None);

    let deep = |levels: usize| {
        let root = dir.path().join(format!("deep{levels}"));
        write(&root.join("d/".repeat(levels)).join("model.safetensors"), "t");
        names(&root).is_some()
    };
    assert_eq!((deep(MAX_DEPTH), deep(MAX_DEPTH + 1)), (true, false));
}

#[test]
fn a_folder_of_very_many_files_or_a_huge_config_is_not_read() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..MAX_ENTRIES / 2 {
        std::fs::write(dir.path().join(format!("{i}.txt")), "").unwrap();
    }
    let sub = dir.path().join("sub");
    write(&sub.join("config.json"), "{}");
    for i in 0..MAX_ENTRIES / 2 - 2 {
        std::fs::write(sub.join(format!("{i}.txt")), "").unwrap();
    }
    assert_eq!(names(dir.path()).unwrap(), ["sub/config.json"]);
    std::fs::write(sub.join("one-more.txt"), "").unwrap();
    assert_eq!(names(dir.path()), None);

    let config = std::fs::File::create(sub.join("config.json")).unwrap();
    config.set_len((16 << 20) + 1).unwrap();
    assert_eq!(read_text(&sub.join("config.json")), None);
    config.set_len(1).unwrap();
    assert!(read_text(&sub.join("config.json")).is_some());
}
