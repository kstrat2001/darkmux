//! Drives a plan's actions into `MockHost` through the crate's public API: the plan and the host port fit
//! together. The walk here stands in for an executor. Why: #1337.

use darkmux_gestalt::mock::{HostOp, MockHost, MockProbe};
use darkmux_gestalt::{
    desired, plan_acquire, plan_release, plan_waves, AcquireOpts, AcquireScope, Action, Budget,
    CallerIntent, Deadline, DesiredEntry, FixedEstimator, ModelHost, PoolFact, PoolId, Pools,
    ResourceProbe, WaveMode,
};
use std::collections::BTreeMap;
use std::time::Duration;

fn deadline() -> Deadline {
    Deadline(Duration::from_secs(30))
}

fn roomy_pools() -> Pools {
    let mut pools = BTreeMap::new();
    pools.insert(
        PoolId("unified".into()),
        PoolFact { capacity_bytes: 64_000_000_000, available_bytes: 40_000_000_000 },
    );
    pools
}

#[test]
fn mock_ports_drive_a_full_acquire_then_release_round_trip() {
    let mut host = MockHost::new().cataloged("mock-model", 5_000_000_000);
    let mut probe = MockProbe(roomy_pools());
    let facts = host.facts(probe.0.clone(), Budget::default());

    let desired_entries = vec![DesiredEntry {
        model_key: "mock-model".to_string(),
        n_ctx: Some(8_000),
        identifier: None,
        unmanaged: false,
        seat: "primary".to_string(),
    }];
    let (placements, quarantined) = desired::ingest(&desired_entries);
    assert!(quarantined.is_empty(), "a well-formed local entry must never quarantine");
    assert_eq!(placements.len(), 1);

    let est = FixedEstimator(BTreeMap::from([("mock-model".to_string(), 5_000_000_000)]));
    let opts = AcquireOpts::new(CallerIntent::Auto, AcquireScope::Additive);
    let plan = plan_acquire(&placements, &facts, opts, &est);

    assert_eq!(plan.actions.len(), 1, "exactly one placement ⇒ exactly one planned action");
    let (model_key, identifier, min_ctx) = match &plan.actions[0].action {
        Action::Load { model_key, identifier, min_ctx } => {
            (model_key.clone(), identifier.clone(), *min_ctx)
        }
        other => panic!("expected a fresh Load (nothing resident yet), got {other:?}"),
    };
    assert_eq!(model_key, "mock-model");
    assert_eq!(identifier, "darkmux:mock-model", "namespaced per the #1274 convention");
    assert_eq!(min_ctx, 8_000);

    let schedule = plan_waves(&placements, &facts, &est, WaveMode::Auto)
        .expect("one placement in a roomy pool never refuses ForceParallel-shaped scheduling");
    assert_eq!(schedule.waves.iter().map(|w| w.len()).sum::<usize>(), 1, "one placement scheduled exactly once");

    for planned in &plan.actions {
        if let Action::Load { model_key, identifier, min_ctx } = &planned.action {
            host.load(model_key, identifier, *min_ctx, deadline())
                .expect("mock load succeeds against a cataloged, roomy-pool model");
        }
    }
    // `MockHost::facts` reads the fields directly, so only the load is recorded.
    assert_eq!(
        host.ops,
        vec![HostOp::Load {
            model_key: "mock-model".into(),
            identifier: "darkmux:mock-model".into(),
            min_ctx: 8_000,
        }],
        "the host saw exactly the one Load the plan drove — nothing else, and certainly \
         no subprocess/network call, since MockHost has none to make"
    );

    let residents_after_load = host.list_resident().expect("list succeeds");
    assert_eq!(residents_after_load.len(), 1);
    assert_eq!(residents_after_load[0].identifier, "darkmux:mock-model");

    // A fresh snapshot: facts are never updated in place. Why: #1274.
    let facts_after_load = host.facts(probe.pools().expect("probe never fails in this test"), Budget::default());
    let release_plan = plan_release(&placements, &[], &facts_after_load);
    assert_eq!(release_plan.actions.len(), 1, "the one resident darkmux placed, and nothing still active, ⇒ one Unload");
    let target = match &release_plan.actions[0].action {
        Action::Unload { target } => target.clone(),
        other => panic!("expected an Unload, got {other:?}"),
    };
    assert_eq!(target.identifier(), "darkmux:mock-model");

    host.unload(&target, deadline()).expect("mock unload succeeds against the resident it just loaded");
    let residents_after_release = host.list_resident().expect("list succeeds");
    assert!(residents_after_release.is_empty(), "release plan's Unload, executed, leaves nothing resident");

    assert_eq!(
        host.ops,
        vec![
            HostOp::Load {
                model_key: "mock-model".into(),
                identifier: "darkmux:mock-model".into(),
                min_ctx: 8_000,
            },
            HostOp::ListResident,
            HostOp::Unload { identifier: "darkmux:mock-model".into() },
            HostOp::ListResident,
        ],
        "the complete op sequence this test drove: Load, the post-load list_resident check, \
         Unload, the post-release list_resident check — every one of them a Vec mutation on \
         MockHost, never a syscall"
    );
}
