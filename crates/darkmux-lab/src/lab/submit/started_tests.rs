use super::super::ran::{READ_AT_SUBMIT, STATED};
use super::super::tests::{bench, registry_of, Bench};
use super::super::*;
use darkmux_profiles::engine::flint::Rec;
use darkmux_profiles::engine::model_folder::{ModelFile, ModelFolder};
use darkmux_types::ManagedBackend::{Flint, Lmstudio, Tensorfold};

const VERSION: &str = "tensorfold-native 1.2.5";

/// `["engine", "engineVersion", "quant", a weights hash]`.
fn facts(run: &Value) -> Value {
    let s = &run["stack"];
    json!([s["engine"], s["engineVersion"], s["quant"], s["weightsHash"].is_string()])
}

/// A model folder older than the bench's runs.
fn folder(b: &Bench, name: &str, config: &str) -> PathBuf {
    let dir = b.root.path().join("models").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.json"), config).unwrap();
    std::fs::write(dir.join("model.safetensors"), name).unwrap();
    dir
}

const FOUR_BIT: &str = r#"{"quantization": {"bits": 4, "group_size": 64}}"#;
const UNNAMED: &str = r#"{"quantization_config": {"quant_method": "modelopt"}}"#;

fn recorded(dir: &Path, quant: Option<&str>) -> Value {
    recorded_as(dir, quant, |_| {})
}

/// As `dir` was at the run: today's files, each changed by `then`.
fn recorded_as(dir: &Path, quant: Option<&str>, then: impl FnMut(&mut ModelFile)) -> Value {
    let mut folder = ModelFolder { path: dir.to_path_buf(), files: darkmux_profiles::engine::model_folder::list(dir).unwrap() };
    folder.files.iter_mut().for_each(then);
    json!({ "ran_with": { "engine": "tensorfold", "served": { "engine_version": VERSION, "quant": quant, "folder": folder } } })
}

fn submit(b: &Bench, machine: &Machine, run: String, stated: &Stated) -> (Value, String) {
    let (built, _) = b.gather(machine, &[run], stated).unwrap();
    (built.bundle["runs"][0].clone(), built.notes.join("\n"))
}

fn hash_of(dir: &Path) -> Value {
    let files: Vec<(String, String)> = model_files(dir).unwrap().iter().map(|f| (rel_path(dir, f), sha256::file_hex(f).unwrap())).collect();
    json!(weights_hash_of(&files).unwrap())
}

/// Why: #1257.
#[test]
fn a_run_on_a_server_darkmux_started_has_the_facts_of_the_folder_it_served() {
    let b = bench();
    let dir = folder(&b, "tf", FOUR_BIT);
    // LM Studio lists a model of the same name in another folder.
    let machine = b.machine(Some(darkmux_profiles::engine::ModelProvenance { quant: Some("8bit".into()), ..b.provenance() }));
    let (run, notes) = submit(&b, &machine, b.run("r", "darkmux:m1", recorded(&dir, Some("4bit"))), &Stated::default());
    assert_eq!(facts(&run), json!(["Tensorfold", VERSION, "4bit", true]));
    assert_eq!((&run["stack"]["weightsHash"], &run["stack"]["engineBackend"]), (&hash_of(&dir), &Value::Null));
    assert_eq!(run[READ_AT_SUBMIT], json!(["weightsHash"]), "the run recorded the rest");
    assert!(!run.to_string().contains(b.root.path().to_str().unwrap()), "{run}");
    assert!(!run.to_string().contains("modified_ns") && !run.to_string().contains("inode") && !run.to_string().contains("\"files\""), "{run}");
    assert!(!notes.contains(dir.to_str().unwrap()), "{notes}");
}

