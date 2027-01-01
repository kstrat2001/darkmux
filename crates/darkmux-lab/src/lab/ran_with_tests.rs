use super::*;
use darkmux_crew::dispatch::CompactionDispatchArgs;
use darkmux_crew::dispatch_record::ModelWindow;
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
        engine_args: Some(vec!["--flash-attn".into()]),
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
            "engine_args": ["--flash-attn"],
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

/// The same machine reads the same whatever case its id is printed in, and the id itself is in no field.
#[test]
fn a_machine_id_is_a_hash_of_the_hardware_id() {
    let uid = "00000000-0000-4000-8000-ABCDEF000001";
    let id = machine_id_of(uid).unwrap();
    assert_eq!(id.len(), 64);
    assert_eq!(machine_id_of(&format!(" {} ", uid.to_lowercase())).as_deref(), Some(id.as_str()));
    assert_ne!(id, darkmux_types::sha256::hex(uid.as_bytes()), "never the plain hash another product could publish");
    assert_eq!(machine_id_of("  "), None);
}

#[test]
fn hardware_is_read_from_the_platform_and_never_names_the_machine() {
    let fake = darkmux_platform::FakePlatform { machine_uid: Some("UID-1".into()), ..Default::default() };
    let hw = RunHardware::of(&fake);
    assert_eq!(hw.machine_id, machine_id_of("uid-1"));
    assert!(!serde_json::to_string(&hw).unwrap().to_lowercase().contains("uid-1"));
    let silent = RunHardware::of(&darkmux_platform::FakePlatform { machine_uid: None, ..Default::default() });
    assert_eq!(silent.machine_id, None);
}
