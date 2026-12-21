//! Browser-test fixtures generated from the wire types, so a spec cannot feed a shape the server never produces. Why: #1637.
//! Regenerate on purpose only: `DARKMUX_REGENERATE_FIXTURES=1 cargo test -p darkmux-serve wire_fixtures`.

#[cfg(test)]
mod tests {
    use crate::mission_graph::{
        EdgeKind, GraphEdge, GraphNode, GraphNodeStatus, MissionGraph, NodeKind, PhaseDisplayStatus, StepRow,
        TaskDisplayStatus,
    };
    use darkmux_crew::types::{MissionStatus, NodeStatus};
    use crate::runs::{Run, RunKind, RunStatus};
    use std::path::PathBuf;

    fn fixture_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/generated")
    }

    /// The default path only compares; rewriting takes an explicit env var. Why: #1637.
    fn golden(name: &str, value: &impl serde::Serialize) {
        let dir = fixture_dir();
        let path = dir.join(name);

        if std::env::var("DARKMUX_REGENERATE_FIXTURES").is_ok() {
            let json = serde_json::to_string_pretty(value).expect("wire type must serialize");
            std::fs::create_dir_all(&dir).expect("creating the fixture dir");
            std::fs::write(&path, format!("{json}\n")).expect("writing the fixture");
            return;
        }

        let on_disk = std::fs::read_to_string(&path).unwrap_or_else(|e| {
            panic!(
                "missing generated fixture `{}` ({e}).\n\
                 Regenerate: DARKMUX_REGENERATE_FIXTURES=1 cargo test -p darkmux-serve wire_fixtures",
                path.display()
            )
        });

        // Compared as parsed JSON: key order is not wire shape.
        let on_disk: serde_json::Value = serde_json::from_str(&on_disk)
            .unwrap_or_else(|e| panic!("generated fixture `{}` is not JSON ({e})", path.display()));
        let served = serde_json::to_value(value).expect("wire type must serialize");
        assert_eq!(
            on_disk,
            served,
            "\n\nThe wire shape of `{name}` changed and its generated fixture did not.\n\
             Every Playwright spec built on this fixture is now feeding a shape the server\n\
             no longer produces — which renders as an empty page, not as a failed assertion.\n\n\
             Regenerate: DARKMUX_REGENERATE_FIXTURES=1 cargo test -p darkmux-serve wire_fixtures\n"
        );
    }

    /// `serde_json` sorts keys unless `preserve_order` is on, so the order once depended on which crates were linked.
    #[tokio::test]
    async fn served_records_keep_the_archives_key_order() {
        let body = String::from_utf8(serve_archive().await).unwrap();
        let first = &body[body.find("\"records\"").expect("the body carries records")..];
        let ts = first.find("\"ts\"").unwrap();
        let level = first.find("\"level\"").unwrap();
        let action = first.find("\"action\"").unwrap();
        assert!(ts < level && level < action, "keys left the archive's order: {first}");
    }

    async fn serve_archive() -> Vec<u8> {
        use tower::ServiceExt;
        let m = "review-1785400940-abc123";
        let session = format!("{m}.step.judge-1");
        let day = [
            serde_json::json!({ "ts": "2026-08-20T09:00:00Z", "level": "info", "category": "work", "tier": "local", "stage": "dispatch", "action": "dispatch.start", "handle": "judge", "session_id": session, "mission_id": m, "source": "crew_dispatch", "payload": {} }),
            serde_json::json!({ "ts": "2026-08-20T09:00:07Z", "level": "info", "category": "work", "tier": "local", "stage": "dispatch", "action": "dispatch.complete", "handle": "judge", "session_id": session, "mission_id": m, "source": "crew_dispatch" }),
        ];
        let flows = tempfile::TempDir::new().unwrap();
        let body: String = day.iter().map(|r| format!("{r}\n")).collect();
        std::fs::write(flows.path().join("2026-08-20.jsonl"), body).unwrap();
        let response = crate::build_router_local(flows.path().to_path_buf())
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!("/flow-mission/{m}"))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap().to_vec()
    }

    /// Populated on purpose; degraded shapes stay hand-written in `runs-degraded-fixture.json`.
    #[test]
    fn runs_row_wire_shape() {
        let run = Run {
            id: "review-1785400940-136e76".to_string(),
            kind: RunKind::Mission,
            status: RunStatus::Running,
            machine: Some("macbook-pro".to_string()),
            machine_uid: Some("00000000-0000-4000-8000-ABCDEF000001".to_string()),
            route: Some("https://example.cognitiveservices.azure.com".to_string()),
            role: Some("pr-reviewer".to_string()),
            model: Some("gpt-oss-120b".to_string()),
            started_ts: Some(1_785_400_940),
            completed_ts: None,
            updated_ts: Some(1_785_401_200),
            tracked: true,
            // Populated though `tracked: true`: every optional field is shown. Why: #1915.
            dispatch_id: Some("crew-dispatch-pr-reviewer-1785400940-136e76-0".to_string()),
            // `None` is honest for a running row; the absent field is in `runs-degraded-fixture.json`. Why: #1907.
            abandoned_reason: None,
            // Populated, like every other optional field here. Why: #2902.
            tokens: Some(48_120),
            // Lab rows only; the lab shape is covered by the `/runs` lab-row tests.
            workload: None,
            verify_passed: None,
            relay: None,
            receive_key: 1_785_401_200 * 1000 * 1024,
            not_reporting: false,
            activity: None,
            activity_elapsed_ms: None,
        };
        golden("runs-row.json", &run);
    }

    /// A planned step shows no tokens (#1481) and a running one a live clock, so all three states are here.
    #[test]
    fn mission_graph_wire_shape() {
        let graph = MissionGraph {
            mission_id: "review-1785400940-136e76".to_string(),
            mission_status: MissionStatus::Active,
            nodes: vec![
                GraphNode {
                    id: "phase-investigate".to_string(),
                    label: "Investigate".to_string(),
                    kind: NodeKind::Phase,
                    status: GraphNodeStatus::Phase(PhaseDisplayStatus::Complete),
                    parent_id: None,
                    started_ts: Some(1_785_400_940),
                    completed_ts: Some(1_785_404_428),
                    depth: 0,
                    description: Some("Bundle, probe, dedup".to_string()),
                    steps: None,
                    status_note: None,
                    abandoned_reason: None,
                },
                GraphNode {
                    // The server never emits a task whose parent phase is absent. Why: #1637.
                    id: "phase-adjudicate".to_string(),
                    label: "Adjudicate".to_string(),
                    kind: NodeKind::Phase,
                    status: GraphNodeStatus::Phase(PhaseDisplayStatus::Running),
                    parent_id: None,
                    started_ts: Some(1_785_404_428),
                    completed_ts: None,
                    depth: 1,
                    description: None,
                    steps: None,
                    status_note: None,
                    abandoned_reason: None,
                },
                GraphNode {
                    id: "task-judge".to_string(),
                    label: "Judge".to_string(),
                    kind: NodeKind::Task,
                    status: GraphNodeStatus::Task(TaskDisplayStatus::Running),
                    // Steps hang off a TASK: the field a hand-written fixture omitted twice.
                    parent_id: Some("phase-adjudicate".to_string()),
                    started_ts: Some(1_785_404_428),
                    completed_ts: None,
                    depth: 0,
                    description: None,
                    steps: Some(vec![
                        StepRow {
                            id: "judge-cloud".to_string(),
                            label: "Judge".to_string(),
                            kind: "dispatch.map".to_string(),
                            status: NodeStatus::Complete,
                            waiting: false,
                            started_ts: Some(1_785_404_428),
                            completed_ts: Some(1_785_404_600),
                            tokens_final: Some(5_000),
                            tokens_utility: None,
                            turns_final: Some(1),
                            model: Some("gpt-oss-120b".to_string()),
                            error: None,
                            abandoned_reason: None,
                        },
                        StepRow {
                            id: "judge-local".to_string(),
                            label: "Judge".to_string(),
                            kind: "dispatch.map".to_string(),
                            status: NodeStatus::Complete,
                            waiting: false,
                            started_ts: Some(1_785_404_428),
                            completed_ts: Some(1_785_404_610),
                            tokens_final: Some(3_000),
                            tokens_utility: None,
                            turns_final: Some(1),
                            model: Some("qwen3.6-35b-a3b".to_string()),
                            error: None,
                            abandoned_reason: None,
                        },
                        StepRow {
                            // Neither flag: an errored hosted seat must read as UNKNOWN (#1626).
                            id: "judge-unknown".to_string(),
                            label: "Judge".to_string(),
                            kind: "dispatch.map".to_string(),
                            status: NodeStatus::Error,
                            waiting: false,
                            started_ts: Some(1_785_404_428),
                            completed_ts: None,
                            tokens_final: Some(7_000),
                            tokens_utility: None,
                            turns_final: None,
                            model: None,
                            error: None,
                            abandoned_reason: None,
                        },
                        StepRow {
                            // Never started: no tokens, no clock (#1481).
                            id: "verify-planned".to_string(),
                            label: "Verify".to_string(),
                            kind: "dispatch.map".to_string(),
                            status: NodeStatus::Planned,
                            waiting: false,
                            started_ts: None,
                            completed_ts: None,
                            tokens_final: None,
                            tokens_utility: None,
                            turns_final: None,
                            model: None,
                            error: None,
                            abandoned_reason: None,
                        },
                    ]),
                    status_note: None,
                    abandoned_reason: None,
                },
            ],
            edges: vec![GraphEdge {
                id: "phase-adjudicate->task-judge".to_string(),
                source: "phase-adjudicate".to_string(),
                target: "task-judge".to_string(),
                kind: EdgeKind::Contains,
            }],
            legacy: false,
            note: None,
            generated_at_ms: 1_785_404_700_000,
        };
        golden("mission-graph.json", &graph);
    }
}