#[test]
fn files_changed_since_the_run_started_are_not_its_weights() {
    let b = bench();
    let dir = folder(&b, "tf", FOUR_BIT);
    let run = b.run("r", "darkmux:m1", recorded(&dir, Some("4bit")));
    std::fs::write(dir.join("model.safetensors"), "other weights").unwrap();
    let (got, notes) = submit(&b, &b.machine(Some(b.provenance())), run.clone(), &Stated::default());
    assert_eq!(facts(&got), json!(["Tensorfold", VERSION, "4bit", false]));
    let (_, said) = b.gather(&b.machine(None), std::slice::from_ref(&run), &Stated::default()).unwrap();
    assert_eq!(said, Vec::<String>::new(), "and no minute is spent to hash them");
    assert_eq!(got[READ_AT_SUBMIT], json!([]));
    assert!(notes.contains("not the ones the run was served from") && notes.contains("--weights-dir"), "{notes}");

    let other = Stated { weights_dir: Some(b.weights.clone()), ..Default::default() };
    let e = b.gather(&b.machine(None), std::slice::from_ref(&run), &other).unwrap_err().to_string();
    assert!(e.contains("r: --weights-dir") && e.contains("names or sizes"), "{e}");
    let copy = folder(&b, "cp", FOUR_BIT);
    std::fs::write(copy.join("model.safetensors"), "tf").unwrap();
    let (got, _) = submit(&b, &b.machine(None), run, &Stated { weights_dir: Some(copy), ..Default::default() });
    assert_eq!((got["stack"]["weightsHash"].is_string(), &got[STATED]), (true, &json!(["weightsHash"])));
}

/// Today's profile lists both names, and the run itself says which engine served it. Why: #3397.
#[test]
fn a_run_that_recorded_its_engine_is_not_refused_for_what_todays_profile_lists() {
    let b = bench();
    let mut both = b.machine(Some(b.provenance()));
    both.registry = registry_of(json!({ "id": "m1", "n_ctx": 1 }));
    let peers = serde_json::from_value(json!({ "id": "darkmux:m1", "endpoint": "studio" })).unwrap();
    both.registry.as_mut().unwrap().profiles.get_mut("p").unwrap().models.push(peers);
    let on = |run: &str, flag| b.gather(&both, &[run.to_string()], &Stated { hardware: flag, ..Default::default() }).map_err(|e| e.to_string());
    let old = b.run("old", "darkmux:m1", json!({}));
    assert!(on(&old, None).err().unwrap().contains("more than one model"));
    let recorded = b.run("lms", "darkmux:m1", json!({ "ran_with": { "engine": "lmstudio" } }));
    let (built, _) = on(&recorded, None).unwrap();
    assert_eq!(built.bundle["runs"][0]["stack"]["engine"], "LM Studio");
    assert!(!built.notes.join("\n").contains("as of today's profile"), "{:?}", built.notes);
    assert!(on(&recorded, Some(darkmux_types::Hardware::Unknown)).err().unwrap().contains("contradicts"));
}

/// Why: #1257.
#[test]
fn todays_folder_is_read_only_for_a_run_that_recorded_no_server() {
    let b = bench();
    let dir = folder(&b, "tf", FOUR_BIT);
    let on = |name: &str, endpoint: &str, ran: Value| {
        let mut m = b.machine(None);
        m.registry = registry_of(json!({ "id": "m1", "n_ctx": 1, "endpoint": endpoint }));
        let dir = dir.clone();
        m.folder_of = Box::new(move |_, id| (id == "m1").then_some(dir.clone()));
        submit(&b, &m, b.run(name, "darkmux:m1", json!({ "ran_with": ran })), &Stated::default()).0
    };
    let no_folder = json!({ "engine": "tensorfold", "served": { "engine_version": VERSION } });
    assert_eq!(facts(&on("no-folder", "tf", no_folder)), json!(["Tensorfold", VERSION, null, false]));
    let engine_only = json!({ "engine": "tensorfold" });
    assert_eq!(facts(&on("engine-only", "tf", engine_only.clone())), json!(["Tensorfold", null, "4bit", true]));
    assert_eq!(facts(&on("moved", "fl", engine_only)), json!(["Tensorfold", null, null, false]), "another engine serves it today");
}

/// A hash takes a minute, and the files can change under it. Why: #1257.
/// The disk's number is another one after each start of the Mac. Why: #1257.
#[test]
fn a_restart_of_the_mac_costs_a_run_no_hash() {
    let b = bench();
    let dir = folder(&b, "tf", FOUR_BIT);
    let hash = |then: fn(&mut ModelFile)| {
        let (run, _) = submit(&b, &b.machine(None), b.run("r", "darkmux:m1", recorded_as(&dir, None, then)), &Stated::default());
        run["stack"]["weightsHash"].clone()
    };
    assert_eq!(hash(|f| f.device += 1), hash_of(&dir));
    assert_eq!(hash(|f| f.changed_ns += 1), hash_of(&dir));
    assert_eq!(hash(|f| f.modified_ns += 1), Value::Null);
    assert_eq!(hash(|f| f.inode += 1), Value::Null);
}

