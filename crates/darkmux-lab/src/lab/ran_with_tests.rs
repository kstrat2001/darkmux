use super::*;
use darkmux_crew::dispatch::CompactionDispatchArgs;
use darkmux_crew::dispatch_record::ModelWindow;
use darkmux_profiles::engine::model_folder::{ModelFile, ModelFolder, ServedModel};
use serde_json::json;

fn recorded() -> DispatchRecord {
    DispatchRecord {
        request: CallRequest {
            known: true,
            max_tokens: Some(32000),
            temperature: Some(0.2),
            reasoning_checkpoint_interval: Some(1000),
            ..Default::default()
        },
        models: vec![
            ModelWindow { seat: ModelSeat::Primary, model: "darkmux:big".into(), n_ctx: Some(131072), from: WindowFrom::Engine },
            ModelWindow { seat: ModelSeat::Compactor, model: "small".into(), n_ctx: None, from: WindowFrom::Profile },
        ],
        compaction: Some(CompactionDispatchArgs {
            threshold_ratio: Some(0.35),
            custom_instructions: Some("keep the plan".into()),
            bail_after_compactions: Some(5),
            ..Default::default()
        }),
        compaction_trigger: Some(45875),
        engine: Some(darkmux_types::ManagedBackend::Tensorfold),
        engine_args: Some(vec!["--flash-attn".into()]),
        served: Some(ServedModel {
            engine_version: Some("tensorfold-native 1.2.5".into()),
            quant: Some("4bit".into()),
            folder: Some(ModelFolder {
                path: "/models/m".into(),
                files: vec![ModelFile { name: "model.safetensors".into(), bytes: 7, device: 1, inode: 2, modified_ns: 9, changed_ns: 9 }],
            }),
        }),
        ..Default::default()
    }
}

pub(crate) fn recorded_killed() -> Option<Box<DispatchRecord>> {
    Some(Box::new(DispatchRecord { killed_by: Some(darkmux_flow::payload::KilledBy::MemoryLimit), ..recorded() }))
}

/// Why: #3395, #1257.
#[test]
fn a_manifest_says_what_the_dispatch_ran_with() {
    let got = serde_json::to_value(RanWith::of(&recorded())).unwrap();
    assert_eq!(
        got,
        json!({
            "models": [
                { "seat": "primary", "model": "darkmux:big", "n_ctx": 131072, "n_ctx_from": "engine" },
                { "seat": "compactor", "model": "small" },
            ],
            "request": { "max_tokens": 32000, "temperature": 0.2, "reasoning_checkpoint_interval": 1000 },
            "compaction": {
                "trigger_tokens": 45875, "threshold_ratio": 0.35, "strategy": "narrative", "bail_after": 5,
                "custom_instructions_sha256": darkmux_types::sha256::hex(b"keep the plan"),
            },
            "engine": "tensorfold",
            "engine_args": ["--flash-attn"],
            "served": { "engine_version": "tensorfold-native 1.2.5", "quant": "4bit",
                "folder": { "path": "/models/m", "files": [{ "name": "model.safetensors", "bytes": 7, "device": 1, "inode": 2, "modified_ns": 9, "changed_ns": 9 }] } },
        })
    );
    let back: RanWith = serde_json::from_value(got).unwrap();
    assert_eq!(back, RanWith::of(&recorded()));
    assert_eq!((back.n_ctx_of(ModelSeat::Primary), back.n_ctx_of(ModelSeat::Compactor)), (Some(131072), None));
}

#[test]
fn a_request_nothing_described_is_absent_not_empty() {
    let r = DispatchRecord { request: CallRequest { known: false, max_tokens: Some(1), ..Default::default() }, ..recorded() };
    assert_eq!(RanWith::of(&r).request, None);
}

/// Not even a hash of one: whoever knows an id could look it up. Why: #3320.
#[test]
fn hardware_is_read_from_the_platform_and_holds_no_id_of_the_machine() {
    let fake = |uid: Option<&str>| darkmux_platform::FakePlatform { machine_uid: uid.map(str::to_string), ..Default::default() };
    assert_eq!(RunHardware::of(&fake(Some("UID-1"))), RunHardware::of(&fake(None)));
}