/// The second run's files are hashed again, not given what was read while they changed. Why: #1257.
#[test]
fn files_changed_while_they_are_hashed_have_no_hash() {
    let b = bench();
    let dir = folder(&b, "tf", FOUR_BIT);
    let runs = [b.run("r", "darkmux:m1", recorded(&dir, Some("4bit"))), b.run("s", "darkmux:m1", recorded(&dir, Some("4bit")))];
    let weights = dir.join("model.safetensors");
    let old = std::fs::metadata(&weights).unwrap().modified().unwrap();
    let mut hashings = 0;
    let mut on_hashing = |said: &str| {
        hashings += usize::from(said.starts_with("Hashing"));
        if hashings == 1 {
            std::fs::write(&weights, "tf").unwrap();
            std::fs::File::options().append(true).open(&weights).unwrap().set_modified(old).unwrap();
        }
    };
    let built = gather_on(&b.machine(None), &runs, &Stated::default(), &b.flows, &mut on_hashing).unwrap();
    assert_eq!(facts(&built.bundle["runs"][0]), json!(["Tensorfold", VERSION, "4bit", false]), "only the change time tells");
    assert_eq!((hashings, &built.bundle["runs"][1]["stack"]["weightsHash"]), (2, &hash_of(&dir)));
}

/// One run's weights never cost the others their submit. Why: #1257.
#[test]
fn weights_that_are_listed_but_cannot_be_read_are_null_with_a_note() {
    let b = bench();
    let gone = b.root.path().join("gone");
    std::fs::create_dir(&gone).unwrap();
    std::os::unix::fs::symlink("no-such-blob", gone.join("model.safetensors")).unwrap();
    let listed = darkmux_profiles::engine::ModelProvenance { weights_path: Some(gone.clone()), ..b.provenance() };
    let on_lmstudio = b.run("lms", "darkmux:m1", json!({}));
    let (run, notes) = submit(&b, &b.machine(Some(listed)), on_lmstudio.clone(), &Stated::default());
    assert_eq!((&run["stack"]["engine"], &run["stack"]["weightsHash"]), (&json!("LM Studio"), &Value::Null));
    assert!(notes.contains("the weights could not be read") && notes.contains("--weights-dir"), "{notes}");
    let typed = Stated { weights_dir: Some(gone), ..Default::default() };
    let e = b.gather(&b.machine(None), &[on_lmstudio], &typed).unwrap_err().to_string();
    assert!(e.contains("no weights found"), "a folder the submitter typed is theirs to correct: {e}");
}

#[test]
fn todays_folder_is_where_each_engine_keeps_the_model() {
    let b = bench();
    let data = b.root.path().join("rec");
    let pulled = data.join("models/flint");
    std::fs::create_dir_all(&pulled).unwrap();
    std::fs::write(pulled.join("flint-int4.json"), "{}").unwrap();
    let rec = Rec::at("rec", Some(data));
    let model = b.weights.to_str().unwrap();
    assert_eq!(started::folder_today(&rec, Tensorfold, model), Some(b.weights.clone()));
    assert_eq!(started::folder_today(&rec, Flint, "flint-int4"), Some(pulled));
    assert_eq!(started::folder_today(&rec, Flint, "flint-int8"), None);
    assert_eq!(started::folder_today(&rec, Lmstudio, model), None);
}

/// LM Studio's word for the quantization holds only for the same folder. Why: #1257.
#[test]
fn a_quantization_the_folder_does_not_name_is_lm_studios_for_that_folder_or_null() {
    let b = bench();
    let dir = folder(&b, "tf", UNNAMED);
    let run = b.run("r", "darkmux:m1", recorded(&dir, None));
    let listing = |path: PathBuf| {
        b.machine(Some(darkmux_profiles::engine::ModelProvenance { quant: Some("NVFP4".into()), weights_path: Some(path), ..b.provenance() }))
    };
    let link = b.root.path().join("link");
    std::os::unix::fs::symlink(&dir, &link).unwrap();
    let (same, _) = submit(&b, &listing(link), run.clone(), &Stated::default());
    assert_eq!((facts(&same), &same[READ_AT_SUBMIT]), (json!(["Tensorfold", VERSION, "NVFP4", true]), &json!(["quant", "weightsHash"])));
    let (other, notes) = submit(&b, &listing(b.weights.clone()), run, &Stated::default());
    assert_eq!(facts(&other), json!(["Tensorfold", VERSION, null, true]));
    assert!(notes.contains("quantization unknown (pass --engine Tensorfold --quant <its quantization>)"), "{notes}");
}

#[test]
fn what_the_run_recorded_of_its_server_cannot_be_typed_otherwise() {
    let b = bench();
    let dir = folder(&b, "tf", FOUR_BIT);
    let run = b.run("r", "darkmux:m1", recorded(&dir, Some("4bit")));
    let typed = |version: &str, quant: &str| Stated {
        engine: Some("Tensorfold".into()),
        engine_version: Some(version.into()),
        quant: Some(quant.into()),
        ..Default::default()
    };
    let err = |s: &Stated| b.gather(&b.machine(None), std::slice::from_ref(&run), s).unwrap_err().to_string();
    let e = err(&typed("1.2.4", "4bit"));
    assert!(e.contains("r: --engine-version 1.2.4") && e.contains(VERSION), "{e}");
    let e = err(&typed("1.2.5", "8bit"));
    assert!(e.contains("r: --quant 8bit") && e.contains("4bit"), "{e}");
    let (same, _) = submit(&b, &b.machine(None), run.clone(), &typed("v1.2.5", "4BIT"));
    assert_eq!(same[STATED], json!(["engine", "engineVersion", "quant"]));
    let e = err(&typed("rec 1.2.5", "4bit"));
    assert!(e.contains("r: --engine-version rec 1.2.5"), "{e}");
    let engine_only = Stated { engine: Some("Tensorfold".into()), ..Default::default() };
    let (kept, _) = submit(&b, &b.machine(None), run.clone(), &engine_only);
    assert_eq!(facts(&kept), json!(["Tensorfold", VERSION, "4bit", true]), "naming the engine drops nothing the run recorded");
}

#[test]
fn a_version_or_quantization_no_engine_writes_is_left_out() {
    let b = bench();
    let dir = folder(&b, "tf", FOUR_BIT);
    let mut edited = recorded(&dir, Some("see  http://x.example"));
    edited["ran_with"]["served"]["engine_version"] = json!("call me at Acme");
    let (run, notes) = submit(&b, &b.machine(None), b.run("r", "darkmux:m1", edited), &Stated::default());
    assert_eq!(facts(&run), json!(["Tensorfold", null, null, true]));
    assert!(notes.contains("engineVersion") && notes.contains("quant "), "{notes}");
}

fn on_endpoint(endpoint: Value) -> Value {
    json!({ "model_hardware": [{ "model": "m1", "from": "managed", "hardware": "submitting-machine", "endpoint": endpoint }] })
}

/// 5.16.2 sent LM Studio's facts for these. Why: #1257.
#[test]
fn an_older_run_on_such_a_server_is_read_from_the_folder_todays_profile_names() {
    let b = bench();
    let dir = folder(&b, "tf", FOUR_BIT);
    let machine = |folder: Option<PathBuf>| {
        let mut m = b.machine(Some(b.provenance()));
        m.registry = registry_of(json!({ "id": "m1", "n_ctx": 1, "endpoint": "tf" }));
        m.folder_of = Box::new(move |engine, id| folder.clone().filter(|_| engine == Tensorfold && id == "m1"));
        m
    };
    let (run, notes) = submit(&b, &machine(Some(dir.clone())), b.run("r", "darkmux:m1", on_endpoint(json!("tf"))), &Stated::default());
    assert_eq!(facts(&run), json!(["Tensorfold", null, "4bit", true]));
    assert_eq!((&run["stack"]["weightsHash"], &run["stack"]["engineBackend"]), (&hash_of(&dir), &Value::Null));
    assert!(notes.contains("the run did not record its engine, so its engine, quantization and weights are as of now"), "{notes}");

    let unproved = |m: &Machine, run: &str| {
        let (run, notes) = submit(&b, m, run.to_string(), &Stated::default());
        assert_eq!(facts(&run), json!(["Tensorfold", null, null, false]), "LM Studio lists a model of this name, which is not proof");
        assert!(notes.contains("weights unknown (pass --weights-dir)") && notes.contains("--quant"), "{notes}");
    };
    let old = b.run("old", "darkmux:m1", on_endpoint(json!("tf")));
    unproved(&machine(None), &old);
    unproved(&machine(Some(b.root.path().join("no-model-here"))), &old);
    let before = b.run("before", "darkmux:m1", json!({}));
    unproved(&machine(None), &before);

    let changed = std::fs::File::options().append(true).open(dir.join("config.json")).unwrap();
    changed.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_millis(b.start + 1000)).unwrap();
    let (run, notes) = submit(&b, &machine(Some(dir)), old, &Stated::default());
    assert_eq!(facts(&run), json!(["Tensorfold", null, null, false]));
    assert!(notes.contains("the weights changed after the run"), "{notes}");
}

/// A managed Flint server answers to `flint`, and its folder is named by the model's own id.
#[test]
fn an_older_flint_run_is_read_by_its_models_id() {
    let b = bench();
    let dir = folder(&b, "fl", FOUR_BIT);
    let mut m = b.machine(None);
    m.registry = registry_of(json!({ "id": "flint-int4", "n_ctx": 1, "endpoint": "fl" }));
    m.folder_of = Box::new(move |engine, id| (engine == Flint && id == "flint-int4").then_some(dir.clone()));
    let entry = json!({ "model_hardware": [{ "model": "flint-int4", "from": "managed", "endpoint": "fl" }] });
    for (name, extra) in [("snapshot", entry), ("before", json!({}))] {
        let (run, _) = submit(&b, &m, b.run(name, "flint", extra), &Stated::default());
        assert_eq!(facts(&run), json!(["Flint", null, "4bit", true]), "{name}");
    }
}

/// Why: #1257.
#[test]
fn lm_studio_is_read_for_an_older_run_only_when_nothing_says_another_engine_served_it() {
    let b = bench();
    let lmstudio = json!(["LM Studio", "mlx-llm 1.13.1", "4bit", true]);
    let unknown = json!([null, null, null, false]);
    let on = |name: &str, endpoint: Value, today: Value| {
        let mut m = b.machine(Some(b.provenance()));
        m.registry = registry_of(today);
        m.registry.as_mut().unwrap().endpoints.insert("lms".into(), serde_json::from_value(json!({ "managed": "lmstudio" })).unwrap());
        let extra = if endpoint == json!("before the snapshot") { json!({}) } else { on_endpoint(endpoint) };
        submit(&b, &m, b.run(name, "darkmux:m1", extra), &Stated::default())
    };
    let plain = json!({ "id": "m1", "n_ctx": 1 });
    assert_eq!(facts(&on("none", Value::Null, plain.clone()).0), lmstudio, "a managed model with no endpoint is LM Studio's");
    assert_eq!(facts(&on("lms", json!("lms"), plain.clone()).0), lmstudio, "today's profile says that endpoint is LM Studio");
    let (gone, notes) = on("gone", json!("gone"), plain.clone());
    assert_eq!(facts(&gone), unknown);
    assert!(notes.contains("endpoint the run names is not in today's profiles") && notes.contains("--engine"), "{notes}");
    assert_eq!(facts(&on("url", json!("studio"), plain.clone()).0), unknown);
    assert_eq!(facts(&on("before", json!("before the snapshot"), plain).0), lmstudio);

    assert_eq!(facts(&on("moved", json!("before the snapshot"), json!({ "id": "m1", "n_ctx": 1, "endpoint": "studio" })).0), lmstudio, "a model moved since says nothing of it");

    let typed = Stated { engine: Some("LM Studio".into()), quant: Some("4bit".into()), ..Default::default() };
    let mut m = b.machine(Some(b.provenance()));
    m.registry = registry_of(json!({ "id": "m1", "n_ctx": 1, "endpoint": "tf" }));
    let dir = folder(&b, "tf", FOUR_BIT);
    m.folder_of = Box::new(move |_, _| Some(dir.clone()));
    let called = json!({ "model_hardware": [{ "model": "m1", "from": "endpoint", "endpoint": "gone", "hardware": "submitting-machine" }] });
    let (run, _) = submit(&b, &m, b.run("called", "m1", called), &Stated::default());
    assert_eq!(facts(&run), unknown, "darkmux started no server for it, whatever today's profile says");
    let elsewhere = Stated { hardware: Some(darkmux_types::Hardware::Unknown), ..Default::default() };
    let (run, _) = submit(&b, &m, b.run("elsewhere", "m1", json!({})), &elsewhere);
    assert_eq!(facts(&run), unknown, "the user says another machine served it");
    let (run, _) = submit(&b, &m, b.run("typed", "darkmux:m1", on_endpoint(json!("tf"))), &typed);
    assert_eq!(facts(&run), json!(["LM Studio", null, "4bit", false]), "the user says who served it");
}
