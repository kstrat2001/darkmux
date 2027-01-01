    use super::*;

    #[test]
    fn the_startup_banner_says_the_listener_is_off_when_it_is() {
        let auth = ServeAuth { read_auth: false, token_present: true };
        let on = auth_banner_lines(auth, true);
        assert!(on[1].contains("requires it plus a verified sender"), "{}", on[1]);
        let off = auth_banner_lines(auth, false);
        assert!(off[1].contains("listener is off"), "{}", off[1]);
        assert!(!off[1].contains("requires it"), "{}", off[1]);
    }

    #[test]
    fn utility_model_carries_the_declared_window() {
        let lm = |identifier: &str, model: &str| darkmux_types::LoadedModel {
            identifier: identifier.into(),
            model: model.into(),
            status: "idle".into(),
            size: "2 GB".into(),
            context: 120_000,
            queued: None,
        };
        let v = serde_json::to_value(utility_model("darkmux:util-4b", Some(120_000), &[lm("darkmux:util-4b", "util-4b")])).unwrap();
        assert_eq!(v, serde_json::json!({ "id": "darkmux:util-4b", "loaded": true, "n_ctx": 120_000 }));
        let bare = utility_model("util-4b", None, &[lm("darkmux:util-4b", "util-4b")]);
        assert!(bare.loaded, "matched by bare key");
        assert!(bare.n_ctx.is_none(), "undeclared is null, never a guess: {bare:?}");
        assert!(!utility_model("util-4b", None, &[]).loaded);
    }
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use std::{fs, path::PathBuf};
    use tower::util::ServiceExt;
    use tempfile::TempDir;

    /// Blind to handlers inside JS strings; `dangerouslySetInnerHTML` is checked in `ui/src/no-danger.test.ts`.
    /// Why: #1806, #1868.
    #[test]
    fn viewer_has_no_inline_event_handlers() {
        let html = include_str!("../assets/next.html");
        // The whole `on<event>=` attribute class, not a name list; `x.onclick=` JS assignment is not matched.
        let bytes = html.as_bytes();
        for (i, w) in bytes.windows(3).enumerate() {
            if matches!(w[0], b' ' | b'\t' | b'\n') && w[1] == b'o' && w[2] == b'n' {
                let mut j = i + 3;
                while j < bytes.len() && bytes[j].is_ascii_lowercase() {
                    j += 1;
                }
                let mut k = j;
                while k < bytes.len() && matches!(bytes[k], b' ' | b'\t') {
                    k += 1;
                }
                if j > i + 3 && bytes.get(k) == Some(&b'=') {
                    let mut q = k + 1;
                    while q < bytes.len() && matches!(bytes[q], b' ' | b'\t') {
                        q += 1;
                    }
                    if matches!(bytes.get(q), Some(b'"') | Some(b'\'')) {
                        let attr = String::from_utf8_lossy(&bytes[i + 1..j]);
                        panic!(
                            "next.html contains inline event handler `{attr}=…` \
                             (byte {i}) — the React port must never emit one \
                             (XSS hardening)"
                        );
                    }
                }
            }
        }
        assert!(
            !html.to_lowercase().contains("javascript:"),
            "next.html contains a javascript: URL — not allowed (XSS hardening)"
        );
    }

    // Four legacy-viewer source scans were retired with `viewer.html`; live-tail dedup and the savings
    // copy have no port test yet. Why: #1806.

    /// The manual XSS walkthrough proves something only if the fixture takes the real ingest path.
    #[test]
    fn xss_fixture_is_schema_valid() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/fixtures/xss-flow.jsonl"
        );
        let raw = fs::read_to_string(path).unwrap_or_else(|e| panic!("reading {path}: {e}"));
        let mut n = 0;
        for (i, line) in raw.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            darkmux_flow::reader::parse_record(line).unwrap_or_else(|| {
                panic!("xss-flow.jsonl line {} is not a valid FlowRecord\n  {line}", i + 1)
            });
            n += 1;
        }
        assert!(n >= 10, "xss fixture suspiciously small ({n} records)");
        assert!(raw.contains("window.__xss"), "fixture lost its XSS payloads");
        assert!(raw.contains("onerror="), "fixture lost its HTML-injection payloads");
    }

    #[test]
    fn demo_flow_dataset_is_schema_valid() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/demo/demo-flow.jsonl");
        let raw = fs::read_to_string(path).unwrap_or_else(|e| panic!("reading {path}: {e}"));
        let mut recs = Vec::new();
        for (i, line) in raw.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let r = darkmux_flow::reader::parse_record(line).unwrap_or_else(|| {
                panic!("demo-flow.jsonl line {} is not a valid FlowRecord\n  {line}", i + 1)
            });
            recs.push(r);
        }
        assert!(!recs.is_empty(), "demo dataset is empty");
        // Every mission-scoped record must name a mission the demo publishes. Why: #2032.
        let flow_missions: std::collections::BTreeSet<_> =
            recs.iter().filter_map(|r| r.mission_id.as_deref()).collect();
        assert!(!flow_missions.is_empty(), "demo dataset must carry mission-scoped records (the demo flare)");
        let missions_path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/demo/demo-missions.json");
        let missions: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(missions_path).unwrap_or_else(|e| panic!("reading {missions_path}: {e}")),
        )
        .expect("demo-missions.json is JSON");
        let listed: std::collections::BTreeSet<_> = missions["missions"]
            .as_array()
            .expect("demo-missions.json carries a `missions` array")
            .iter()
            .filter_map(|m| m["id"].as_str())
            .collect();
        for m in &flow_missions {
            assert!(listed.contains(m), "flow record mission `{m}` is not a mission demo-missions.json lists ({listed:?})");
        }
        let machines: std::collections::BTreeSet<_> =
            recs.iter().filter_map(|r| r.machine_id.as_deref()).collect();
        assert!(
            machines.len() >= 3,
            "demo should showcase a multi-machine fleet, got {machines:?}"
        );
    }

    #[tokio::test]
    async fn health_returns_200_with_versions() {
        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), 200);

        let bytes = to_bytes(response.into_body(), 1024)
            .await
            .unwrap();

        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(!json["darkmux_version"].as_str().unwrap().is_empty());
        assert!(!json["flow_schema_version"].as_str().unwrap().is_empty());
    }

    #[tokio::test]
    async fn health_carries_the_lifecycle_policy() {
        let app = build_router_local(PathBuf::new());
        let response = app.oneshot(Request::builder().uri("/health").body(Body::empty()).unwrap()).await.unwrap();
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let policy = crate::runs::runs_policy();
        assert_eq!(json["lifecycle_policy"]["stale_after_ms"].as_u64(), Some(policy.stale_after_ms));
        assert_eq!(json["lifecycle_policy"]["budget_wait_grace_ms"].as_u64(), Some(policy.budget_wait_grace_ms));
    }

    /// Why: #1530, #1868.
    #[tokio::test]
    async fn html_documents_carry_cache_validators() {
        for uri in ["/", "/play/2026-07-28"] {
            let app = build_router_local(PathBuf::new());
            let response = app
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), 200, "{uri} did not 200");
            let h = response.headers();
            assert_eq!(
                h.get("cache-control").and_then(|v| v.to_str().ok()),
                Some("no-cache"),
                "{uri} must revalidate — it changes on every darkmux build"
            );
            let etag = h
                .get("etag")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string();
            assert!(etag.starts_with('"') && etag.ends_with('"'), "{uri} etag `{etag}` is not quoted");
        }
    }

    #[tokio::test]
    async fn matching_if_none_match_gets_304_with_no_body() {
        let first = build_router_local(PathBuf::new())
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let etag = first.headers().get("etag").unwrap().to_str().unwrap().to_string();

        let second = build_router_local(PathBuf::new())
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header("if-none-match", &etag)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(second.status(), 304, "matching etag should not re-send the document");
        let bytes = to_bytes(second.into_body(), 1024).await.unwrap();
        assert!(bytes.is_empty(), "304 must carry no body");
    }

    #[tokio::test]
    async fn stale_if_none_match_gets_the_full_document() {
        let response = build_router_local(PathBuf::new())
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header("if-none-match", "\"0000000000000000\"")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024).await.unwrap();
        assert!(!bytes.is_empty(), "a stale validator must re-send the body");
    }

    #[tokio::test]
    async fn live_and_playback_documents_have_distinct_etags() {
        let live = build_router_local(PathBuf::new())
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let play = build_router_local(PathBuf::new())
            .oneshot(Request::builder().uri("/play/2026-07-28").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_ne!(
            live.headers().get("etag").unwrap(),
            play.headers().get("etag").unwrap(),
            "live and playback documents differ, so their validators must too"
        );
    }

    #[tokio::test]
    async fn root_serves_viewer_html() {
        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), 200);
        let ct = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        assert!(ct.starts_with("text/html"), "content-type was `{ct}`");

        let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        let body = String::from_utf8(bytes.to_vec()).unwrap();
        let lower = body.to_lowercase();
        assert!(
            lower.contains("<!doctype") || lower.contains("<html"),
            "GET / body is not HTML"
        );
        assert!(
            body.contains(r#"<meta name="darkmux-mode" content="live">"#),
            "live meta absent from GET / body"
        );
        assert!(
            !body.contains(r#"<meta name="darkmux-date""#),
            "live route should not inject a date meta"
        );
    }

    /// Why: #1800.
    #[tokio::test]
    async fn root_serves_the_react_port_not_the_legacy_viewer() {
        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        let body = String::from_utf8(bytes.to_vec()).unwrap();
        let lower = body.to_lowercase();

        assert!(
            !lower.contains("src=\"/assets/") && !lower.contains("src='./assets/"),
            "GET / references an external asset — the singlefile build should have inlined it"
        );
        // A positive identification of the port, so this cannot pass on any body without assets.
        assert!(
            body.contains(r#"id="root""#),
            "GET / does not look like the React port's document"
        );
        // Not `id="stage"`: the port reproduces that element on purpose.
        assert!(
            !body.contains("function renderFleet()"),
            "GET / still contains the legacy viewer's renderFleet — the flip did not take"
        );
    }

    #[tokio::test]
    async fn play_serves_viewer_html_with_playback_meta() {
        // The metas route `/play/<date>`: the date is in no URL the port can read. Why: #1800.
        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/play/2026-06-03")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        let body = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(
            body.contains(r#"<meta name="darkmux-mode" content="play">"#),
            "play meta absent from GET /play/<date> body"
        );
        assert!(
            body.contains(r#"<meta name="darkmux-date" content="2026-06-03">"#),
            "date meta absent from GET /play/<date> body"
        );
    }

    #[tokio::test]
    async fn play_rejects_malformed_date_with_404() {
        // `is_valid_date` checks shape only, so only shape rejections are tested.
        let app = build_router_local(PathBuf::new());
        for bad in ["garbage", "26-6-3", "2026/06/03", "2026-06-3", "2026-6-03"] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/play/{bad}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::NOT_FOUND,
                "expected 404 for /play/{bad}"
            );
        }
    }

    #[test]
    fn inject_mode_meta_inserts_after_head_open_tag() {
        let html = "<!doctype html><html><head>\n<title>x</title></head><body></body></html>";
        let live = inject_mode_meta(html, "live", None);
        assert!(live.contains(r#"<meta name="darkmux-mode" content="live">"#));
        assert!(!live.contains(r#"<meta name="darkmux-date""#));
        let head_pos = live.find("<head>").unwrap();
        let meta_pos = live.find(r#"<meta name="darkmux-mode""#).unwrap();
        let title_pos = live.find("<title>").unwrap();
        assert!(head_pos < meta_pos && meta_pos < title_pos);

        let play = inject_mode_meta(html, "play", Some("2026-06-03"));
        assert!(play.contains(r#"<meta name="darkmux-mode" content="play">"#));
        assert!(play.contains(r#"<meta name="darkmux-date" content="2026-06-03">"#));
    }

    #[tokio::test]
    async fn root_route_does_not_shadow_api_routes() {
        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(Request::builder().uri("/health").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "/health regressed after adding GET /");
    }

    #[tokio::test]
    async fn fleet_dispatches_live_carries_sessions_plus_a_coverage_state() {
        // Why: #638, #1483.
        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/fleet/dispatches/live")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(body["dispatches"].is_array(), "live dispatches must be a JSON array under `dispatches`");
        assert!(body["meta"]["sources"]["fleet"]["state"].is_string(), "coverage state must be reported");
    }

    #[tokio::test]
    #[serial_test::serial]
    // Serial: it reads `DARKMUX_REDIS_URL`, which other tests set mid-run.
    async fn live_endpoints_report_off_not_degraded_when_redis_is_unconfigured() {
        // A box with a live Redis answers `ok`, so this asserts only when none is configured.
        if darkmux_flow::redis_url().is_some() {
            eprintln!("skipping: this machine has Redis configured, so `off` is not the expected state");
            return;
        }
        for uri in ["/fleet/dispatches/live", "/fleet/machines/live"] {
            let app = build_router_local(PathBuf::new());
            let response = app
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                body["meta"]["sources"]["fleet"]["state"], "off",
                "{uri}: an unconfigured fleet is not a degradation"
            );
            assert_eq!(body["meta"]["complete"], true, "{uri}: `off` must still read as complete");
        }
    }

    #[tokio::test]
    async fn fleet_machines_live_carries_machines_plus_a_coverage_state() {
        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/fleet/machines/live")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(body["machines"].is_array(), "live machines must be a JSON array under `machines`");
        assert!(body["meta"]["sources"]["fleet"]["state"].is_string(), "coverage state must be reported");
    }

    /// Why: #1855.
    #[tokio::test]
    #[serial_test::serial] // mutates DARKMUX_FLEET_FILE
    async fn fleet_roster_reports_a_rostered_machine_that_has_never_beaten() {
        let tmp = TempDir::new().unwrap();
        let roster_path = tmp.path().join("fleet.json");
        fs::write(
            &roster_path,
            r#"{"version":"2","machines":{"studio":{"id":"studio","address":"100.64.1.2:8765","description":"hub","added_unix_ms":1000}}}"#,
        )
        .unwrap();
        let prev = std::env::var("DARKMUX_FLEET_FILE").ok();
        unsafe { std::env::set_var("DARKMUX_FLEET_FILE", &roster_path) };

        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(Request::builder().uri("/fleet/roster").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();

        match prev {
            Some(v) => unsafe { std::env::set_var("DARKMUX_FLEET_FILE", v) },
            None => unsafe { std::env::remove_var("DARKMUX_FLEET_FILE") },
        }

        assert!(body["error"].is_null(), "a valid roster file must not report an error: {body}");
        let machines = body["machines"].as_array().expect("machines must be an array");
        assert_eq!(machines.len(), 1, "the rostered-but-never-beaten machine must still appear: {body}");
        assert_eq!(machines[0]["id"], "studio");
        assert_eq!(machines[0]["address"], "100.64.1.2:8765");
        // Why: #2768.
        assert!(
            machines[0]["machine_uid"].is_null(),
            "a pre-#2768 roster entry must surface machine_uid as null, not omit or fabricate it: {body}"
        );
    }

    /// Why: #2768.
    #[tokio::test]
    #[serial_test::serial] // mutates DARKMUX_FLEET_FILE
    async fn fleet_roster_reports_a_resolved_machine_uid_when_present() {
        let tmp = TempDir::new().unwrap();
        let roster_path = tmp.path().join("fleet.json");
        fs::write(
            &roster_path,
            r#"{"version":"2","machines":{"laptop":{"id":"laptop","address":"127.0.0.1:8765","added_unix_ms":1000,"machine_uid":"00000000-0000-4000-8000-ABCDEF000020"}}}"#,
        )
        .unwrap();
        let prev = std::env::var("DARKMUX_FLEET_FILE").ok();
        unsafe { std::env::set_var("DARKMUX_FLEET_FILE", &roster_path) };

        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(Request::builder().uri("/fleet/roster").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();

        match prev {
            Some(v) => unsafe { std::env::set_var("DARKMUX_FLEET_FILE", v) },
            None => unsafe { std::env::remove_var("DARKMUX_FLEET_FILE") },
        }

        let machines = body["machines"].as_array().expect("machines must be an array");
        assert_eq!(machines.len(), 1);
        assert_eq!(machines[0]["id"], "laptop");
        assert_eq!(machines[0]["machine_uid"], "00000000-0000-4000-8000-ABCDEF000020");
    }

    #[tokio::test]
    #[serial_test::serial] // mutates DARKMUX_FLEET_FILE
    async fn fleet_roster_is_empty_and_errorless_when_no_roster_file_exists() {
        let tmp = TempDir::new().unwrap(); // deliberately no fleet.json inside
        let roster_path = tmp.path().join("fleet.json");
        let prev = std::env::var("DARKMUX_FLEET_FILE").ok();
        unsafe { std::env::set_var("DARKMUX_FLEET_FILE", &roster_path) };

        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(Request::builder().uri("/fleet/roster").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();

        match prev {
            Some(v) => unsafe { std::env::set_var("DARKMUX_FLEET_FILE", v) },
            None => unsafe { std::env::remove_var("DARKMUX_FLEET_FILE") },
        }

        assert!(body["error"].is_null(), "a missing roster file is not an error: {body}");
        assert_eq!(
            body["machines"].as_array().expect("machines must be an array").len(),
            0,
            "no roster file must mean zero machines, not a fabricated one: {body}"
        );
    }

    /// `as_str`, not `is_null`: a missing `error` key also reads as null. Why: #1855.
    #[tokio::test]
    #[serial_test::serial] // mutates DARKMUX_FLEET_FILE
    async fn fleet_roster_reports_the_parse_error_for_a_present_but_corrupt_file() {
        let tmp = TempDir::new().unwrap();
        let roster_path = tmp.path().join("fleet.json");
        fs::write(&roster_path, b"{not valid json at all").unwrap();
        let prev = std::env::var("DARKMUX_FLEET_FILE").ok();
        unsafe { std::env::set_var("DARKMUX_FLEET_FILE", &roster_path) };

        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(Request::builder().uri("/fleet/roster").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "a corrupt roster file must not 500");
        let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();

        match prev {
            Some(v) => unsafe { std::env::set_var("DARKMUX_FLEET_FILE", v) },
            None => unsafe { std::env::remove_var("DARKMUX_FLEET_FILE") },
        }

        let error = body["error"]
            .as_str()
            .expect("a corrupt roster file must report a non-null STRING error, not merely a missing/null field");
        assert!(!error.is_empty(), "the error literal must not be empty: {body}");
        assert_eq!(error, "the fleet roster file exists but could not be parsed");
        assert_eq!(
            body["machines"].as_array().expect("machines must be an array").len(),
            0,
            "a corrupt roster must not fabricate machines: {body}"
        );
    }

    #[tokio::test]
    async fn machine_status_returns_200_with_structured_body() {
        // CI has no `lms`, so this expects `lms_unreachable`, never a 500.
        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/machine/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), 200);

        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();

        assert!(json.get("models").is_some(), "missing `models` array");
        assert!(json["models"].is_array());
        assert!(
            json.get("lms_unreachable").is_some(),
            "missing `lms_unreachable` flag"
        );
        assert!(json["lms_unreachable"].is_boolean());
        let generated = json["generated_at_ms"]
            .as_u64()
            .expect("`generated_at_ms` must be a u64 epoch-millis");
        assert!(generated > 1_700_000_000_000);
        assert!(generated < 4_000_000_000_000);
    }


    #[tokio::test]
    #[serial_test::serial]
    async fn machine_specs_endpoint_returns_versioned_payload() {
        unsafe {
            std::env::remove_var("DARKMUX_REDIS_URL");
            std::env::remove_var("DARKMUX_MACHINE_ID");
        }
        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/machine/specs")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "expected 200 from /machine/specs");

        let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).expect("JSON body");
        for key in [
            "darkmux_version",
            "flow_schema_version",
            "machine_id",
            // Why: #2814.
            "machine_uid",
            "os",
            "ram_total_bytes",
            "ram_free_for_ai_bytes",
            "cpu_brand",
            "loaded_models",
            "hub_configured",
            "generated_at_ms",
        ] {
            assert!(
                json.get(key).is_some(),
                "/machine/specs response missing key `{key}`: {json}"
            );
        }
        assert_eq!(
            json["darkmux_version"].as_str(),
            Some(env!("CARGO_PKG_VERSION"))
        );
        assert!(json["loaded_models"].is_array());
    }

    fn fake_lms_with_one_resident(dir: &std::path::Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let bin = dir.join("lms");
        fs::write(
            &bin,
            "#!/bin/sh\n[ \"$1\" = ps ] || exit 1\necho '[{\"identifier\":\"darkmux:m\",\"modelKey\":\"m\",\"status\":\"idle\",\"sizeBytes\":1000000000,\"contextLength\":4096}]'\n",
        )
        .unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    fn with_lms_bin<T>(bin: &std::path::Path, f: impl FnOnce() -> T) -> T {
        let prev = std::env::var_os("DARKMUX_LMS_BIN");
        // SAFETY: callers are #[serial].
        unsafe { std::env::set_var("DARKMUX_LMS_BIN", bin) };
        let out = f();
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_LMS_BIN", v),
                None => std::env::remove_var("DARKMUX_LMS_BIN"),
            }
        }
        out
    }

    /// Why: #316.
    #[tokio::test]
    #[serial_test::serial]
    async fn machine_status_carries_the_engines_listing() {
        let tmp = TempDir::new().unwrap();
        let bin = fake_lms_with_one_resident(tmp.path());
        let status = |bin: PathBuf| async move {
            let prev = std::env::var_os("DARKMUX_LMS_BIN");
            // SAFETY: #[serial]; restored below.
            unsafe { std::env::set_var("DARKMUX_LMS_BIN", &bin) };
            let response = build_router_local(PathBuf::new())
                .oneshot(Request::builder().uri("/machine/status").body(Body::empty()).unwrap())
                .await
                .unwrap();
            unsafe {
                match prev {
                    Some(v) => std::env::set_var("DARKMUX_LMS_BIN", v),
                    None => std::env::remove_var("DARKMUX_LMS_BIN"),
                }
            }
            let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        };
        let listed = status(bin).await;
        assert_eq!(listed["lms_unreachable"], false, "{listed}");
        assert_eq!(listed["models"][0]["identifier"], "darkmux:m", "{listed}");
        assert_eq!(listed["models"].as_array().map(Vec::len), Some(1), "{listed}");

        let failed = status(tmp.path().join("no-such-lms")).await;
        assert_eq!(failed["lms_unreachable"], true, "{failed}");
        assert_eq!(failed["models"], serde_json::json!([]), "{failed}");
    }

    /// Why: #3428.
    #[tokio::test]
    #[serial_test::serial]
    async fn the_machine_routes_and_the_card_share_one_residents_read() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let calls = tmp.path().join("ps-calls");
        let bin = tmp.path().join("lms");
        fs::write(
            &bin,
            format!(
                "#!/bin/sh\n[ \"$1\" = ps ] || exit 1\necho x >> '{}'\necho '[{{\"identifier\":\"darkmux:m\",\"modelKey\":\"m\",\"status\":\"idle\",\"sizeBytes\":1000000000,\"contextLength\":4096}}]'\n",
                calls.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        let prev = std::env::var_os("DARKMUX_LMS_BIN");
        // SAFETY: #[serial]; restored below.
        unsafe { std::env::set_var("DARKMUX_LMS_BIN", &bin) };
        let get = |uri: &'static str| async move {
            let response = build_router_local(PathBuf::new())
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        };
        let status = get("/machine/status").await;
        let specs = get("/machine/specs").await;
        let card = tokio::task::spawn_blocking(crate::machine_card::gather_local_card).await.unwrap();
        let again = get("/machine/status").await;
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_LMS_BIN", v),
                None => std::env::remove_var("DARKMUX_LMS_BIN"),
            }
        }
        let ps_calls = fs::read_to_string(&calls).map(|s| s.lines().count()).unwrap_or(0);
        assert_eq!(ps_calls, 1, "one `lms ps` for every read inside the TTL");
        assert_eq!(status["models"][0]["identifier"], "darkmux:m", "{status}");
        assert_eq!(specs["loaded_models"][0]["identifier"], "darkmux:m", "{specs}");
        assert_eq!(card.specs.loaded_models.len(), 1);
        assert_eq!(again["generated_at_ms"], status["generated_at_ms"], "a cached answer keeps its read time");
    }

    /// Why: #3428.
    #[test]
    fn the_spec_sheet_takes_its_headroom_and_time_from_one_residents_read() {
        let read = ResidentsRead {
            residents: EngineResidents {
                engine: wire::MachineEngine { name: "lmstudio".into(), reports_residency: true, usable: true },
                models: Vec::new(),
                unknown: None,
                servers: Vec::new(),
            },
            ram_free_for_ai_bytes: Some(12_345),
            read_at_ms: 42,
        };
        let specs = gather_specs_from(read);
        assert_eq!(specs.ram_free_for_ai_bytes, Some(12_345), "the read's headroom, not a fresh one");
        assert_eq!(specs.generated_at_ms, 42, "when the read happened");
    }

    /// Why: #316.
    #[test]
    #[serial_test::serial]
    fn gather_specs_carries_the_engines_listing() {
        let tmp = TempDir::new().unwrap();
        let bin = fake_lms_with_one_resident(tmp.path());
        let listed = with_lms_bin(&bin, gather_specs);
        assert!(!listed.lms_unreachable);
        let ids: Vec<&str> = listed.loaded_models.iter().map(|m| m.identifier.as_str()).collect();
        assert_eq!(ids, vec!["darkmux:m"]);

        let failed = with_lms_bin(&tmp.path().join("no-such-lms"), gather_specs);
        assert!(failed.lms_unreachable);
        assert!(failed.loaded_models.is_empty());
    }

    /// Why: #3450.
    pub(crate) struct RecordedServer {
        pub(crate) child: std::process::Child,
    }

    impl RecordedServer {
        pub(crate) fn start(endpoint: &str, engine: &str, model: &str, n_ctx: u32) -> Self {
            Self::start_on(endpoint, engine, model, n_ctx, 1)
        }

        pub(crate) fn start_on(endpoint: &str, engine: &str, model: &str, n_ctx: u32, port: u16) -> Self {
            let mut cmd = std::process::Command::new("sleep");
            cmd.arg("30");
            std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
            let child = cmd.spawn().unwrap();
            let stamp = (0..50)
                .find_map(|_| {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    darkmux_platform::current().process_start_stamp(child.id())
                })
                .expect("a start stamp");
            let rec = darkmux_types::engine_record::EngineRecord {
                schema: darkmux_types::engine_record::ENGINE_RECORD_SCHEMA,
                endpoint: endpoint.into(),
                engine: engine.into(),
                model: model.into(),
                n_ctx,
                port,
                pid: child.id(),
                start_stamp: stamp,
                owner_pid: std::process::id(),
                argv: vec!["tensorfold-native".into(), "--name".into(), format!("darkmux:{model}")],
                log: "/dev/null".into(),
                started_at_ms: 1_000,
                engine_version: "tensorfold-native 1.2.4".into(),
                model_dir: None,
                model_files: None,
            };
            darkmux_types::engine_record::write_in(&darkmux_types::engine_record::dir(), &rec).unwrap();
            RecordedServer { child }
        }
    }

    impl Drop for RecordedServer {
        fn drop(&mut self) {
            let _ = darkmux_types::child_registry::kill_group(self.child.id(), darkmux_types::child_registry::SIGKILL);
            let _ = self.child.wait();
        }
    }

    /// Why: #3450.
    #[test]
    #[serial_test::serial]
    fn the_residents_read_lists_darkmuxs_engine_servers() {
        darkmux_types::run_in_own_process!();
        let _home = CrewDirGuard::new();
        let tmp = TempDir::new().unwrap();
        let _server = RecordedServer::start("tf", "tensorfold", "TensorFold/q38", 262_144);
        let read = with_lms_bin(&tmp.path().join("no-such-lms"), ResidentsRead::now);
        let listed: Vec<(&str, &str, u32)> =
            read.residents.servers.iter().map(|s| (s.endpoint.as_str(), s.model.as_str(), s.n_ctx)).collect();
        assert_eq!(listed, vec![("tf", "TensorFold/q38", 262_144)]);
        assert!(read.residents.unknown.is_some(), "the fixture's lms cannot run");
        let status = machine_status_body(read.residents.clone(), read.read_at_ms);
        assert_eq!(status.engine_servers.len(), 1);
        assert_eq!(status.engine_servers[0].served_name, "darkmux:TensorFold/q38");
        let specs = gather_specs_from(read);
        assert_eq!(specs.engine_servers.len(), 1);
    }

    /// Why: #3450.
    #[test]
    #[serial_test::serial]
    fn a_card_read_with_silent_servers_returns_well_inside_a_peers_timeout() {
        darkmux_types::run_in_own_process!();
        let _home = CrewDirGuard::new();
        let tmp = TempDir::new().unwrap();
        let silent: Vec<std::net::TcpListener> = (0..3).map(|_| std::net::TcpListener::bind("127.0.0.1:0").unwrap()).collect();
        let _servers: Vec<RecordedServer> = silent
            .iter()
            .enumerate()
            .map(|(i, l)| RecordedServer::start_on(&format!("tf{i}"), "tensorfold", "TensorFold/q38", 8192, l.local_addr().unwrap().port()))
            .collect();
        let started = std::time::Instant::now();
        let specs = with_lms_bin(&tmp.path().join("no-such-lms"), || gather_specs_from(ResidentsRead::now()));
        let took = started.elapsed();
        assert_eq!(specs.engine_servers.len(), 3);
        assert!(specs.engine_servers.iter().all(|s| !s.answering), "a silent server is not answering");
        assert!(took < std::time::Duration::from_secs(1), "the read took {took:?} with 3 silent servers");
    }

    fn with_env<T>(vars: &[(&str, Option<&std::ffi::OsStr>)], f: impl FnOnce() -> T) -> T {
        let prev: Vec<_> = vars.iter().map(|(k, _)| (k.to_string(), std::env::var_os(k))).collect();
        for (k, v) in vars {
            // SAFETY: callers are #[serial]; restored below.
            unsafe {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
        let out = f();
        for (k, v) in prev {
            // SAFETY: as above.
            unsafe {
                match v {
                    Some(v) => std::env::set_var(&k, v),
                    None => std::env::remove_var(&k),
                }
            }
        }
        out
    }

    /// Why: #316.
    #[test]
    #[serial_test::serial]
    fn the_machine_surfaces_name_the_engine_and_read_an_unreported_one_as_unreported() {
        let tmp = TempDir::new().unwrap();
        let registry = tmp.path().join("profiles.json");
        fs::write(&registry, r#"{"profiles":{"p":{"models":[{"id":"m"}]}},"endpoints":{"mlx":{"url":"http://127.0.0.1:1/v1"}}}"#).unwrap();
        let bin = fake_lms_with_one_resident(tmp.path());
        let on = |engine: &str| {
            with_env(
                &[
                    ("DARKMUX_PROFILES", Some(registry.as_os_str())),
                    ("DARKMUX_DEFAULT_ENGINE", Some(std::ffi::OsStr::new(engine))),
                    ("DARKMUX_LMS_BIN", Some(bin.as_os_str())),
                ],
                || {
                    let r = local_engine_residents();
                    ((r.engine, r.models, r.unknown.is_some()), gather_specs())
                },
            )
        };

        let ((engine, models, unreachable), specs) = on("mlx");
        assert_eq!(engine, wire::MachineEngine { name: "mlx".into(), reports_residency: false, usable: true });
        // Unknown on the wire, so a reader older than `engine` never reads an empty machine. Why: #316.
        assert!(models.is_empty() && unreachable, "not reported is unknown, never empty");
        assert_eq!((specs.engine, specs.lms_unreachable), (Some(engine), true));

        let ((engine, models, unreachable), _) = on("lmstudio");
        assert_eq!(engine, wire::MachineEngine { name: "lmstudio".into(), reports_residency: true, usable: true });
        assert_eq!((models.len(), unreachable), (1, false));

        let ((engine, _, unreachable), _) = on("nope");
        assert_eq!((engine.name.as_str(), engine.usable, unreachable), ("nope", false, true));
    }


    /// Why: #3428.
    #[test]
    #[serial_test::serial]
    fn a_cached_machine_ledger_is_served_only_for_its_engine_and_lms() {
        let prev = std::env::var("DARKMUX_LMS_BIN").ok();
        unsafe { std::env::set_var("DARKMUX_LMS_BIN", "/nonexistent/darkmux-serve-test-lms-a") };
        let ledger = darkmux_profiles::engine::local().ledger();
        *super::MACHINE_RESOURCES_CACHE.lock().unwrap() =
            Some((super::machine_resources_key(), std::time::SystemTime::now(), ledger));
        let same = super::machine_resources_cached_fresh().is_some();
        unsafe { std::env::set_var("DARKMUX_LMS_BIN", "/nonexistent/darkmux-serve-test-lms-b") };
        let other = super::machine_resources_cached_fresh().is_some();
        unsafe { std::env::set_var("DARKMUX_LMS_BIN", "/nonexistent/darkmux-serve-test-lms-a") };
        let prev_engine = std::env::var("DARKMUX_DEFAULT_ENGINE").ok();
        unsafe { std::env::set_var("DARKMUX_DEFAULT_ENGINE", "darkmux-serve-test-engine") };
        let other_engine = super::machine_resources_cached_fresh().is_some();
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_LMS_BIN", v),
                None => std::env::remove_var("DARKMUX_LMS_BIN"),
            }
            match prev_engine {
                Some(v) => std::env::set_var("DARKMUX_DEFAULT_ENGINE", v),
                None => std::env::remove_var("DARKMUX_DEFAULT_ENGINE"),
            }
        }
        *super::MACHINE_RESOURCES_CACHE.lock().unwrap() = None;
        assert!(same, "a fresh ledger of this lms was not served");
        assert!(!other, "another lms's ledger was served");
        assert!(!other_engine, "another engine's ledger was served");
    }

    /// `lms` points at nothing, so the test never calls the real LM Studio. Why: #1286, #1821.
    #[tokio::test]
    #[serial_test::serial]
    async fn machine_memory_endpoint_returns_ledger_with_observer_stamps() {
        let prev = std::env::var("DARKMUX_LMS_BIN").ok();
        unsafe {
            std::env::set_var("DARKMUX_LMS_BIN", "/nonexistent/darkmux-serve-test-lms");
        }
        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/machine/resources")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_LMS_BIN", v),
                None => std::env::remove_var("DARKMUX_LMS_BIN"),
            }
        }
        assert_eq!(response.status(), StatusCode::OK, "expected 200 from /machine/resources");
        let bytes = to_bytes(response.into_body(), 256 * 1024).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).expect("JSON body");
        for key in [
            "schema_version",
            "generated_at_ms",
            "gather_ms",
            "limit_bytes",
            "limit_source",
            "pool",
            "pressure",
            "models",
            "machine",
            "attribution",
            "attribution_note",
            "messages",
            "cache_ttl_ms",
        ] {
            assert!(
                json.get(key).is_some(),
                "/machine/resources response missing key `{key}`: {json}"
            );
        }
        assert!(json["models"].is_array());
        assert!(json["machine"]["state"].is_string());
        assert!(
            json["messages"].as_array().is_some_and(|w| !w.is_empty()),
            "missing-lms probes must surface as messages: {json}"
        );
        // Why: #3428.
        assert_eq!(json["cache_ttl_ms"].as_u64(), Some(10_000));
    }

    /// Why: #316.
    #[tokio::test]
    #[serial_test::serial]
    async fn machine_resources_carries_the_engines_residents() {
        let tmp = TempDir::new().unwrap();
        let bin = fake_lms_with_one_resident(tmp.path());
        // The ledger is cached process-wide for 2 s; a sibling test would otherwise answer this one.
        *MACHINE_RESOURCES_CACHE.lock().unwrap() = None;
        let prev = std::env::var_os("DARKMUX_LMS_BIN");
        // SAFETY: #[serial]; restored below.
        unsafe { std::env::set_var("DARKMUX_LMS_BIN", &bin) };
        let response = build_router_local(PathBuf::new())
            .oneshot(Request::builder().uri("/machine/resources").body(Body::empty()).unwrap())
            .await
            .unwrap();
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_LMS_BIN", v),
                None => std::env::remove_var("DARKMUX_LMS_BIN"),
            }
        }
        let bytes = to_bytes(response.into_body(), 256 * 1024).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).expect("JSON body");
        let ids: Vec<&str> = json["models"].as_array().unwrap().iter().filter_map(|m| m["identifier"].as_str()).collect();
        assert_eq!(ids, vec!["darkmux:m"], "{json}");
    }

    /// Why: #2107, #1833, #2108.
    #[tokio::test]
    #[serial_test::serial]
    async fn machine_resources_endpoint_carries_the_daemon_load_block_once_sampled() {
        let prev = std::env::var("DARKMUX_LMS_BIN").ok();
        unsafe {
            std::env::set_var("DARKMUX_LMS_BIN", "/nonexistent/darkmux-serve-test-lms");
        }
        let ring = host_sampler::ring();
        ring.push_for_test(0, 50, 60, 70, 5);
        ring.push_for_test(2_000, 90, 65, 85, 6);
        ring.push_for_test(4_000, 40, 62, 30, 4);

        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/machine/resources")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_LMS_BIN", v),
                None => std::env::remove_var("DARKMUX_LMS_BIN"),
            }
        }
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 256 * 1024).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).expect("JSON body");

        let load = &json["load"];
        assert!(load.is_object(), "expected a `load` block: {json}");
        assert_eq!(load["now"]["cpu_pct"], 40, "now reflects the LATEST injected sample");
        assert_eq!(load["now"]["mem_pct"], 62);
        assert_eq!(load["now"]["gpu_pct"], 30);
        assert_eq!(load["now"]["sampled_at_ms"], 4_000);
        // Why: #2108.
        assert_eq!(load["now"]["sampler_cost_ms"], 4);
        assert_eq!(load["window"]["samples"], 3);
        assert_eq!(load["window"]["interval_ms"], 2_000, "measured, not nominal");
        assert_eq!(load["window"]["span_ms"], 4_000);
        assert_eq!(load["window"]["cpu_pct"]["max"], 90);
        assert_eq!(load["window"]["cpu_pct"]["mean"], 60.0);
        assert!(load["now"]["thermal"].is_null());
        assert!(load["window"]["energy_mwh"].is_null());
    }

    /// Why: #216.
    #[tokio::test]
    #[serial_test::serial]
    async fn machine_specs_endpoint_redacts_redis_password() {
        unsafe {
            std::env::set_var("DARKMUX_REDIS_URL", "redis://user:s3cr3t-p4ss@example.com:6379");
        }
        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/machine/specs")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        unsafe { std::env::remove_var("DARKMUX_REDIS_URL"); }

        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        let body_str = String::from_utf8_lossy(&bytes).into_owned();
        assert!(
            !body_str.contains("s3cr3t-p4ss"),
            "Redis password leaked through /machine/specs: {body_str}"
        );
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        // Why: #3072.
        assert_eq!(json["hub_configured"], true);
        assert!(!body_str.contains("example.com"), "the hub's host is not on the wire: {body_str}");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn machine_specs_endpoint_reports_machine_id_from_env() {
        unsafe {
            std::env::set_var("DARKMUX_MACHINE_ID", "test-laptop");
        }
        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/machine/specs")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        unsafe {
            std::env::remove_var("DARKMUX_MACHINE_ID");
        }
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            json["machine_id"].as_str(),
            Some("test-laptop"),
            "machine_id env not surfaced: {json}"
        );
        assert!(
            json.get("machine_tier").is_none(),
            "machine_tier must be absent post-#590: {json}"
        );
    }

    #[tokio::test]
    async fn flow_returns_empty_array_for_missing_date() {
        // Why: #701.
        let tmp = TempDir::new().unwrap();
        let app = build_router_local(tmp.path().to_path_buf());

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/flow/2999-01-01")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["records"], serde_json::json!([]));
        assert_eq!(body["count"], 0);
        assert_eq!(body["truncated"], false);
    }

    #[tokio::test]
    async fn flow_since_filters_records_inclusively() {
        // Why: #1173.
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("2026-07-03.jsonl"),
            "{\"ts\":\"2026-07-03T00:00:10Z\",\"action\":\"a\",\"session_id\":\"S\"}\n\
             {\"ts\":\"2026-07-03T00:00:20Z\",\"action\":\"b\",\"session_id\":\"S\"}\n\
             {\"ts\":\"2026-07-03T00:00:30Z\",\"action\":\"c\",\"session_id\":\"S\"}\n",
        )
        .unwrap();
        let app = build_router_local(tmp.path().to_path_buf());

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/flow/2026-07-03?since=2026-07-03T00:00:20Z")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let recs = body["records"].as_array().expect("the envelope's records").clone();
        let actions: Vec<&str> = recs.iter().filter_map(|r| r["action"].as_str()).collect();
        assert_eq!(actions, vec!["b", "c"], "since is inclusive; the earlier record drops");
    }

    #[tokio::test]
    async fn flow_without_since_returns_all_records() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("2026-07-03.jsonl"),
            "{\"ts\":\"2026-07-03T00:00:10Z\",\"action\":\"a\"}\n\
             {\"ts\":\"2026-07-03T00:00:20Z\",\"action\":\"b\"}\n",
        )
        .unwrap();
        let app = build_router_local(tmp.path().to_path_buf());

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/flow/2026-07-03")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let recs = body["records"].as_array().expect("the envelope's records");
        assert_eq!(recs.len(), 2, "no since → all records returned");
        assert_eq!(body["count"], 2, "count is the records length, as /flow-mission/:id has it");
    }

    #[tokio::test]
    async fn flow_days_lists_days_newest_first_with_summaries() {
        // Why: #691.
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("2026-05-14.jsonl"),
            "{\"_type\":\"schema\",\"version\":\"1.0.0\"}\n\
             {\"action\":\"dispatch.start\",\"handle\":\"coder\",\"session_id\":\"S1\",\"execution_id\":\"exec-S1\",\"mission_id\":\"demo\"}\n\
             {\"action\":\"dispatch.turn\",\"handle\":\"coder\",\"session_id\":\"S1\",\"execution_id\":\"exec-S1\",\"mission_id\":\"demo\"}\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join("2026-05-12.jsonl"),
            "{\"action\":\"operator.note\",\"handle\":\"x\"}\n",
        )
        .unwrap();
        fs::write(tmp.path().join("not-a-day.jsonl"), "garbage\n").unwrap();
        fs::write(tmp.path().join("README.txt"), "ignore me\n").unwrap();

        let app = build_router_local(tmp.path().to_path_buf());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/flow-days")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let days = json["days"].as_array().expect("days array");

        assert_eq!(days.len(), 2, "two valid date files (non-date files ignored)");
        assert_eq!(days[0]["date"], "2026-05-14");
        assert_eq!(days[1]["date"], "2026-05-12");
        assert_eq!(days[0]["records"], 2);
        assert_eq!(days[0]["dispatches"], 1);
        assert_eq!(days[0]["missions"], serde_json::json!(["demo"]));
        assert_eq!(days[1]["records"], 1);
        assert_eq!(days[1]["dispatches"], 0);
        assert_eq!(days[1]["missions"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn flow_days_empty_dir_is_empty_array() {
        let tmp = TempDir::new().unwrap();
        let app = build_router_local(tmp.path().to_path_buf());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/flow-days")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["days"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn flow_missions_rolls_up_a_mission_across_days() {
        // Why: #691.
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("2026-05-12.jsonl"),
            "{\"_type\":\"schema\",\"version\":\"1.0.0\"}\n\
             {\"action\":\"dispatch.start\",\"session_id\":\"S1\",\"execution_id\":\"exec-S1\",\"mission_id\":\"m1\",\"machine_id\":\"studio\",\"ts\":\"2026-05-12T10:00:00Z\"}\n\
             {\"action\":\"dispatch.turn\",\"session_id\":\"S1\",\"execution_id\":\"exec-S1\",\"mission_id\":\"m1\",\"machine_id\":\"studio\",\"ts\":\"2026-05-12T10:01:00Z\"}\n",
        ).unwrap();
        fs::write(
            tmp.path().join("2026-05-14.jsonl"),
            "{\"action\":\"dispatch.start\",\"session_id\":\"S2\",\"execution_id\":\"exec-S2\",\"mission_id\":\"m1\",\"machine_id\":\"laptop\",\"ts\":\"2026-05-14T09:00:00Z\"}\n\
             {\"action\":\"dispatch.turn\",\"session_id\":\"S2\",\"execution_id\":\"exec-S2\",\"mission_id\":\"m1\",\"machine_id\":\"laptop\",\"ts\":\"2026-05-14T09:01:00Z\"}\n\
             {\"action\":\"dispatch.start\",\"session_id\":\"S3\",\"execution_id\":\"exec-S3\",\"mission_id\":\"m2\",\"machine_id\":\"studio\",\"ts\":\"2026-05-14T09:05:00Z\"}\n",
        ).unwrap();

        let app = build_router_local(tmp.path().to_path_buf());
        let response = app
            .oneshot(Request::builder().uri("/flow-missions").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let missions = json["missions"].as_array().expect("missions array");
        assert_eq!(missions.len(), 2, "two distinct missions");
        let m1 = missions.iter().find(|m| m["mission_id"] == "m1").expect("m1 present");
        assert_eq!(m1["records"], 4, "m1's records span BOTH day files");
        assert_eq!(m1["dispatches"], 2, "S1 + S2");
        assert_eq!(m1["first_date"], "2026-05-12");
        assert_eq!(m1["last_date"], "2026-05-14");
        assert_eq!(m1["first_ts"], "2026-05-12T10:00:00Z");
        assert_eq!(m1["last_ts"], "2026-05-14T09:01:00Z");
        assert_eq!(m1["machines"], serde_json::json!(["laptop", "studio"]));
        assert_eq!(missions[0]["mission_id"], "m2");
    }

    /// Why: #3428.
    #[test]
    #[serial_test::serial]
    fn a_repeated_missions_scan_rereads_only_the_day_files_that_changed() {
        use std::io::Write;
        let reads = || super::MISSION_DAY_FILE_READS.load(std::sync::atomic::Ordering::Relaxed);
        let tmp = TempDir::new().unwrap();
        let rec = |mission: &str, exec: &str, ts: &str| {
            format!("{{\"action\":\"dispatch.start\",\"execution_id\":\"{exec}\",\"mission_id\":\"{mission}\",\"machine_id\":\"laptop\",\"ts\":\"{ts}\"}}\n")
        };
        fs::write(tmp.path().join("2026-05-12.jsonl"), rec("m1", "exec-00000001-0000-0001", "2026-05-12T10:00:00Z")).unwrap();
        fs::write(tmp.path().join("2026-05-14.jsonl"), rec("m1", "exec-00000002-0000-0001", "2026-05-14T09:00:00Z")).unwrap();
        let before = reads();
        let first = super::scan_flow_missions(tmp.path(), &[]);
        assert_eq!(reads() - before, 2);
        let before = reads();
        let second = super::scan_flow_missions(tmp.path(), &[]);
        assert_eq!(reads() - before, 0, "nothing changed, nothing re-read");
        assert_eq!(serde_json::to_value(&first).unwrap(), serde_json::to_value(&second).unwrap());

        let mut today = fs::OpenOptions::new().append(true).open(tmp.path().join("2026-05-14.jsonl")).unwrap();
        today.write_all(rec("m2", "exec-00000003-0000-0001", "2026-05-14T09:05:00Z").as_bytes()).unwrap();
        drop(today);
        let before = reads();
        let third = super::scan_flow_missions(tmp.path(), &[]);
        assert_eq!(reads() - before, 1, "only the day that grew");
        assert_eq!(third.len(), 2, "the appended mission shows");
        let m1 = third.iter().find(|m| m.mission_id == "m1").unwrap();
        assert_eq!((m1.records, m1.dispatches, m1.first_date.as_str()), (2, 2, "2026-05-12"));

        // A coarse-mtime filesystem: the length alone says the file changed.
        let path = tmp.path().join("2026-05-14.jsonl");
        let stamped = fs::metadata(&path).unwrap().modified().unwrap();
        let mut today = fs::OpenOptions::new().append(true).open(&path).unwrap();
        today.write_all(rec("m3", "exec-00000004-0000-0001", "2026-05-14T09:06:00Z").as_bytes()).unwrap();
        today.set_modified(stamped).unwrap();
        drop(today);
        let fourth = super::scan_flow_missions(tmp.path(), &[]);
        assert_eq!(fourth.len(), 3, "a grown file is re-read though its mtime did not move");
    }

    /// Why: #3435.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_day_file_that_could_not_be_read_is_read_again() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("2026-05-12.jsonl");
        fs::write(&path, "{\"action\":\"dispatch.start\",\"execution_id\":\"exec-00000001-0000-0001\",\"mission_id\":\"m1\",\"ts\":\"2026-05-12T10:00:00Z\"}\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        let during = super::scan_flow_missions(tmp.path(), &[]);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        if fs::File::open(&path).is_ok() && !during.is_empty() {
            eprintln!("skipping: running with permission to read a 0o000 file");
            return;
        }
        let after = super::scan_flow_missions(tmp.path(), &[]);
        assert!(during.is_empty());
        assert_eq!(after.len(), 1, "readable again: its mission shows");
    }

    /// Why: #1705.
    #[test]
    fn scan_flow_missions_includes_a_mission_seen_only_in_the_fleet_stream() {
        let tmp = TempDir::new().unwrap(); // deliberately empty
        let fleet = vec![serde_json::json!({
            "action": "dispatch.start",
            "session_id": "S-peer",
            "mission_id": "m-on-the-hub",
            "machine_id": "m1-max-32gb-studio",
            "machine_uid": "PEER-UID",
            "ts": "2026-05-14T09:00:00Z",
        })];
        let missions = super::scan_flow_missions(tmp.path(), &fleet);
        let m = missions
            .iter()
            .find(|m| m.mission_id == "m-on-the-hub")
            .expect("a peer's mission must appear in the missions lens");
        assert_eq!(m.records, 1);
        assert_eq!(m.machines, vec!["m1-max-32gb-studio".to_string()]);
        assert_eq!(m.first_date, "2026-05-14", "the date comes from the record's own ts");
    }

    /// Why: #4049.
    #[test]
    fn a_route_record_alone_is_no_mission_in_the_catalog() {
        let tmp = TempDir::new().unwrap();
        let record = |action: &str| serde_json::json!({
            "action": action, "session_id": "S1", "mission_id": "dispatch-coder-1", "machine_id": "laptop", "ts": "2026-05-14T09:00:00Z",
        });
        let listed = |fleet: &[serde_json::Value]| -> Vec<u64> {
            super::scan_flow_missions(tmp.path(), fleet).iter().map(|m| m.records).collect()
        };
        assert_eq!(listed(&[record("dispatch.route")]), [0; 0]);
        assert_eq!(listed(&[record("dispatch.route"), record("mission.start")]), [2], "with work of its own, both count");
    }

    /// `records` is the one field a double fold inflates.
    #[test]
    fn scan_flow_missions_counts_a_record_in_both_sinks_exactly_once() {
        let tmp = TempDir::new().unwrap();
        let record = serde_json::json!({
            "action": "dispatch.start",
            "session_id": "S-mine",
            "execution_id": "exec-mine",
            "mission_id": "m-mine",
            "machine_id": "MacBook-Pro",
            "machine_uid": "MY-UID",
            "ts": "2026-05-14T09:00:00Z",
        });
        fs::write(
            tmp.path().join("2026-05-14.jsonl"),
            format!("{}\n", serde_json::to_string(&record).unwrap()),
        )
        .unwrap();
        let missions = super::scan_flow_missions(tmp.path(), std::slice::from_ref(&record));
        let m = missions.iter().find(|m| m.mission_id == "m-mine").expect("mission present");
        assert_eq!(
            m.records, 1,
            "a record present in both sinks must be counted once — without the shared \
             identity de-dup this reads 2, and every local dispatch is double-counted"
        );
    }

    /// A map's items share a session, so the catalog counts executions.
    #[test]
    fn catalog_counts_executions_not_sessions_for_a_three_item_map() {
        let tmp = TempDir::new().unwrap();
        let lines: Vec<String> = (1..=3)
            .map(|i| {
                serde_json::to_string(&serde_json::json!({
                    "action": "dispatch.start",
                    "session_id": "S-map",
                    "execution_id": format!("exec-0000000{i}-0000-0001"),
                    "mission_id": "m-map",
                    "machine_id": "MacBook-Pro",
                    "ts": format!("2026-05-14T09:0{i}:00Z"),
                }))
                .unwrap()
            })
            .collect();
        fs::write(tmp.path().join("2026-05-14.jsonl"), lines.join("\n") + "\n").unwrap();
        let days = super::scan_flow_days(tmp.path());
        assert_eq!(days[0].dispatches, 3, "day picker counts executions");
        let missions = super::scan_flow_missions(tmp.path(), &[]);
        let m = missions.iter().find(|m| m.mission_id == "m-map").expect("mission present");
        assert_eq!(m.dispatches, 3, "missions lens counts executions");
    }

    #[tokio::test]
    async fn flow_mission_returns_records_across_days_chronologically() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("2026-05-12.jsonl"),
            "{\"session_id\":\"S1\",\"mission_id\":\"m1\",\"ts\":\"2026-05-12T10:00:00Z\"}\n",
        ).unwrap();
        fs::write(
            tmp.path().join("2026-05-14.jsonl"),
            "{\"session_id\":\"S2\",\"mission_id\":\"m1\",\"ts\":\"2026-05-14T09:00:00Z\"}\n\
             {\"session_id\":\"S3\",\"mission_id\":\"m2\",\"ts\":\"2026-05-14T09:05:00Z\"}\n",
        ).unwrap();
        let app = build_router_local(tmp.path().to_path_buf());
        let response = app
            .oneshot(Request::builder().uri("/flow-mission/m1").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let records = json["records"].as_array().expect("records array");
        assert_eq!(records.len(), 2, "both m1 records across days; m2 excluded");
        assert_eq!(json["truncated"], false);
        assert_eq!(records[0]["ts"], "2026-05-12T10:00:00Z");
        assert_eq!(records[1]["ts"], "2026-05-14T09:00:00Z");
    }

    #[test]
    fn a_replay_parses_only_the_day_files_that_hold_its_id() {
        let tmp = TempDir::new().unwrap();
        let day = |date: &str, mission: &str, session: &str, n: usize| {
            let line = format!("{{\"session_id\":\"{session}\",\"mission_id\":\"{mission}\",\"ts\":\"{date}T10:00:00Z\"}}\n");
            fs::write(tmp.path().join(format!("{date}.jsonl")), line.repeat(n)).unwrap();
        };
        day("2026-05-12", "m-old", "s-old", 50);
        day("2026-05-13", "m1", "s1", 3);
        day("2026-05-14", "m-new", "s-new", 70);
        let empty = crate::FleetRecords::default();
        for (field, id) in [("mission_id", "m1"), ("session_id", "s1")] {
            let (records, truncated, scanned) = super::collect_records_by_field(tmp.path(), empty.clone(), field, id);
            assert_eq!((records.len(), truncated), (3, false), "{field}");
            assert_eq!(scanned, 3, "{field}: only the day that holds {id} is parsed");
        }
        let (records, _, scanned) = super::collect_records_by_field(tmp.path(), empty.clone(), "session_id", "s-nowhere");
        assert_eq!((records.len(), scanned), (0, 0), "an id no day holds parses nothing");
        let mut f = fs::OpenOptions::new().append(true).open(tmp.path().join("2026-05-14.jsonl")).unwrap();
        std::io::Write::write_all(&mut f, b"{\"session_id\":\"s1\",\"mission_id\":\"m1\",\"ts\":\"2026-05-14T11:00:00Z\"}\n").unwrap();
        let (records, _, _) = super::collect_records_by_field(tmp.path(), empty, "session_id", "s1");
        assert_eq!(records.len(), 4);
        assert_eq!(records[3]["ts"], "2026-05-14T11:00:00Z");
    }

    #[tokio::test]
    async fn flow_mission_names_the_step_a_session_meant() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("2026-05-12.jsonl"),
            "{\"session_id\":\"m1.step.judge-1\",\"mission_id\":\"m1\",\"ts\":\"2026-05-12T10:00:00Z\",\"payload\":{\"total_tokens\":5}}\n",
        ).unwrap();
        let json = get_json(&tmp, "/flow-mission/m1").await;
        assert_eq!(json["records"][0]["payload"]["step_id"], "judge-1", "{json}");
    }

    #[tokio::test]
    async fn flow_dispatch_returns_only_that_sessions_records() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("2026-05-12.jsonl"),
            "{\"session_id\":\"S1\",\"mission_id\":\"m1\",\"ts\":\"2026-05-12T10:00:00Z\"}\n\
             {\"session_id\":\"S2\",\"mission_id\":\"m1\",\"ts\":\"2026-05-12T10:05:00Z\"}\n",
        ).unwrap();
        let app = build_router_local(tmp.path().to_path_buf());
        let response = app
            .oneshot(Request::builder().uri("/flow-dispatch/S1").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let records = json["records"].as_array().expect("records array");
        assert_eq!(records.len(), 1, "only S1 (S2 excluded)");
        assert_eq!(records[0]["session_id"], "S1");
    }

    #[tokio::test]
    async fn flow_dispatch_meta_stamps_the_bounded_scan_cost() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("2026-05-11.jsonl"),
            "{\"ts\":\"2026-05-11T10:00:00Z\",\"action\":\"machine.telemetry\",\"machine_uid\":\"m-1\",\"payload\":{\"cpu\":1}}\n",
        ).unwrap();
        fs::write(
            tmp.path().join("2026-05-12.jsonl"),
            "{\"ts\":\"2026-05-12T10:00:00Z\",\"action\":\"dispatch.start\",\"session_id\":\"S1\",\"machine_uid\":\"m-1\"}\n\
             {\"ts\":\"2026-05-12T10:00:05Z\",\"action\":\"machine.telemetry\",\"machine_uid\":\"m-1\",\"payload\":{\"cpu\":2}}\n\
             {\"ts\":\"2026-05-12T10:00:10Z\",\"action\":\"dispatch.complete\",\"session_id\":\"S1\",\"machine_uid\":\"m-1\"}\n",
        ).unwrap();
        fs::write(
            tmp.path().join("2026-05-13.jsonl"),
            "{\"ts\":\"2026-05-13T10:00:00Z\",\"action\":\"machine.telemetry\",\"machine_uid\":\"m-1\",\"payload\":{\"cpu\":3}}\n",
        ).unwrap();
        let app = build_router_local(tmp.path().to_path_buf());
        let response = app
            .oneshot(Request::builder().uri("/flow-dispatch/S1").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let meta = &json["meta"];
        assert!(meta["scan_ms"].is_u64(), "scan_ms must be present: {meta}");
        assert!(meta["records_scanned"].is_u64(), "records_scanned must be present: {meta}");
        assert_eq!(
            meta["days_scanned"], 1,
            "the run's window sits entirely in 2026-05-12 — the 05-11/05-13 files must not be opened: {meta}"
        );
        let telemetry: Vec<&serde_json::Value> =
            json["records"].as_array().unwrap().iter().filter(|r| r["action"] == "machine.telemetry").collect();
        assert_eq!(telemetry.len(), 1, "only the in-window, same-day sample joins: {:?}", json["records"]);
        assert_eq!(telemetry[0]["payload"]["cpu"], serde_json::json!(2));
    }

    #[tokio::test]
    async fn flow_catalog_rejects_invalid_id() {
        let tmp = TempDir::new().unwrap();
        let app = build_router_local(tmp.path().to_path_buf());
        let long = "a".repeat(200); // > 128-char cap → invalid
        let response = app
            .oneshot(
                Request::builder()
                    .uri(format!("/flow-mission/{long}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn flow_returns_400_for_malformed_date() {
        let tmp = TempDir::new().unwrap();
        let app = build_router_local(tmp.path().to_path_buf());

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/flow/not-a-date")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // Why: #701.
        let response2 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/flow/2026-05-14.jsonl")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response2.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn flow_returns_records_as_json_array_when_present() {
        // The config tier is empty under test-support; drop the env Redis URL so the local file is read. Why: #811.
        unsafe { std::env::remove_var("DARKMUX_REDIS_URL"); }
        let tmp = TempDir::new().unwrap();
        let content = "{\"_type\":\"schema\",\"version\":\"1.0.0\"}\n{\"action\":\"x\",\"handle\":\"test\"}\n";
        fs::write(tmp.path().join("2026-05-14.jsonl"), content).unwrap();

        let app = build_router_local(tmp.path().to_path_buf());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/flow/2026-05-14")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let ct = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        assert!(ct.starts_with("application/json"), "content-type was `{ct}`");

        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let arr = body["records"].clone();
        let items = arr.as_array().expect("expected a JSON array");
        assert_eq!(items.len(), 1, "the schema header is excluded — only the real record remains");
        assert!(
            items.iter().any(|r| r["handle"] == "test"),
            "the dispatch record should be present: {arr}"
        );
    }

    #[tokio::test]
    /// Serial: a sibling test sets `DARKMUX_DAEMON_CORS_ORIGINS`. Why: #270, #273.
    #[serial_test::serial]
    async fn cors_denies_localhost_origin_by_default() {
        unsafe { std::env::remove_var("DARKMUX_DAEMON_CORS_ORIGINS"); }
        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .header("Origin", "http://localhost:5173")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert!(
            !response.headers().contains_key("access-control-allow-origin"),
            "localhost origin must NOT receive CORS headers by default (#273)"
        );
    }

    /// Why: #273.
    #[tokio::test]
    #[serial_test::serial]
    async fn cors_denies_loopback_ip_origin_by_default() {
        unsafe { std::env::remove_var("DARKMUX_DAEMON_CORS_ORIGINS"); }
        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .header("Origin", "http://127.0.0.1:8765")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert!(
            !response.headers().contains_key("access-control-allow-origin"),
            "127.0.0.1 origin must NOT receive CORS headers by default (#273)"
        );
    }

    /// Why: #273, #2155.
    #[tokio::test]
    #[serial_test::serial]
    async fn cors_allows_origin_in_env_override() {
        unsafe {
            std::env::set_var(
                "DARKMUX_DAEMON_CORS_ORIGINS",
                "http://localhost:5173,http://localhost:3000",
            );
        }
        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .header("Origin", "http://localhost:5173")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        unsafe { std::env::remove_var("DARKMUX_DAEMON_CORS_ORIGINS"); }

        assert!(
            response.headers().contains_key("access-control-allow-origin"),
            "origin in DARKMUX_DAEMON_CORS_ORIGINS must receive CORS headers (#273)"
        );
    }

    // Under test-support only the env tier resolves a serve token and read auth. Why: #881, #811.

    const TEST_TOKEN: &str = "sek-test-12345";

    /// Why: #2988.
    #[derive(Clone, Copy, Debug)]
    enum AuthEnv {
        Off,
        TokenOnly,
        ReadAuth,
        ReadAuthNoToken,
    }

    fn apply_auth_env(a: AuthEnv) {
        let (token, read) = match a {
            AuthEnv::Off => (false, false),
            AuthEnv::TokenOnly => (true, false),
            AuthEnv::ReadAuth => (true, true),
            AuthEnv::ReadAuthNoToken => (false, true),
        };
        unsafe {
            if token {
                std::env::set_var("DARKMUX_SERVE_TOKEN", TEST_TOKEN);
            } else {
                std::env::remove_var("DARKMUX_SERVE_TOKEN");
            }
            if read {
                std::env::set_var("DARKMUX_SERVE_READ_AUTH", "on");
            } else {
                std::env::remove_var("DARKMUX_SERVE_READ_AUTH");
            }
        }
    }

    fn set_read_auth_env() {
        apply_auth_env(AuthEnv::ReadAuth);
    }

    fn clear_auth_env() {
        apply_auth_env(AuthEnv::Off);
    }

    async fn read_status(
        auth: AuthEnv,
        peer: ConnectInfo<SocketAddr>,
        uri: &str,
        headers: &[(&str, &str)],
    ) -> StatusCode {
        apply_auth_env(auth);
        let app = build_router_local(PathBuf::new());
        let mut b = Request::builder().uri(uri);
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let mut req = b.body(Body::empty()).unwrap();
        req.extensions_mut().insert(peer);
        let resp = app.oneshot(req).await.unwrap();
        clear_auth_env();
        resp.status()
    }
    fn remote_peer() -> ConnectInfo<SocketAddr> {
        ConnectInfo("10.0.0.9:5555".parse::<SocketAddr>().unwrap())
    }

    /// Why: #1663.
    fn loopback_peer() -> ConnectInfo<SocketAddr> {
        ConnectInfo(crate::local_peer::operator("127.0.0.1:5555".parse::<SocketAddr>().unwrap()))
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn flow_open_on_loopback_even_with_token() {
        // The peer is stated, not implied by an absent `ConnectInfo`. Why: #1663.
        set_read_auth_env();
        let app = build_router_local(PathBuf::new());
        let mut req = Request::builder().uri("/flow-days").body(Body::empty()).unwrap();
        req.extensions_mut().insert(loopback_peer());
        let resp = app.oneshot(req).await.unwrap();
        clear_auth_env();
        assert_ne!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_absent_peer_address_requires_the_token_rather_than_assuming_loopback() {
        // No peer information means no exemption. Why: #1663.
        set_read_auth_env();
        // The bare router: the absent peer is the condition under test.
        let app = build_router(PathBuf::new());
        let resp = app
            .oneshot(Request::builder().uri("/flow-days").body(Body::empty()).unwrap())
            .await
            .unwrap();
        clear_auth_env();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "an unknown peer must be treated as remote — absence of evidence is not evidence of loopback"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_absent_peer_address_still_passes_when_it_carries_the_token() {
        // Control: an unknown peer with a valid token is still authorized.
        set_read_auth_env();
        let app = build_router(PathBuf::new());
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/flow-days")
                    .header("Authorization", format!("Bearer {TEST_TOKEN}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        clear_auth_env();
        assert_ne!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn flow_requires_token_from_remote_peer() {
        set_read_auth_env();
        let app = build_router_local(PathBuf::new());
        let mut req = Request::builder().uri("/flow-days").body(Body::empty()).unwrap();
        req.extensions_mut().insert(remote_peer());
        let resp = app.oneshot(req).await.unwrap();
        clear_auth_env();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    /// Why: #1247, #1262.
    #[tokio::test]
    #[serial_test::serial]
    async fn lab_runs_requires_token_from_remote_peer() {
        set_read_auth_env();
        let app = build_router_local(PathBuf::new());
        let mut req = Request::builder().uri("/lab/runs").body(Body::empty()).unwrap();
        req.extensions_mut().insert(remote_peer());
        let resp = app.oneshot(req).await.unwrap();
        clear_auth_env();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn flow_accepts_remote_peer_with_token() {
        set_read_auth_env();
        let app = build_router_local(PathBuf::new());
        let mut req = Request::builder()
            .uri("/flow-days")
            .header("Authorization", format!("Bearer {TEST_TOKEN}"))
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(remote_peer());
        let resp = app.oneshot(req).await.unwrap();
        clear_auth_env();
        assert_ne!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    // `tailscale serve` proxies every peer to loopback, so the gate asks `is_local_request`. Why: #2988.

    async fn loopback_flow_status(auth: AuthEnv, headers: &[(&str, &str)]) -> StatusCode {
        read_status(auth, loopback_peer(), "/flow-days", headers).await
    }

    const BEARER: &str = "Bearer sek-test-12345";

    #[tokio::test]
    #[serial_test::serial]
    async fn auth_on_plain_loopback_is_allowed_without_the_token() {
        assert_ne!(loopback_flow_status(AuthEnv::ReadAuth, &[]).await, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn auth_on_loopback_with_x_forwarded_for_and_no_token_is_refused() {
        let status = loopback_flow_status(AuthEnv::ReadAuth, &[("X-Forwarded-For", "100.64.0.7")]).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "a tailnet peer behind `tailscale serve` is not loopback");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn auth_on_loopback_with_x_forwarded_for_and_the_token_is_allowed() {
        let status = loopback_flow_status(
            AuthEnv::ReadAuth,
            &[("X-Forwarded-For", "100.64.0.7"), ("Authorization", BEARER)],
        )
        .await;
        assert_ne!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn auth_on_loopback_with_tailscale_user_login_and_no_token_is_refused() {
        let status =
            loopback_flow_status(AuthEnv::ReadAuth, &[("Tailscale-User-Login", "someone@example.com")]).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn auth_on_loopback_with_forwarded_and_no_token_is_refused() {
        let status = loopback_flow_status(AuthEnv::ReadAuth, &[("Forwarded", "for=100.64.0.7")]).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn auth_off_every_loopback_shape_is_allowed() {
        clear_auth_env();
        assert!(!darkmux_flow::serve_token_present(), "the default resolves no token");
        for headers in [
            &[][..],
            &[("X-Forwarded-For", "100.64.0.7")][..],
            &[("X-Forwarded-For", "100.64.0.7"), ("Authorization", BEARER)][..],
            &[("Tailscale-User-Login", "someone@example.com")][..],
            &[("Forwarded", "for=100.64.0.7")][..],
        ] {
            assert_ne!(loopback_flow_status(AuthEnv::Off, headers).await, StatusCode::UNAUTHORIZED, "{headers:?}");
        }
    }

    /// Why: #2988.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_fleet_token_with_read_auth_off_leaves_reads_open() {
        let proxied = [("X-Forwarded-For", "100.64.0.7"), ("Tailscale-User-Login", "someone@example.com")];
        for uri in ["/", "/flow-days", "/runs", "/flow-dispatch/some-session", "/mission/m/graph.json"] {
            let s = read_status(AuthEnv::TokenOnly, loopback_peer(), uri, &proxied).await;
            assert_ne!(s, StatusCode::UNAUTHORIZED, "proxied {uri}");
            let s = read_status(AuthEnv::TokenOnly, remote_peer(), uri, &[]).await;
            assert_ne!(s, StatusCode::UNAUTHORIZED, "remote {uri}");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn read_auth_on_without_a_token_fails_closed() {
        let s = read_status(AuthEnv::ReadAuthNoToken, remote_peer(), "/flow-days", &[]).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        let s = read_status(AuthEnv::ReadAuthNoToken, loopback_peer(), "/flow-days", &[("X-Forwarded-For", "100.64.0.7")]).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        let s = read_status(AuthEnv::ReadAuthNoToken, loopback_peer(), "/flow-days", &[]).await;
        assert_ne!(s, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn the_read_router_starts_no_work() {
        for auth in [AuthEnv::Off, AuthEnv::TokenOnly] {
            apply_auth_env(auth);
            let app = build_router_local(PathBuf::new());
            for uri in ["/", "/flow-days", "/runs", "/panel/doctor", "/flow-dispatch/s"] {
                let mut req = Request::builder().method("POST").uri(uri).body(Body::empty()).unwrap();
                req.extensions_mut().insert(loopback_peer());
                let resp = app.clone().oneshot(req).await.unwrap();
                assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED, "{auth:?} POST {uri}");
            }
            clear_auth_env();
        }
    }

    async fn loopback_health(headers: &[(&str, &str)]) -> serde_json::Value {
        let app = build_router_local(PathBuf::new());
        let mut b = Request::builder().uri("/health");
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let mut req = b.body(Body::empty()).unwrap();
        req.extensions_mut().insert(loopback_peer());
        let resp = app.oneshot(req).await.unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn health_reports_token_presence_to_this_machine_only() {
        let k = "DARKMUX_SERVE_TOKEN";
        let prev = std::env::var(k).ok();
        unsafe { std::env::set_var(k, "not-a-real-token") };
        let set = loopback_health(&[]).await;
        let proxied = loopback_health(&[("X-Forwarded-For", "100.64.0.7")]).await;
        unsafe { std::env::remove_var(k) };
        let unset = loopback_health(&[]).await;
        unsafe {
            if let Some(v) = prev {
                std::env::set_var(k, v)
            }
        }
        assert_eq!(set["fleet_token_set"], true, "{set}");
        assert!(proxied["fleet_token_set"].is_null(), "{proxied}");
        assert_eq!(unset["fleet_token_set"], false, "{unset}");
        assert!(!set.to_string().contains("not-a-real-token"), "the value never appears");
    }

    /// Why: #3423, #3418.
    #[tokio::test]
    #[serial_test::serial]
    async fn health_reports_whether_the_daemon_finds_docker_to_this_machine_only() {
        // Its own process: it empties `PATH`, which a sibling test spawning git would read.
        darkmux_types::run_in_own_process!();
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join("docker"), "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path().join("docker"), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let prev = std::env::var_os("PATH");
        unsafe { std::env::set_var("PATH", dir.path()) };
        let found = loopback_health(&[]).await;
        let proxied = loopback_health(&[("X-Forwarded-For", "100.64.0.7")]).await;
        unsafe { std::env::set_var("PATH", "/nonexistent-darkmux-test-dir") };
        let missing = loopback_health(&[]).await;
        unsafe {
            match prev {
                Some(v) => std::env::set_var("PATH", v),
                None => std::env::remove_var("PATH"),
            }
        }
        assert_eq!(found["docker_on_path"], true, "{found}");
        assert!(proxied["docker_on_path"].is_null(), "{proxied}");
        assert_eq!(missing["docker_on_path"], false, "{missing}");
        assert!(!found.to_string().contains(&dir.path().display().to_string()), "the path never appears");
        // Why: #3112.
        assert_eq!(found["sandbox"], "docker", "{found}");
        assert!(proxied["sandbox"].is_null(), "{proxied}");
    }

    /// Why: #3112.
    #[tokio::test]
    #[serial_test::serial]
    async fn health_names_the_daemons_own_sandbox_and_the_configured_one() {
        darkmux_types::run_in_own_process!();
        let home = tempfile::TempDir::new().unwrap();
        let (prev_home, prev_sb) = (std::env::var_os("DARKMUX_HOME"), std::env::var_os("DARKMUX_SANDBOX"));
        unsafe {
            std::env::set_var("DARKMUX_HOME", home.path());
            std::env::remove_var("DARKMUX_SANDBOX");
        }
        std::fs::write(home.path().join("config.json"), r#"{"runtime": {"sandbox": "docker"}}"#).unwrap();
        let docker = loopback_health(&[]).await;
        let seatbelt_here = darkmux_sandbox::SeatbeltBackend::available();
        if seatbelt_here {
            std::fs::write(home.path().join("config.json"), r#"{"runtime": {"sandbox": "seatbelt"}}"#).unwrap();
        }
        let after_set = loopback_health(&[]).await;
        unsafe {
            match prev_home { Some(v) => std::env::set_var("DARKMUX_HOME", v), None => std::env::remove_var("DARKMUX_HOME") }
            if let Some(v) = prev_sb { std::env::set_var("DARKMUX_SANDBOX", v) }
        }
        assert_eq!(docker["sandbox"], "docker", "{docker}");
        assert_eq!(docker["sandbox_configured"], "docker", "{docker}");
        if seatbelt_here {
            assert_eq!(after_set["sandbox"], "docker", "this daemon keeps its start-time setting: {after_set}");
            assert_eq!(after_set["sandbox_configured"], "seatbelt", "what a process started now runs in: {after_set}");
            assert!(!after_set["docker_on_path"].is_null(), "its own work still needs docker: {after_set}");
        }
        let src = include_str!("lib.rs");
        assert!(!src.contains("fn pin_sandbox_for_children"), "the daemon pins no sandbox into its children's environment");
    }

    /// Why: #3112.
    #[tokio::test]
    #[serial_test::serial]
    async fn health_under_seatbelt_names_it_and_asks_nothing_of_docker() {
        darkmux_types::run_in_own_process!();
        if !darkmux_sandbox::SeatbeltBackend::available() {
            return; // Seatbelt is refused off macOS; nothing to show here.
        }
        let prev = std::env::var_os("DARKMUX_SANDBOX");
        unsafe { std::env::set_var("DARKMUX_SANDBOX", "seatbelt") };
        let health = loopback_health(&[]).await;
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_SANDBOX", v),
                None => std::env::remove_var("DARKMUX_SANDBOX"),
            }
        }
        assert_eq!(health["sandbox"], "seatbelt", "{health}");
        assert!(health["docker_on_path"].is_null(), "{health}");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn health_reports_the_hub_link_to_this_machine_only() {
        use darkmux_flow::HubLink;
        darkmux_flow::set_hub_link_for_tests(Some(HubLink::Unreachable {
            since: "2026-10-01T03:04:05Z".into(),
            reason: "Connection refused (os error 61)".into(),
        }));
        let down = loopback_health(&[]).await;
        let down_proxied = loopback_health(&[("X-Forwarded-For", "100.64.0.7")]).await;
        darkmux_flow::set_hub_link_for_tests(Some(HubLink::Connected));
        let up = loopback_health(&[]).await;
        darkmux_flow::set_hub_link_for_tests(None);
        let none = loopback_health(&[]).await;
        assert_eq!(down["hub_link"]["state"], "unreachable", "{down}");
        assert_eq!(down["hub_link"]["since"], "2026-10-01T03:04:05Z", "{down}");
        assert_eq!(down["hub_link"]["reason"], "Connection refused (os error 61)", "{down}");
        assert!(down_proxied["hub_link"].is_null(), "a peer is not told: {down_proxied}");
        assert_eq!(up["hub_link"]["state"], "connected", "{up}");
        assert!(none["hub_link"].is_null(), "no hub configured: {none}");
    }

    /// Why: #2916.
    #[tokio::test]
    #[serial_test::serial]
    async fn health_withholds_this_machine_fields_from_a_proxied_loopback_request() {
        *crate::fleet_listener::LISTENER_BUSY.lock().unwrap() =
            Some(darkmux_types::config::BusyPolicy::Queue);
        let local = loopback_health(&[]).await;
        assert!(local["open_file_limit"].is_number(), "this machine sees its own limit: {local}");
        assert_eq!(local["fleet_busy"]["policy"], "queue", "{local}");
        for proxied in [
            ("X-Forwarded-For", "100.64.0.7"),
            ("Tailscale-User-Login", "someone@example.com"),
            ("Forwarded", "for=100.64.0.7"),
        ] {
            let v = loopback_health(&[proxied]).await;
            assert!(v["open_file_limit"].is_null(), "{proxied:?} is a peer, not this machine: {v}");
            assert!(v["fleet_busy"].is_null(), "{proxied:?}: {v}");
        }
        // Process-global: leave it as the process started.
        *crate::fleet_listener::LISTENER_BUSY.lock().unwrap() = None;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn health_gives_a_non_local_caller_only_the_coarse_listener_word_and_no_file_limit() {
        *crate::fleet_listener::LISTENER_STATE.lock().unwrap() =
            Some(("listening", "listening on 100.64.0.2:8766".to_string()));
        let local = loopback_health(&[]).await;
        let proxied = loopback_health(&[("X-Forwarded-For", "100.64.0.7")]).await;
        *crate::fleet_listener::LISTENER_STATE.lock().unwrap() = None;
        assert_eq!(local["fleet_listener"], "listening on 100.64.0.2:8766", "{local}");
        assert!(local["open_file_limit"].is_number(), "{local}");
        assert_eq!(proxied["fleet_listener"], "listening", "a peer learns the word, not the address: {proxied}");
        assert!(!proxied.to_string().contains("100.64.0.2"), "{proxied}");
        assert!(proxied["open_file_limit"].is_null(), "{proxied}");
    }

    /// Written out on purpose: a test iterating `PROXY_HEADERS` stays green when an entry is deleted.
    #[tokio::test]
    #[serial_test::serial]
    async fn each_proxy_header_alone_makes_a_loopback_request_non_local() {
        const EXPECTED: [&str; 15] = [
            "x-forwarded-for",
            "x-forwarded-host",
            "x-forwarded-proto",
            "x-forwarded-port",
            "x-forwarded-server",
            "x-real-ip",
            "forwarded",
            "via",
            "cf-connecting-ip",
            "true-client-ip",
            "tailscale-user-login",
            "tailscale-user-name",
            "tailscale-headers-info",
            "tailscale-funnel-request",
            "tailscale-app-capabilities",
        ];
        assert_eq!(PROXY_HEADERS.len(), EXPECTED.len(), "a header was added or removed: update this list on purpose");
        let lo: SocketAddr = crate::local_peer::operator("127.0.0.1:5000".parse().unwrap());
        let bound: SocketAddr = "127.0.0.1:8765".parse().unwrap();
        assert!(is_local_at(Some(lo), &headers_with(&[("Host", "localhost:8765")]), Some(bound)), "the inverse: no proxy header is local");
        for h in EXPECTED {
            let hm = headers_with(&[("Host", "localhost:8765"), (h, "x")]);
            assert!(!is_local_at(Some(lo), &hm, Some(bound)), "{h} alone must make the request non-local");
            let v = loopback_health(&[("Host", "localhost:8765"), (h, "x")]).await;
            assert!(v["open_file_limit"].is_null(), "/health shows this machine's limit behind {h}: {v}");
        }
    }

    fn headers_with(pairs: &[(&str, &str)]) -> axum::http::HeaderMap {
        let mut hm = axum::http::HeaderMap::new();
        for (k, v) in pairs {
            hm.append(axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(), v.parse().unwrap());
        }
        hm
    }

    #[test]
    fn is_local_request_needs_a_loopback_peer_and_no_proxy_header() {
        let named = headers_with(&[("Host", "localhost:8765")]);
        let lo: SocketAddr = crate::local_peer::operator("127.0.0.1:5000".parse().unwrap());
        let v6: SocketAddr = crate::local_peer::operator("[::1]:5000".parse().unwrap());
        let remote: SocketAddr = "100.64.0.7:5000".parse().unwrap();
        assert!(is_local_request(Some(lo), &named));
        assert!(is_local_request(Some(v6), &named));
        assert!(!is_local_request(Some(remote), &named));
        assert!(!is_local_request(None, &named), "no address is not local");
        for h in PROXY_HEADERS {
            let hm = headers_with(&[("Host", "localhost:8765"), (h, "x")]);
            assert!(!is_local_request(Some(lo), &hm), "{h}");
        }
    }

    // A DNS-rebound page connects from loopback with the attacker's `Host`. Why: #2988.

    const REBOUND: &[(&str, &str)] =
        &[("Host", "attacker.example:8765"), ("Origin", "http://attacker.example:8765")];

    #[tokio::test]
    #[serial_test::serial]
    async fn auth_on_loopback_with_a_rebinding_host_and_no_token_is_refused() {
        assert_eq!(loopback_flow_status(AuthEnv::ReadAuth, REBOUND).await, StatusCode::MISDIRECTED_REQUEST);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn auth_on_loopback_with_a_rebinding_host_and_the_token_is_still_refused() {
        let status = loopback_flow_status(
            AuthEnv::ReadAuth,
            &[("Host", "attacker.example:8765"), ("Authorization", BEARER)],
        )
        .await;
        assert_eq!(status, StatusCode::MISDIRECTED_REQUEST);
    }

    /// Why: #2988.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_foreign_host_is_refused_whatever_the_read_posture() {
        for auth in [AuthEnv::Off, AuthEnv::TokenOnly, AuthEnv::ReadAuth] {
            for path in ["/flow-days", "/flow/2026-05-14", "/runs", "/health", "/fleet/roster"] {
                for peer in [loopback_peer(), remote_peer()] {
                    for host in ["attacker.example:8765", "attacker.example", "localhost.attacker.example", "127.0.0.1.nip.io:8765"] {
                        let status = read_status(auth, peer, path, &[("Host", host), ("Origin", "http://attacker.example:8765")]).await;
                        assert_eq!(status, StatusCode::MISDIRECTED_REQUEST, "{path} Host {host} from {:?}", peer.0);
                    }
                }
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn every_name_this_machine_answers_to_passes_the_host_gate() {
        let tailnet = crate::host_gate::TEST_MACHINE_NAME;
        let tailnet_port = format!("{tailnet}:8090");
        let tailnet_dot = format!("{}.", tailnet.to_ascii_uppercase());
        let hosts = [
            "localhost", "localhost:8765", "127.0.0.1:8765", "[::1]:8765", "100.64.0.7:8090", "192.168.1.20", "[fd7a:115c:a1e0::1]:8090",
            tailnet, tailnet_port.as_str(), tailnet_dot.as_str(),
        ];
        for host in hosts {
            let off = read_status(AuthEnv::Off, remote_peer(), "/flow-days", &[("Host", host)]).await;
            assert_eq!(off, StatusCode::OK, "Host {host} with read auth off");
            let local = loopback_flow_status(AuthEnv::ReadAuth, &[("Host", host)]).await;
            assert_ne!(local, StatusCode::MISDIRECTED_REQUEST, "Host {host} with read auth on");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn auth_on_loopback_with_a_local_host_name_is_allowed_without_the_token() {
        for host in ["localhost", "localhost:8765", "LocalHost:8765", "127.0.0.1", "127.0.0.1:8765", "[::1]", "[::1]:8765"] {
            let status = loopback_flow_status(AuthEnv::ReadAuth, &[("Host", host)]).await;
            assert_ne!(status, StatusCode::UNAUTHORIZED, "Host: {host}");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn auth_on_loopback_with_a_tailnet_host_and_no_token_is_refused() {
        // What a header-less `tailscale serve --tcp` proxy sends.
        let status = loopback_flow_status(AuthEnv::ReadAuth, &[("Host", "hub.tailnet-test.example")]).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    /// The router as `run()` builds it: no layer that supplies a Host.
    async fn bare_router_status(headers: &[(&str, &str)], peer: ConnectInfo<SocketAddr>) -> StatusCode {
        apply_auth_env(AuthEnv::ReadAuth);
        let app = build_router(PathBuf::new());
        let mut b = Request::builder().uri("/flow-days");
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let mut req = b.body(Body::empty()).unwrap();
        req.extensions_mut().insert(peer);
        let resp = app.oneshot(req).await.unwrap();
        clear_auth_env();
        resp.status()
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn auth_on_loopback_with_no_host_header_is_refused() {
        assert_eq!(bare_router_status(&[], loopback_peer()).await, StatusCode::UNAUTHORIZED);
        assert_ne!(
            bare_router_status(&[("Host", "localhost:8765")], loopback_peer()).await,
            StatusCode::UNAUTHORIZED,
            "the same request with a local Host passes"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn auth_on_an_ipv4_mapped_loopback_peer_is_local() {
        let mapped = ConnectInfo(crate::local_peer::operator("[::ffff:127.0.0.1]:5555".parse::<SocketAddr>().unwrap()));
        let status = bare_router_status(&[("Host", "localhost")], mapped).await;
        assert_ne!(status, StatusCode::UNAUTHORIZED, "a v4-mapped loopback peer is this machine");
    }

    #[test]
    fn an_ipv4_mapped_loopback_peer_is_local_and_a_mapped_remote_is_not() {
        let h = headers_with(&[("Host", "localhost")]);
        assert!(is_local_request(Some(crate::local_peer::operator("[::ffff:127.0.0.1]:5000".parse().unwrap())), &h));
        assert!(!is_local_request(Some("[::ffff:100.64.0.7]:5000".parse().unwrap()), &h));
    }

    #[test]
    fn the_host_rule_accepts_the_bind_address_and_only_its_port() {
        let lo: SocketAddr = crate::local_peer::operator("127.0.0.1:5000".parse().unwrap());
        let bound: Option<SocketAddr> = Some("100.64.0.5:8765".parse().unwrap());
        let ok = |host: &str| is_local_at(Some(lo), &headers_with(&[("Host", host)]), bound);
        for host in ["100.64.0.5", "100.64.0.5:8765", "localhost", "localhost:8765", "[::1]:8765", "127.0.0.1:8765"] {
            assert!(ok(host), "{host}");
        }
        for host in ["100.64.0.5:9999", "localhost:9999", "attacker.example", "attacker.example:8765", "100.64.0.6", "", "localhost:notaport", "::1"] {
            assert!(!ok(host), "{host:?}");
        }
        let wild: Option<SocketAddr> = Some("0.0.0.0:8765".parse().unwrap());
        assert!(!is_local_at(Some(lo), &headers_with(&[("Host", "0.0.0.0:8765")]), wild));
        assert!(is_local_at(Some(lo), &headers_with(&[("Host", "localhost:8765")]), wild));
    }

    #[test]
    fn two_host_headers_are_not_local() {
        let lo: SocketAddr = crate::local_peer::operator("127.0.0.1:5000".parse().unwrap());
        let two = headers_with(&[("Host", "localhost"), ("Host", "attacker.example")]);
        assert!(!is_local_at(Some(lo), &two, None));
        assert!(!is_local_at(Some(lo), &axum::http::HeaderMap::new(), None), "no Host is not local");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn the_recorded_bind_address_bounds_the_host_port() {
        record_bound_addr(Some("127.0.0.1:8765".parse().unwrap()));
        let wrong_port = loopback_flow_status(AuthEnv::ReadAuth, &[("Host", "localhost:9999")]).await;
        let right_port = loopback_flow_status(AuthEnv::ReadAuth, &[("Host", "localhost:8765")]).await;
        record_bound_addr(None);
        assert_eq!(wrong_port, StatusCode::UNAUTHORIZED);
        assert_ne!(right_port, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn health_withholds_this_machine_fields_from_a_rebound_or_hostless_request() {
        *crate::fleet_listener::LISTENER_BUSY.lock().unwrap() =
            Some(darkmux_types::config::BusyPolicy::Queue);
        let rebound = read_status(AuthEnv::Off, loopback_peer(), "/health", REBOUND).await;
        assert_eq!(rebound, StatusCode::MISDIRECTED_REQUEST);
        let app = build_router(PathBuf::new());
        let mut req = Request::builder().uri("/health").body(Body::empty()).unwrap();
        req.extensions_mut().insert(loopback_peer());
        let resp = app.oneshot(req).await.unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let hostless: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(hostless["open_file_limit"].is_null(), "{hostless}");
        assert!(hostless["fleet_busy"].is_null(), "{hostless}");
        let local = loopback_health(&[("Host", "localhost:8765")]).await;
        assert!(local["open_file_limit"].is_number(), "{local}");
        *crate::fleet_listener::LISTENER_BUSY.lock().unwrap() = None;
    }

    // `?opt.bogus=1`: a request that passes the gate answers 400 before anything spawns; a refused one 401.

    async fn panel_status(
        auth: AuthEnv,
        peer: ConnectInfo<SocketAddr>,
        id: &str,
        headers: &[(&str, &str)],
    ) -> StatusCode {
        apply_auth_env(auth);
        let app = build_router_local(PathBuf::new());
        let mut b = Request::builder().uri(format!("/panel/{id}?opt.bogus=1")).header(crate::panel::PANEL_HEADER, "1");
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let mut req = b.body(Body::empty()).unwrap();
        req.extensions_mut().insert(peer);
        let resp = app.oneshot(req).await.unwrap();
        clear_auth_env();
        resp.status()
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn every_panel_follows_the_read_posture() {
        for id in crate::panel::PANEL_IDS {
            let s = panel_status(AuthEnv::Off, remote_peer(), id, &[]).await;
            assert_eq!(s, StatusCode::BAD_REQUEST, "{id} with read auth off");
            let s = panel_status(AuthEnv::TokenOnly, remote_peer(), id, &[]).await;
            assert_eq!(s, StatusCode::BAD_REQUEST, "{id}: a token alone does not close reads");
            let proxied = panel_status(AuthEnv::Off, loopback_peer(), id, &[("X-Forwarded-For", "100.64.0.7")]).await;
            assert_eq!(proxied, StatusCode::BAD_REQUEST, "{id} through a proxy");
            let rebound = panel_status(AuthEnv::Off, loopback_peer(), id, &[("Host", "attacker.example:8765")]).await;
            assert_eq!(rebound, StatusCode::MISDIRECTED_REQUEST, "{id}: a rebinding Host is refused");
            let s = panel_status(AuthEnv::ReadAuth, remote_peer(), id, &[]).await;
            assert_eq!(s, StatusCode::UNAUTHORIZED, "{id} with read auth on, no token");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn every_panel_serves_this_machine_and_the_token() {
        for id in crate::panel::PANEL_IDS {
            let local = panel_status(AuthEnv::ReadAuth, loopback_peer(), id, &[]).await;
            assert_eq!(local, StatusCode::BAD_REQUEST, "{id}: this machine passes the gate");
            let token = panel_status(AuthEnv::ReadAuth, remote_peer(), id, &[("Authorization", BEARER)]).await;
            assert_eq!(token, StatusCode::BAD_REQUEST, "{id}: the token passes the gate");
            let wrong = panel_status(AuthEnv::ReadAuth, remote_peer(), id, &[("Authorization", "Bearer wrong")]).await;
            assert_eq!(wrong, StatusCode::UNAUTHORIZED, "{id}: a wrong token does not");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn health_exempt_from_remote_gate() {
        set_read_auth_env();
        let app = build_router_local(PathBuf::new());
        let mut req = Request::builder().uri("/health").body(Body::empty()).unwrap();
        req.extensions_mut().insert(remote_peer());
        let resp = app.oneshot(req).await.unwrap();
        clear_auth_env();
        // `/health` answers every peer: doctor's reachability probe reads it.
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// Bounded: `run` would serve forever on a config it accepted. Why: #2988.
    #[test]
    #[serial_test::serial]
    fn serve_refuses_to_start_on_a_config_that_fails_the_gate() {
        let cfg: darkmux_types::config::DarkmuxConfig =
            serde_json::from_str(r#"{"runtime": {"daemon_auth_enabled": true}}"#).unwrap();
        let _guard = darkmux_types::config_access::set_config_for_test(cfg);
        let dir = tempfile::tempdir().unwrap();
        let flows = dir.path().to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(run(0, "127.0.0.1".to_string(), flows, None).map_err(|e| format!("{e:#}")));
        });
        let outcome = rx.recv_timeout(std::time::Duration::from_secs(10)).expect("serve must refuse, not start");
        let refusal = outcome.expect_err("serve started on a config that fails the gate");
        for says in ["runtime.daemon_auth_enabled", "serve.token_keychain", "serve.read_auth"] {
            assert!(refusal.contains(says), "{says}: {refusal}");
        }
    }

    const NO_AUTH: ServeAuth = ServeAuth { read_auth: false, token_present: false };
    const TOKEN_ONLY: ServeAuth = ServeAuth { read_auth: false, token_present: true };
    const READ_AUTH: ServeAuth = ServeAuth { read_auth: true, token_present: true };
    const READ_NO_TOKEN: ServeAuth = ServeAuth { read_auth: true, token_present: false };

    /// Why: #2988.
    #[test]
    fn a_non_loopback_bind_needs_read_auth_not_just_a_token() {
        for bind in ["0.0.0.0", "100.64.0.5", "::", "garbage"] {
            let err = serve_auth_preflight(bind, TOKEN_ONLY).unwrap_err();
            assert!(err.contains("serve.read_auth"), "names the switch: {err}");
        }
        assert!(serve_auth_preflight("127.0.0.1", TOKEN_ONLY).is_ok(), "loopback + fleet token is the hub default");
    }

    #[test]
    fn read_auth_without_a_token_refuses_to_start() {
        for bind in ["127.0.0.1", "::1", "100.64.0.5"] {
            let err = serve_auth_preflight(bind, READ_NO_TOKEN).unwrap_err();
            assert!(err.contains("serve.read_auth") && err.contains("darkmux-serve-token"), "{err}");
        }
    }

    #[test]
    fn bind_gate_allows_loopback_without_token() {
        assert!(serve_auth_preflight("127.0.0.1", NO_AUTH).is_ok());
        assert!(serve_auth_preflight("::1", NO_AUTH).is_ok());
        assert!(serve_auth_preflight("127.0.0.5", NO_AUTH).is_ok());
        assert!(serve_auth_preflight("::ffff:127.0.0.1", NO_AUTH).is_ok(), "a v4-mapped loopback bind is loopback");
        assert!(serve_auth_preflight("::ffff:100.64.0.5", NO_AUTH).is_err(), "a mapped tailnet bind is not");
    }

    /// Why: #2782.
    #[test]
    fn an_ipv6_bind_resolves_to_a_bindable_socket_addr() {
        let v6_loopback = listen_socket_addr("::1", 8765).expect("`::1` must bind");
        assert_eq!(v6_loopback, "[::1]:8765".parse::<std::net::SocketAddr>().unwrap());
        assert!(v6_loopback.is_ipv6() && v6_loopback.ip().is_loopback());
        assert!(serve_auth_preflight("::1", NO_AUTH).is_ok());

        let v6_wildcard = listen_socket_addr("::", 8799).expect("`::` must bind");
        assert_eq!(v6_wildcard.port(), 8799);
        assert!(v6_wildcard.ip().is_unspecified(), "a wildcard stays a wildcard");

        assert_eq!(
            listen_socket_addr("127.0.0.1", 8765).unwrap(),
            "127.0.0.1:8765".parse::<std::net::SocketAddr>().unwrap()
        );
        assert_eq!(
            listen_socket_addr("0.0.0.0", 8799).unwrap(),
            "0.0.0.0:8799".parse::<std::net::SocketAddr>().unwrap()
        );
        assert_eq!(
            listen_socket_addr("", 8765).unwrap(),
            "127.0.0.1:8765".parse::<std::net::SocketAddr>().unwrap(),
            "an empty bind falls back to the built-in default"
        );

        let err = listen_socket_addr("localhost", 8765).unwrap_err().to_string();
        assert!(err.contains("localhost"), "{err}");
        assert!(err.contains("serve.bind"), "points at the knob: {err}");
    }

    #[test]
    fn bind_gate_refuses_nonloopback_without_token() {
        assert!(serve_auth_preflight("0.0.0.0", NO_AUTH).is_err());
        assert!(serve_auth_preflight("100.64.0.5", NO_AUTH).is_err()); // a Tailnet IP
        assert!(serve_auth_preflight("192.168.1.10", NO_AUTH).is_err());
        assert!(serve_auth_preflight("::", NO_AUTH).is_err()); // IPv6 unspecified
        assert!(serve_auth_preflight("2001:db8::1", NO_AUTH).is_err()); // global IPv6
    }

    #[test]
    fn bind_gate_allows_nonloopback_with_token() {
        assert!(serve_auth_preflight("0.0.0.0", READ_AUTH).is_ok());
        assert!(serve_auth_preflight("100.64.0.5", READ_AUTH).is_ok());
    }

    #[test]
    fn bind_gate_treats_unparseable_as_nonloopback() {
        assert!(serve_auth_preflight("garbage", NO_AUTH).is_err());
        assert!(serve_auth_preflight("garbage", READ_AUTH).is_ok());
    }

    #[test]
    fn tokens_match_is_exact() {
        assert!(!tokens_match(b"abcd", b"abc")); // longer presented token (#3073)
        assert!(tokens_match(b"", b""));
        assert!(tokens_match(b"abc", b"abc"));
        assert!(!tokens_match(b"abc", b"abd"));
        assert!(!tokens_match(b"abc", b"abcd")); // length differs
        assert!(!tokens_match(b"", b"x"));
    }


    /// Why: #294.
    #[tokio::test]
    async fn try_send_or_drop_newest_drops_when_channel_full() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(2);

        assert_eq!(
            try_send_or_drop_newest(&tx, "a".to_string()),
            SendOutcome::Sent
        );
        assert_eq!(
            try_send_or_drop_newest(&tx, "b".to_string()),
            SendOutcome::Sent
        );
        assert_eq!(
            try_send_or_drop_newest(&tx, "c".to_string()),
            SendOutcome::Dropped
        );
        assert_eq!(
            try_send_or_drop_newest(&tx, "d".to_string()),
            SendOutcome::Dropped
        );

        assert_eq!(rx.recv().await, Some("a".to_string()));
        assert_eq!(rx.recv().await, Some("b".to_string()));
    }

    #[tokio::test]
    async fn try_send_or_drop_newest_signals_closed_on_receiver_drop() {
        let (tx, rx) = tokio::sync::mpsc::channel::<String>(16);
        drop(rx); // consumer leaves
        assert_eq!(
            try_send_or_drop_newest(&tx, "post-drop".to_string()),
            SendOutcome::Closed
        );
    }

    #[tokio::test]
    async fn try_send_or_drop_newest_no_drops_when_consumer_keeps_up() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(2);
        for i in 0..10 {
            assert_eq!(
                try_send_or_drop_newest(&tx, format!("r{i}")),
                SendOutcome::Sent
            );
            let _ = rx.recv().await;
        }
    }


    /// Why: #288.
    #[tokio::test]
    #[serial_test::serial]
    async fn cors_env_normalizes_trailing_slash_in_origin() {
        unsafe {
            std::env::set_var(
                "DARKMUX_DAEMON_CORS_ORIGINS",
                "http://localhost:5173/", // trailing slash
            );
        }
        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .header("Origin", "http://localhost:5173") // no slash
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        unsafe { std::env::remove_var("DARKMUX_DAEMON_CORS_ORIGINS"); }

        assert!(
            response.headers().contains_key("access-control-allow-origin"),
            "trailing slash in env entry should still allow the canonical Origin (#288)"
        );
    }

    /// Why: #288.
    #[tokio::test]
    #[serial_test::serial]
    async fn cors_env_normalizes_uppercase_scheme_and_host() {
        unsafe {
            std::env::set_var(
                "DARKMUX_DAEMON_CORS_ORIGINS",
                "HTTP://Localhost:5173",
            );
        }
        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .header("Origin", "http://localhost:5173")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        unsafe { std::env::remove_var("DARKMUX_DAEMON_CORS_ORIGINS"); }

        assert!(
            response.headers().contains_key("access-control-allow-origin"),
            "uppercase scheme+host in env entry should still allow the canonical Origin (#288)"
        );
    }

    /// Why: #288.
    #[tokio::test]
    #[serial_test::serial]
    async fn cors_env_rejects_literal_wildcard() {
        unsafe { std::env::set_var("DARKMUX_DAEMON_CORS_ORIGINS", "*"); }
        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .header("Origin", "https://malicious.example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        unsafe { std::env::remove_var("DARKMUX_DAEMON_CORS_ORIGINS"); }

        assert!(
            !response.headers().contains_key("access-control-allow-origin"),
            "literal `*` in env must NOT wildcard-allow arbitrary origins (#288)"
        );
    }


    #[test]
    fn normalize_cors_origin_strips_trailing_slash() {
        assert_eq!(
            normalize_cors_origin("http://localhost:5173/"),
            "http://localhost:5173"
        );
        assert_eq!(
            normalize_cors_origin("http://localhost:5173"),
            "http://localhost:5173"
        );
    }

    #[test]
    fn normalize_cors_origin_lowercases_scheme_and_host() {
        assert_eq!(
            normalize_cors_origin("HTTP://Localhost:5173"),
            "http://localhost:5173"
        );
        assert_eq!(
            normalize_cors_origin("HTTPS://Example.COM"),
            "https://example.com"
        );
    }

    #[test]
    fn normalize_cors_origin_handles_uppercase_and_trailing_slash_together() {
        assert_eq!(
            normalize_cors_origin("HTTP://Localhost:5173/"),
            "http://localhost:5173"
        );
    }

    #[test]
    fn normalize_cors_origin_handles_no_scheme() {
        assert_eq!(normalize_cors_origin("Localhost:5173"), "localhost:5173");
    }

    #[test]
    fn parse_cors_origins_filters_empty_and_normalizes() {
        let result = parse_cors_origins("HTTP://Localhost:5173/,, http://other:3000 ,");
        assert_eq!(result.len(), 2);
        assert!(result.contains(&"http://localhost:5173".to_string()));
        assert!(result.contains(&"http://other:3000".to_string()));
    }

    #[test]
    fn parse_cors_origins_rejects_literal_wildcard() {
        let result = parse_cors_origins("*,http://localhost:5173");
        assert_eq!(result, vec!["http://localhost:5173".to_string()]);
    }

    #[test]
    fn parse_cors_origins_empty_returns_empty_vec() {
        assert!(parse_cors_origins("").is_empty());
        assert!(parse_cors_origins("   ").is_empty());
        assert!(parse_cors_origins(",,,").is_empty());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn cors_denies_localhost_port_not_in_env_override() {
        unsafe {
            std::env::set_var(
                "DARKMUX_DAEMON_CORS_ORIGINS",
                "http://localhost:5173",
            );
        }
        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .header("Origin", "http://localhost:9999")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        unsafe { std::env::remove_var("DARKMUX_DAEMON_CORS_ORIGINS"); }

        assert!(
            !response.headers().contains_key("access-control-allow-origin"),
            "localhost port outside the env override list must still be denied (#273)"
        );
    }

    /// A sandboxed iframe on any site also sends `null`. Why: #2155.
    #[tokio::test]
    #[serial_test::serial]
    async fn cors_denies_null_origin_by_default() {
        unsafe { std::env::remove_var("DARKMUX_DAEMON_CORS_ORIGINS"); }
        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .header("Origin", "null")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert!(
            !response.headers().contains_key("access-control-allow-origin"),
            "null origin (e.g. a sandboxed iframe) must NOT receive CORS headers by default (#2155)"
        );
    }

    /// The opt-in path for a genuine `file://` viewer. Why: #2155.
    #[tokio::test]
    #[serial_test::serial]
    async fn cors_allows_null_origin_when_allowlisted() {
        unsafe { std::env::set_var("DARKMUX_DAEMON_CORS_ORIGINS", "null"); }
        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .header("Origin", "null")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        unsafe { std::env::remove_var("DARKMUX_DAEMON_CORS_ORIGINS"); }

        assert!(
            response.headers().contains_key("access-control-allow-origin"),
            "null origin must receive CORS headers once the operator names it in DARKMUX_DAEMON_CORS_ORIGINS (#2155)"
        );
    }

    /// Why: #225.
    #[tokio::test]
    async fn cors_denies_external_origin() {
        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .header("Origin", "https://malicious.example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert!(
            !response.headers().contains_key("access-control-allow-origin"),
            "external origin must NOT receive CORS headers"
        );
    }

    // Asserts `tail_lines`; the `Event` wrapper is covered in `redaction.rs`.

    use futures::StreamExt;
    use std::time::Duration;

    async fn next_line<S>(stream: &mut S, timeout: Duration) -> Option<String>
    where
        S: futures::Stream<Item = String> + Unpin,
    {
        tokio::time::timeout(timeout, stream.next()).await.ok().flatten()
    }

    #[tokio::test]
    async fn tail_stream_emits_appended_lines() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("test.jsonl");
        std::fs::File::create(&path).unwrap();

        let stream = tail_lines(path.clone(), 0);
        tokio::pin!(stream);

        let written = r#"{"action":"hi"}"#;
        std::fs::write(&path, format!("{written}\n")).unwrap();

        let got = next_line(&mut stream, Duration::from_millis(1500)).await;
        assert_eq!(got.as_deref(), Some(written), "expected appended line verbatim");
    }

    /// Why: #3035.
    #[tokio::test]
    #[serial_test::serial]
    async fn flow_date_route_answers_the_records_envelope() {
        unsafe { std::env::remove_var("DARKMUX_REDIS_URL"); }
        let flows = archive();
        let json = get_json(&flows, "/flow/2026-05-14").await;
        assert!(json.is_object(), "the route answers an envelope, not a bare array: {json}");
        assert_eq!(json["count"], 2);
        assert_eq!(json["truncated"], false);
        assert!(json["generated_at_ms"].as_u64().is_some_and(|n| n > 0), "{json}");
        assert_eq!(json["meta"]["complete"], true, "{json}");
        assert_eq!(json["meta"]["sources"]["fleet"]["state"], "off", "{json}");
        assert_eq!(json["meta"]["days_scanned"], 1);
        assert_eq!(json["meta"]["records_scanned"], 2);
    }

    // Why: #3036.

    const DAY: &str = "{\"ts\":\"2026-05-14T09:00:00Z\",\"action\":\"dispatch.start\",\"session_id\":\"S1\",\"mission_id\":\"m1\",\"execution_id\":\"exec-1\",\"machine_id\":\"mac\"}\n\
         {\"ts\":\"2026-05-14T09:00:05Z\",\"action\":\"dispatch.complete\",\"session_id\":\"S1\",\"mission_id\":\"m1\",\"execution_id\":\"exec-1\",\"machine_id\":\"mac\"}\n";

    fn archive() -> TempDir {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("2026-05-14.jsonl"), DAY).unwrap();
        tmp
    }

    async fn get_json(flows: &TempDir, uri: &str) -> serde_json::Value {
        let response = build_router_local(flows.path().to_path_buf())
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap()).unwrap()
    }

    fn actions_of(records: &serde_json::Value) -> Vec<&str> {
        records.as_array().expect("records array").iter().filter_map(|r| r["action"].as_str()).collect()
    }

    #[tokio::test]
    async fn flow_date_route_serves_the_day_as_written() {
        let flows = archive();
        let json = get_json(&flows, "/flow/2026-05-14").await;
        assert_eq!(actions_of(&json["records"]), vec!["dispatch.start", "dispatch.complete"]);
        let since = get_json(&flows, "/flow/2026-05-14?since=2026-05-14T09:00:05Z").await;
        assert_eq!(actions_of(&since["records"]), vec!["dispatch.complete"]);
    }

    /// Why: #3036.
    #[tokio::test]
    async fn flow_date_route_serves_a_retired_spelling_as_written() {
        let tmp = TempDir::new().unwrap();
        // flow-action-guard:allow-start — a retired spelling is this test's input
        let old = "{\"ts\":\"2026-05-14T09:00:00Z\",\"action\":\"dispatch start\",\"session_id\":\"S1\",\"mission_id\":\"m1\"}\n";
        fs::write(tmp.path().join("2026-05-14.jsonl"), old).unwrap();
        let json = get_json(&tmp, "/flow/2026-05-14").await;
        assert_eq!(json["records"][0]["action"], "dispatch start");
        // flow-action-guard:allow-end
        assert!(json["records"][0].get("execution_id").is_none(), "{json}");
    }

    #[tokio::test]
    async fn flow_mission_route_serves_the_mission_as_written() {
        let json = get_json(&archive(), "/flow-mission/m1").await;
        assert_eq!(actions_of(&json["records"]), vec!["dispatch.start", "dispatch.complete"]);
    }

    #[tokio::test]
    async fn flow_dispatch_route_serves_the_session_as_written() {
        let json = get_json(&archive(), "/flow-dispatch/S1").await;
        assert_eq!(actions_of(&json["records"]), vec!["dispatch.start", "dispatch.complete"]);
    }

    #[tokio::test]
    async fn flow_days_route_counts_a_dispatch_start() {
        let json = get_json(&archive(), "/flow-days").await;
        assert_eq!(json["days"][0]["dispatches"], 1, "{json}");
    }

    #[tokio::test]
    async fn flow_missions_route_counts_a_dispatch_start() {
        let json = get_json(&archive(), "/flow-missions").await;
        let m1 = json["missions"].as_array().unwrap().iter().find(|m| m["mission_id"] == "m1").expect("m1");
        assert_eq!(m1["dispatches"], 1, "{json}");
    }

    #[test]
    fn redis_backfill_serves_records_oldest_first() {
        let entry = |id: &str, json: &str| {
            redis::Value::Array(vec![
                redis::Value::BulkString(id.as_bytes().to_vec()),
                redis::Value::Array(vec![
                    redis::Value::BulkString(b"record".to_vec()),
                    redis::Value::BulkString(json.as_bytes().to_vec()),
                ]),
            ])
        };
        let raw = redis::Value::Array(vec![
            entry("2-0", r#"{"ts":"2026-05-14T09:00:05Z","action":"dispatch.complete"}"#),
            entry("1-0", r#"{"ts":"2026-05-14T09:00:00Z","action":"dispatch.start"}"#),
        ]);
        let records = super::records_from_xrevrange(raw, Some("2026-05-14"), UNTRIMMED).unwrap().records;
        assert_eq!(actions_of(&serde_json::Value::Array(records)), vec!["dispatch.start", "dispatch.complete"]);
    }

    /// Why: #3017.
    #[test]
    fn redis_backfill_stamps_each_record_with_its_hub_id() {
        let raw = redis::Value::Array(vec![xentry(2_000, "2026-05-14T09:00:05Z"), xentry(1_000, "2026-05-14T09:00:00Z")]);
        let records = super::records_from_xrevrange(raw, Some("2026-05-14"), UNTRIMMED).unwrap().records;
        let ids: Vec<_> = records.iter().map(|r| r["hub_id"].as_str().unwrap_or("")).collect();
        assert_eq!(ids, vec!["1000-0", "2000-0"]);
    }

    /// Why: #2101.
    #[test]
    fn work_and_telemetry_reads_merge_in_hub_order() {
        let r = |id: &str, action: &str| serde_json::json!({"hub_id": id, "action": action});
        let work = vec![r("1000-0", "dispatch.start"), r("3000-0", "dispatch.complete")];
        let telemetry = vec![r("2000-0", "machine.telemetry"), r("2000-1", "machine.telemetry"), r("4000-0", "machine.telemetry")];
        let merged = super::merge_by_hub_id(work, telemetry);
        let ids: Vec<_> = merged.iter().map(|m| m["hub_id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["1000-0", "2000-0", "2000-1", "3000-0", "4000-0"]);
        assert!(super::merge_by_hub_id(Vec::new(), Vec::new()).is_empty());
    }

    #[test]
    fn a_live_tail_line_carries_its_hub_id() {
        let line = super::stamp_hub_id_line(r#"{"ts":"2026-05-14T09:00:00Z","action":"operator.note"}"#, Some("1000-3"));
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["hub_id"], "1000-3");
        assert_eq!(v["action"], "operator.note");
        assert_eq!(super::stamp_hub_id_line("not json", Some("1-0")), "not json");
    }

    #[test]
    fn an_xread_reply_parses_to_the_days_lines_and_the_next_cursor() {
        use redis::Value::{Array, BulkString, Int, Nil, SimpleString};
        let no_record = Array(vec![BulkString(b"3000-0".to_vec()), Int(7)]);
        let block = Array(vec![
            BulkString(b"darkmux:flow".to_vec()),
            Array(vec![
                xentry(1000, "2026-05-14T09:00:00Z"),
                Int(1),
                Array(vec![BulkString(b"lonely".to_vec())]),
                xentry(2000, "2026-05-13T23:59:59Z"),
                no_record,
            ]),
        ]);
        let reply = Array(vec![Int(0), Array(vec![BulkString(b"short".to_vec())]), block]);
        let (lines, cursor) = super::parse_xread_reply(reply, "500-0", "2026-05-14").unwrap();
        assert_eq!(cursor, "3000-0");
        assert_eq!(lines.len(), 1, "{lines:?}");
        let v: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(v["hub_id"], "1000-0");

        let (lines, cursor) = super::parse_xread_reply(Nil, "500-0", "2026-05-14").unwrap();
        assert!(lines.is_empty());
        assert_eq!(cursor, "500-0");
        assert!(super::parse_xread_reply(SimpleString("OK".into()), "500-0", "2026-05-14").is_err());
    }

    fn runs_sources(dir: &str) -> (std::path::PathBuf, Option<std::path::PathBuf>) {
        (std::path::PathBuf::from(dir), None)
    }

    fn built_runs(sources: &(std::path::PathBuf, Option<std::path::PathBuf>), inputs: u64, at: std::time::SystemTime) -> super::BuiltRuns {
        super::BuiltRuns {
            sources: sources.clone(),
            inputs,
            at,
            built_at_ms: 0,
            rows: Vec::new(),
            off_rows: Default::default(),
            fleet_state: super::source_state::SourceState::Ok,
        }
    }

    /// Why: #3428.
    #[test]
    fn a_runs_build_is_reused_only_for_its_sources_and_inputs_inside_the_ttl() {
        let at = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let (a, b) = (runs_sources("/a"), runs_sources("/b"));
        let mut cache = super::RunsCache::default();
        assert!(cache.fresh(&a, 1, at).is_none(), "nothing built yet");
        cache.record(a.clone(), Ok(built_runs(&a, 1, at)), at);
        let just_inside = at + super::RUNS_CACHE_TTL - Duration::from_millis(1);
        assert!(cache.fresh(&a, 1, just_inside).is_some());
        assert!(cache.fresh(&a, 2, at).is_none(), "new inputs");
        assert!(cache.fresh(&b, 1, at).is_none(), "other sources");
        assert!(cache.fresh(&a, 1, at + super::RUNS_CACHE_TTL).is_none(), "past the TTL");
    }

    /// Why: #3428.
    #[test]
    fn a_failed_runs_build_backs_off_its_sources_for_the_ttl() {
        let at = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let (a, b) = (runs_sources("/a"), runs_sources("/b"));
        let mut cache = super::RunsCache::default();
        assert!(!cache.backing_off(&a, at));
        assert!(cache.record(a.clone(), Err("a panicked build".into()), at).is_none());
        assert!(cache.backing_off(&a, at + super::RUNS_CACHE_TTL - Duration::from_millis(1)));
        assert!(!cache.backing_off(&a, at + super::RUNS_CACHE_TTL), "past the TTL");
        assert!(!cache.backing_off(&b, at), "other sources");
        let later = at + Duration::from_millis(1);
        assert!(cache.record(a.clone(), Ok(built_runs(&a, 1, later)), later).is_some());
        assert!(!cache.backing_off(&a, later), "a good build ends the backoff");
        assert!(cache.fresh(&a, 1, later).is_some());
    }

    /// Why: #3428.
    #[test]
    fn an_unchanged_runs_build_is_served_while_one_rebuild_runs_inside_the_bound() {
        let at = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let past_ttl = at + super::RUNS_CACHE_TTL;
        let (a, b) = (runs_sources("/a"), runs_sources("/b"));
        let mut cache = super::RunsCache::default();
        assert!(cache.stale(&a, 1, past_ttl).is_none(), "nothing built yet");
        cache.record(a.clone(), Ok(built_runs(&a, 1, at)), at);
        let (built, ticket) = cache.stale(&a, 1, past_ttl).expect("an unchanged build is served");
        assert_eq!(built.inputs, 1);
        assert!(ticket.is_some(), "the first request starts the rebuild");
        let (_, second) = cache.stale(&a, 1, past_ttl).expect("served while it rebuilds");
        assert!(second.is_none(), "a second rebuild started while one runs");
        assert!(cache.stale(&a, 2, past_ttl).is_none(), "new inputs were served an old build");
        assert!(cache.stale(&b, 1, past_ttl).is_none(), "other sources were served this build");
        let just_inside = at + super::RUNS_STALE_BOUND - Duration::from_millis(1);
        assert!(cache.stale(&a, 1, just_inside).is_some());
        assert!(
            cache.stale(&a, 1, at + super::RUNS_STALE_BOUND).is_none(),
            "a build past the bound was served instead of waiting for a new one"
        );
    }

    /// Why: #3428.
    #[test]
    fn a_background_runs_rebuild_is_kept_only_while_it_is_the_current_one() {
        let at = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let a = runs_sources("/a");
        let past_ttl = at + super::RUNS_CACHE_TTL;
        let mut cache = super::RunsCache::default();
        cache.record(a.clone(), Ok(built_runs(&a, 1, at)), at);
        let first = cache.stale(&a, 1, past_ttl).expect("served").1.expect("starts");
        cache.install_rebuild(&first, a.clone(), Ok(built_runs(&a, 1, past_ttl)), past_ttl);
        drop(first);
        assert!(cache.fresh(&a, 1, past_ttl).is_some(), "the rebuild was not kept");

        let later = past_ttl + super::RUNS_CACHE_TTL;
        let r1 = cache.stale(&a, 1, later).expect("served").1.expect("starts");
        cache.record(a.clone(), Ok(built_runs(&a, 1, later)), later);
        let r2_at = later + super::RUNS_CACHE_TTL;
        assert!(
            cache.stale(&a, 1, r2_at).expect("served").1.is_none(),
            "a rebuild started beside a superseded one still running"
        );
        cache.install_rebuild(&r1, a.clone(), Ok(built_runs(&a, 1, r2_at)), r2_at);
        drop(r1);
        assert!(cache.fresh(&a, 1, later).is_some(), "a superseded rebuild replaced the foreground build");
        assert!(cache.fresh(&a, 1, r2_at).is_none(), "a superseded rebuild was kept");
        let r2 = cache.stale(&a, 1, r2_at).expect("served").1.expect("r1 returned, so r2 starts");
        cache.install_rebuild(&r2, a.clone(), Ok(built_runs(&a, 1, r2_at)), r2_at);
        assert!(cache.fresh(&a, 1, r2_at).is_some(), "the current rebuild was not kept");
    }

    /// Why: #3428.
    #[test]
    fn a_background_runs_rebuild_does_not_end_a_newer_failures_backoff() {
        let at = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let a = runs_sources("/a");
        let past_ttl = at + super::RUNS_CACHE_TTL;
        let mut cache = super::RunsCache::default();
        cache.record(a.clone(), Ok(built_runs(&a, 1, at)), at);
        let rebuild = cache.stale(&a, 1, past_ttl).expect("served").1.expect("starts");
        assert!(cache.record(a.clone(), Err("a panicked build of new inputs".into()), past_ttl).is_none());
        cache.install_rebuild(&rebuild, a.clone(), Ok(built_runs(&a, 1, past_ttl)), past_ttl);
        assert!(cache.backing_off(&a, past_ttl), "the newer failure's backoff was ended");
    }

    /// Why: #3428.
    #[test]
    fn a_lost_runs_rebuild_does_not_stop_later_rebuilds() {
        let at = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let (a, b) = (runs_sources("/a"), runs_sources("/b"));
        let past_ttl = at + super::RUNS_CACHE_TTL;
        let mut cache = super::RunsCache::default();
        cache.record(a.clone(), Ok(built_runs(&a, 1, at)), at);
        drop(cache.stale(&a, 1, past_ttl).expect("served").1.expect("starts, then is lost"));
        assert!(cache.stale(&a, 1, past_ttl).expect("served").1.is_some(), "a lost rebuild stopped a's");
        cache.record(b.clone(), Ok(built_runs(&b, 1, at)), at);
        assert!(cache.stale(&b, 1, past_ttl).expect("served").1.is_some(), "a lost rebuild stopped b's");
    }

    fn xentry(ms: u64, ts: &str) -> redis::Value {
        redis::Value::Array(vec![
            redis::Value::BulkString(format!("{ms}-0").into_bytes()),
            redis::Value::Array(vec![
                redis::Value::BulkString(b"record".to_vec()),
                redis::Value::BulkString(format!(r#"{{"ts":"{ts}","action":"operator.note"}}"#).into_bytes()),
            ]),
        ])
    }

    const UNTRIMMED: usize = 0;

    /// 2026-05-14T00:00:00Z in epoch milliseconds.
    const DAY_START_MS: u64 = 1_778_716_800_000;

    #[test]
    fn day_start_ms_is_the_utc_midnight() {
        assert_eq!(super::day_start_ms("2026-05-14"), Some(DAY_START_MS));
        assert_eq!(super::day_start_ms("1970-01-02"), Some(86_400_000));
        assert_eq!(super::day_start_ms("nope"), None);
    }

    /// Why: #3035.
    #[test]
    fn redis_day_read_is_cut_when_a_full_read_ends_inside_the_date() {
        let full = |oldest_ms: u64| {
            let mut v: Vec<redis::Value> =
                (0..super::MAX_FLOW_FILE_RECORDS as u64).map(|i| xentry(oldest_ms + (super::MAX_FLOW_FILE_RECORDS as u64 - i), "2026-05-14T09:00:00Z")).collect();
            v.pop();
            v.push(xentry(oldest_ms, "2026-05-14T09:00:00Z"));
            redis::Value::Array(v)
        };
        let inside = super::records_from_xrevrange(full(DAY_START_MS + 1000), Some("2026-05-14"), UNTRIMMED).unwrap();
        assert!(inside.cut, "a full COUNT whose oldest entry is inside the date is cut");
        let before = super::records_from_xrevrange(full(DAY_START_MS - 1000), Some("2026-05-14"), UNTRIMMED).unwrap();
        assert!(!before.cut, "a full COUNT that reached back before the date holds all of it");
    }

    #[test]
    fn redis_day_read_is_cut_only_when_the_stream_was_trimmed_past_the_date() {
        let one = |ms| redis::Value::Array(vec![xentry(ms, "2026-05-14T09:00:00Z")]);
        let cut = |raw, maxlen| super::records_from_xrevrange(raw, Some("2026-05-14"), maxlen).unwrap().cut;
        assert!(!cut(one(DAY_START_MS + 5000), UNTRIMMED), "a young stream (no trim) is not cut");
        assert!(!cut(one(DAY_START_MS + 5000), 100), "a stream shorter than maxlen was never trimmed");
        assert!(cut(one(DAY_START_MS + 5000), 1), "a stream at maxlen, starting inside the date, was trimmed");
        assert!(!cut(one(DAY_START_MS - 5000), 1), "a trimmed stream that still reaches back before the date holds it all");
        assert!(!cut(redis::Value::Array(vec![]), UNTRIMMED));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn flow_date_is_not_truncated_for_an_uncut_day_with_many_bookends() {
        unsafe { std::env::remove_var("DARKMUX_REDIS_URL"); }
        let tmp = TempDir::new().unwrap();
        let mut body = "{\"ts\":\"2026-05-14T08:00:00Z\",\"action\":\"operator.note\"}\n".repeat(super::MAX_FLOW_FILE_RECORDS);
        for i in 0..40 {
            body.push_str(&format!("{{\"ts\":\"2026-05-14T09:00:{:02}Z\",\"action\":\"dispatch.start\",\"session_id\":\"S{i}\"}}\n", i % 60));
        }
        fs::write(tmp.path().join("2026-05-14.jsonl"), body).unwrap();
        let json = get_json(&tmp, "/flow/2026-05-14").await;
        assert_eq!(json["count"], super::MAX_FLOW_FILE_RECORDS + 40);
        assert_eq!(json["truncated"], false, "{json}");
        assert_eq!(json["meta"]["cut"], serde_json::json!({"local": false, "fleet": false}));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn flow_date_is_truncated_when_the_local_read_hit_its_cap() {
        unsafe { std::env::remove_var("DARKMUX_REDIS_URL"); }
        let tmp = TempDir::new().unwrap();
        let line = "{\"ts\":\"2026-05-14T09:00:00Z\",\"action\":\"operator.note\"}\n";
        fs::write(tmp.path().join("2026-05-14.jsonl"), line.repeat(super::MAX_FLOW_FILE_RECORDS + 5)).unwrap();
        let json = get_json(&tmp, "/flow/2026-05-14").await;
        assert_eq!(json["truncated"], true, "truncated must be true when a source was cut");
        assert_eq!(json["meta"]["cut"], serde_json::json!({"local": true, "fleet": false}));
    }

    #[tokio::test]
    async fn tail_stream_starts_from_current_eof_not_replay() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("test.jsonl");
        std::fs::write(&path, "{\"old\":1}\n{\"old\":2}\n{\"old\":3}\n").unwrap();

        let start = std::fs::metadata(&path).unwrap().len();
        let stream = tail_lines(path.clone(), start);
        tokio::pin!(stream);

        let got = next_line(&mut stream, Duration::from_millis(600)).await;
        assert!(got.is_none(), "tail-from-current must not replay history; got {got:?}");

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        use std::io::Write;
        writeln!(file, "{{\"new\":1}}").unwrap();
        drop(file);

        let got2 = next_line(&mut stream, Duration::from_millis(1500)).await;
        assert_eq!(got2.as_deref(), Some(r#"{"new":1}"#));
    }

    #[tokio::test]
    async fn tail_stream_handles_missing_file_gracefully() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("not-yet.jsonl");
        assert!(!path.exists());

        let stream = tail_lines(path.clone(), 0);
        tokio::pin!(stream);

        let path2 = path.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            std::fs::write(&path2, "{\"late\":1}\n").unwrap();
        });

        let got = next_line(&mut stream, Duration::from_millis(2000)).await;
        assert_eq!(got.as_deref(), Some(r#"{"late":1}"#));
    }

    #[tokio::test]
    async fn a_line_appended_between_the_stat_and_the_read_is_delivered_once() {
        use std::io::Write;
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("race.jsonl");
        std::fs::write(&path, "a\n").unwrap();
        let stale = std::fs::metadata(&path).unwrap().len();
        std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(b"b\n").unwrap();
        let mut tail = super::TailState { path: path.clone(), offset: 0, partial: Vec::new(), pending: VecDeque::new() };
        tail.read_new(stale).await;
        std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(b"c\n").unwrap();
        tail.read_new(std::fs::metadata(&path).unwrap().len()).await;
        assert_eq!(Vec::from(tail.pending), ["a", "b", "c"], "every line once, in order");
    }

    #[tokio::test]
    async fn the_tail_delivers_each_line_once_under_concurrent_appends() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("busy.jsonl");
        std::fs::File::create(&path).unwrap();
        let stream = tail_lines(path.clone(), 0);
        tokio::pin!(stream);
        let writer_path = path.clone();
        let writer = std::thread::spawn(move || {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&writer_path).unwrap();
            let started = std::time::Instant::now();
            let mut n = 0usize;
            while started.elapsed() < Duration::from_millis(1200) {
                writeln!(f, "{{\"n\":{n},\"pad\":\"{}\"}}", "x".repeat(64)).unwrap();
                n += 1;
                if n.is_multiple_of(4) {
                    std::thread::sleep(Duration::from_micros(200));
                }
            }
            n
        });
        let mut got = Vec::new();
        while !writer.is_finished() {
            match next_line(&mut stream, Duration::from_secs(3)).await {
                Some(line) => got.push(line),
                None => break,
            }
        }
        let n = writer.join().unwrap();
        while got.len() < n {
            match next_line(&mut stream, Duration::from_secs(3)).await {
                Some(line) => got.push(line),
                None => break,
            }
        }
        let extra = next_line(&mut stream, Duration::from_millis(800)).await;
        assert_eq!(extra, None, "a line was delivered twice ({} of {n} read first)", got.len());
        let want: Vec<String> = (0..n).map(|i| format!("{{\"n\":{i},\"pad\":\"{}\"}}", "x".repeat(64))).collect();
        assert_eq!(got.len(), n, "every line once");
        assert!(got == want, "every line once, in order");
    }

    #[tokio::test]
    async fn a_character_split_across_two_reads_is_kept_whole() {
        use std::io::Write;
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("utf8.jsonl");
        let line = "{\"s\":\"caf\u{e9}\"}\n".as_bytes().to_vec();
        let cut = line.len() - 4; // between the two bytes of the e-acute
        std::fs::write(&path, &line[..cut]).unwrap();
        let mut tail = super::TailState { path: path.clone(), offset: 0, partial: Vec::new(), pending: VecDeque::new() };
        tail.read_new(std::fs::metadata(&path).unwrap().len()).await;
        std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(&line[cut..]).unwrap();
        tail.read_new(std::fs::metadata(&path).unwrap().len()).await;
        assert_eq!(Vec::from(tail.pending), ["{\"s\":\"caf\u{e9}\"}"]);
    }

    #[tokio::test]
    async fn tail_stream_emits_multiple_lines_from_single_append() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("test.jsonl");
        std::fs::File::create(&path).unwrap();

        let stream = tail_lines(path.clone(), 0);
        tokio::pin!(stream);

        std::fs::write(&path, "a\nb\nc\n").unwrap();

        assert_eq!(
            next_line(&mut stream, Duration::from_millis(1500)).await.as_deref(),
            Some("a")
        );
        assert_eq!(
            next_line(&mut stream, Duration::from_millis(1500)).await.as_deref(),
            Some("b")
        );
        assert_eq!(
            next_line(&mut stream, Duration::from_millis(1500)).await.as_deref(),
            Some("c")
        );
    }

    #[tokio::test]
    async fn stream_returns_400_for_malformed_date() {
        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/flow/not-a-date/stream")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }


    /// A stream opened by `peer`, held for as long as the answer is. `through` is what it says it forwards for.
    async fn open_stream(app: &Router, peer: &str, through: Option<&str>) -> Response {
        open_stream_as(app, peer, through, crate::local_peer::PeerProcess::Operator).await
    }

    async fn open_stream_as(app: &Router, peer: &str, through: Option<&str>, process: crate::local_peer::PeerProcess) -> Response {
        let mut req = Request::builder().uri("/flow/2026-12-01/stream").header("host", "localhost").body(Body::empty()).unwrap();
        if let Some(from) = through {
            req.headers_mut().insert("x-forwarded-for", from.parse().unwrap());
        }
        let conn = crate::local_peer::PeerConn::judged_as(peer.parse().unwrap(), process);
        req.extensions_mut().insert(ConnectInfo(conn.clone()));
        crate::local_peer::judged(app.clone()).oneshot(req).await.unwrap()
    }

    /// As many of `tries` as opened, held.
    async fn hold_streams(app: &Router, tries: usize, who: impl Fn(usize) -> (String, Option<String>)) -> Vec<Response> {
        let mut held = Vec::new();
        for i in 0..tries {
            let (peer, through) = who(i);
            let r = open_stream(app, &peer, through.as_deref()).await;
            if r.status() == StatusCode::OK {
                held.push(r);
            }
        }
        held
    }

    /// Why: #3751.
    #[tokio::test]
    async fn remote_readers_never_take_the_live_streams_this_machine_keeps() {
        let app = build_router(TempDir::new().unwrap().path().to_path_buf());
        let held = hold_streams(&app, 100, |i| (format!("100.64.0.{i}:5555"), None)).await;
        assert_eq!(held.len(), 32, "half of the 64, however many readers ask");
        let mine = hold_streams(&app, 33, |_| ("127.0.0.1:5555".into(), None)).await;
        assert_eq!(mine.len(), 32, "the other half is still here");
        let refused = open_stream(&app, "127.0.0.1:5555", None).await;
        assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
        drop(held);
        assert_eq!(open_stream(&app, "100.64.0.9:5555", None).await.status(), StatusCode::OK, "each frees its slot as it closes");
    }

    /// Why: #3751.
    #[tokio::test]
    async fn one_remote_address_holds_only_its_part_of_the_live_streams() {
        for behind_serve in [false, true] {
            let app = build_router(TempDir::new().unwrap().path().to_path_buf());
            let from = |ip: &str| if behind_serve { ("127.0.0.1:5555".to_string(), Some(ip.to_string())) } else { (format!("{ip}:5555"), None) };
            let held = hold_streams(&app, 40, |_| from("100.64.0.7")).await;
            assert_eq!(held.len(), 16, "behind tailscale serve: {behind_serve}");
            let others = hold_streams(&app, 1, |_| from("100.64.0.8")).await;
            assert_eq!(others.len(), 1, "another device still gets one, behind tailscale serve: {behind_serve}");
            drop(held);
            assert_eq!(hold_streams(&app, 1, |_| from("100.64.0.7")).await.len(), 1);
        }
        // Named by itself, not by tailscale serve, so the name counts for nothing.
        let app = build_router(TempDir::new().unwrap().path().to_path_buf());
        let forged = hold_streams(&app, 40, |i| ("100.64.0.7:5555".into(), Some(format!("100.64.1.{i}")))).await;
        assert_eq!(forged.len(), 16);
    }

    /// Contained work reaches the loopback too, and could name a new reader each time. Why: #3751.
    #[tokio::test]
    async fn contained_work_on_this_machine_is_one_address_whatever_it_says_it_forwards_for() {
        use crate::local_peer::PeerProcess as P;
        for (process, want) in [
            (P::SandboxedWork, 16),
            (P::ContainerForwarder("com.docker.backend".into()), 16),
            // tailscaled runs as another user, so what holds its end cannot be told.
            (P::Unknown("not this user's"), 20),
        ] {
            let app = build_router(TempDir::new().unwrap().path().to_path_buf());
            let mut held = Vec::new();
            for i in 0..20 {
                let (peer, named) = (format!("127.0.0.{}:5555", 1 + i % 2), format!("100.64.1.{i}"));
                let r = open_stream_as(&app, &peer, (i % 4 != 0 || want == 20).then_some(named.as_str()), process.clone()).await;
                held.extend((r.status() == StatusCode::OK).then_some(r));
            }
            assert_eq!(held.len(), want, "{process:?}");
        }
    }

    /// This machine may use every slot no one else does. Why: #3751.
    #[tokio::test]
    async fn this_machine_may_hold_every_live_stream() {
        let app = build_router(TempDir::new().unwrap().path().to_path_buf());
        assert_eq!(hold_streams(&app, 70, |_| ("127.0.0.1:5555".into(), None)).await.len(), 64);
    }

    fn sample_addr() -> std::net::SocketAddr {
        "127.0.0.1:8765".parse().expect("addr parses")
    }

    #[test]
    fn the_wordmark_is_printed_only_to_a_terminal() {
        assert_eq!(wordmark(false), "");
        let shown = wordmark(true);
        assert!(shown.contains("██████╗  █████╗ ██████╗ ██╗  ██╗███╗   ███╗██╗   ██╗██╗  ██╗"), "{shown}");
        assert!(shown.contains("╚═════╝ ╚═╝  ╚═╝╚═╝  ╚═╝╚═╝  ╚═╝╚═╝     ╚═╝ ╚═════╝ ╚═╝  ╚═╝"), "{shown}");
        assert!(shown.ends_with("\n  🤖 Mission control for your AI fleet.\n\n"), "{shown}");
        assert_eq!(shown.lines().count(), 8, "{shown}");
    }

    #[test]
    fn startup_banner_contains_core_info() {
        let flows = PathBuf::from("/tmp/darkmux-flows-banner-test");
        let missions = PathBuf::from("/tmp/darkmux-missions-banner-test");
        let phases = PathBuf::from("/tmp/darkmux-phases-banner-test");
        let lines = build_startup_banner(
            &sample_addr(), &flows, true, &missions, true, &phases, true, 3, 9, None,
        );

        let joined = lines.join("\n");
        assert!(joined.contains("darkmux serve · v"), "title line present: {joined}");
        assert!(joined.contains("viewer:"), "viewer line present");
        assert!(
            joined.contains("http://127.0.0.1:8765/"),
            "viewer shows the addr with trailing slash"
        );
        assert!(joined.contains("flow schema:"), "schema line present");
        assert!(joined.contains(darkmux_flow::FLOW_SCHEMA_VERSION), "schema version shown");
        assert!(joined.contains("/tmp/darkmux-flows-banner-test"), "flows dir shown");
        assert!(joined.contains("missions:       3 loaded"), "mission count rendered");
        assert!(joined.contains("phases:        9 loaded"), "phase count rendered");
        assert!(joined.contains("ready"), "ready line present");
        assert!(joined.contains("Ctrl-C"), "Ctrl-C hint present");
    }

    #[test]
    fn startup_banner_warns_on_missing_flows_dir() {
        let flows = PathBuf::from("/tmp/darkmux-banner-missing-flows");
        let missions = PathBuf::from("/tmp/darkmux-banner-present-missions");
        let phases = PathBuf::from("/tmp/darkmux-banner-present-phases");
        let lines = build_startup_banner(
            &sample_addr(), &flows, false, &missions, true, &phases, true, 0, 0, None,
        );
        let joined = lines.join("\n");
        assert!(
            joined.contains("flows dir doesn't exist yet"),
            "expected flows-dir warning; got: {joined}"
        );
        assert!(
            !joined.contains("missions dir not found"),
            "should not warn about missions when missions dir exists"
        );
        assert!(
            !joined.contains("phases dir not found"),
            "should not warn about phases when phases dir exists"
        );
    }

    #[test]
    fn startup_banner_warns_on_missing_missions_dir() {
        let flows = PathBuf::from("/tmp/darkmux-banner-present-flows");
        let missions = PathBuf::from("/tmp/darkmux-banner-missing-missions");
        let phases = PathBuf::from("/tmp/darkmux-banner-present-phases");
        let lines = build_startup_banner(
            &sample_addr(), &flows, true, &missions, false, &phases, true, 0, 0, None,
        );
        let joined = lines.join("\n");
        assert!(
            joined.contains("missions dir not found"),
            "expected missions warning; got: {joined}"
        );
        assert!(
            joined.contains("/tmp/darkmux-banner-missing-missions"),
            "missions warning should include the path"
        );
        assert!(
            !joined.contains("phases dir not found"),
            "should not warn about phases when phases dir exists"
        );
    }

    #[test]
    fn startup_banner_warns_on_missing_phases_dir() {
        let flows = PathBuf::from("/tmp/darkmux-banner-present-flows");
        let missions = PathBuf::from("/tmp/darkmux-banner-present-missions");
        let phases = PathBuf::from("/tmp/darkmux-banner-missing-phases");
        let lines = build_startup_banner(
            &sample_addr(), &flows, true, &missions, true, &phases, false, 0, 0, None,
        );
        let joined = lines.join("\n");
        assert!(
            joined.contains("phases dir not found"),
            "expected phases warning; got: {joined}"
        );
        assert!(
            joined.contains("/tmp/darkmux-banner-missing-phases"),
            "phases warning should include the path"
        );
    }

    #[test]
    fn startup_banner_no_warnings_when_state_is_clean() {
        let flows = PathBuf::from("/some/flows");
        let missions = PathBuf::from("/some/missions");
        let phases = PathBuf::from("/some/phases");
        let lines = build_startup_banner(
            &sample_addr(), &flows, true, &missions, true, &phases, true, 1, 4, None,
        );
        let joined = lines.join("\n");
        assert!(!joined.contains("doesn't exist yet"), "no flows warning");
        assert!(!joined.contains("missions dir not found"), "no missions warning");
        assert!(!joined.contains("phases dir not found"), "no phases warning");
    }

    /// Why: #1247.
    #[test]
    fn startup_banner_reports_lab_dir_state() {
        let flows = PathBuf::from("/some/flows");
        let missions = PathBuf::from("/some/missions");
        let phases = PathBuf::from("/some/phases");
        let unconfigured = build_startup_banner(
            &sample_addr(), &flows, true, &missions, true, &phases, true, 0, 0, None,
        )
        .join("\n");
        assert!(
            unconfigured.contains("lab dir:") && unconfigured.contains("--lab-dir"),
            "expected the enable hint when unconfigured: {unconfigured}"
        );

        let lab = PathBuf::from("/some/lab-runs");
        let configured = build_startup_banner(
            &sample_addr(), &flows, true, &missions, true, &phases, true, 0, 0, Some(&lab),
        )
        .join("\n");
        assert!(
            configured.contains("/some/lab-runs"),
            "expected the configured lab dir path: {configured}"
        );
    }

    // POSIX-only: these spawn a real `redis-server`; serial, as they set `DARKMUX_REDIS_URL`. Why: #270.

    #[cfg(unix)]
    mod redis_aggregation {
        use super::*;
        use serial_test::serial;
        use std::process::{Child, Command, Stdio};

        use darkmux_flow::test_redis::REDIS_READY_TIMEOUT;

        fn redis_server_available() -> bool {
            let ok = Command::new("redis-server")
                .arg("--version")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            // A job that opted in never silently skips. Why: #1662.
            assert!(
                ok || std::env::var("DARKMUX_E2E_REQUIRED").is_err(),
                "redis-server is not on PATH, but DARKMUX_E2E_REQUIRED is set"
            );
            ok
        }

        struct RedisFixture {
            child: Child,
            url: String,
        }

        impl Drop for RedisFixture {
            fn drop(&mut self) {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }

        fn spawn_redis() -> RedisFixture {
            let listener = std::net::TcpListener::bind("127.0.0.1:0")
                .expect("bind ephemeral port");
            let port = listener.local_addr().unwrap().port();
            drop(listener);

            // clippy's zombie-processes lint can't see the `Drop` below that kills and waits.
            #[allow(clippy::zombie_processes)]
            let child = Command::new("redis-server")
                .args([
                    "--port", &port.to_string(),
                    "--save", "",
                    "--appendonly", "no",
                    "--bind", "127.0.0.1",
                    "--protected-mode", "no",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("redis-server spawn");

            // Bounded: a `get_connection` poll can block forever on a port another process took.
            let mut fixture = RedisFixture { child, url: format!("redis://127.0.0.1:{port}") };
            if let Err(why) = darkmux_flow::test_redis::wait_until_redis_answers(&mut fixture.child, port, REDIS_READY_TIMEOUT) {
                panic!("{why}");
            }
            fixture
        }

        fn xadd_flow_record(url: &str, record_json: &str) {
            let client = redis::Client::open(url).expect("redis client");
            let mut conn = client.get_connection().expect("conn");
            let _: String = redis::cmd("XADD")
                .arg("darkmux:flow")
                .arg("*")
                .arg("schema")
                .arg("1.8.0")
                .arg("record")
                .arg(record_json)
                .query(&mut conn)
                .expect("XADD");
        }

        fn today_utc_date() -> String {
            darkmux_flow::day_utc_now()
        }

        const WORK_STREAM: &str = "darkmux:flow";
        const TELEMETRY_STREAM: &str = "darkmux:flow:telemetry";

        fn xlen(url: &str, stream: &str) -> u64 {
            let client = redis::Client::open(url).expect("redis client");
            let mut conn = client.get_connection().expect("conn");
            redis::cmd("XLEN").arg(stream).query(&mut conn).expect("XLEN")
        }

        fn capped_sink(url: &str) -> darkmux_flow::RedisSink {
            darkmux_flow::RedisSink::new(url, WORK_STREAM, Some(100))
                .unwrap()
                .with_telemetry(TELEMETRY_STREAM, Some(100))
        }

        fn flow_record(
            action: darkmux_flow::FlowAction,
            handle: &str,
            execution: Option<&darkmux_types::execution_id::ExecutionId>,
        ) -> darkmux_flow::FlowRecord {
            use darkmux_types::session_id::{RunId, SessionId};
            let session = SessionId::adhoc(RunId::mission("telemetry-split").unwrap(), "coder", "sess-2101");
            let mut r = darkmux_flow::FlowRecord::for_session(
                &session,
                darkmux_flow::Level::Info,
                darkmux_flow::Category::Work,
                darkmux_flow::Stage::Dispatch,
                action,
                handle,
            );
            r.execution_id = execution.cloned();
            r
        }

        /// Why: #2101.
        #[test]
        #[serial]
        fn a_telemetry_flood_does_not_evict_a_usage_record() {
            if !redis_server_available() {
                eprintln!("skipping: redis-server not on PATH");
                return;
            }
            use darkmux_flow::FlowSinkWrite as _;
            let redis = spawn_redis();
            let sink = capped_sink(&redis.url);
            let execution = darkmux_types::execution_id::ExecutionId::mint();

            sink.write(&flow_record(darkmux_flow::FlowAction::TelemetryTokens, "usage-first", Some(&execution))).unwrap();
            for i in 0..1_000 {
                sink.write(&flow_record(darkmux_flow::FlowAction::MachineTelemetry, &format!("sample-{i}"), None)).unwrap();
            }

            assert_eq!(xlen(&redis.url, WORK_STREAM), 1, "the usage record stays on the work stream");
            let sampled = xlen(&redis.url, TELEMETRY_STREAM);
            assert!(sampled < 1_000, "the telemetry stream must be the one that is trimmed, holds {sampled}");

            let read = super::read_flow_records_from_redis(&redis.url, None, super::FleetScope::WithSamples).unwrap();
            let actions: Vec<&str> = read.records.iter().filter_map(|r| r["action"].as_str()).collect();
            assert_eq!(actions.first(), Some(&"telemetry.tokens"), "the usage record is read, first in hub order");
            let listing = super::read_flow_records_from_redis(&redis.url, None, super::FleetScope::Work).unwrap();
            assert!(
                listing.records.iter().all(|r| r["action"] != "machine.telemetry"),
                "a work-scope read must not pull the telemetry stream"
            );
            assert_eq!(listing.records.len(), 1);
            assert_eq!(
                actions.iter().filter(|a| **a == "machine.telemetry").count() as u64,
                sampled,
                "every sample the telemetry stream still holds is read back too"
            );
        }

        /// Why: #2101.
        #[tokio::test]
        #[serial]
        async fn the_live_tail_carries_work_records_and_machine_samples() {
            if !redis_server_available() {
                eprintln!("skipping: redis-server not on PATH");
                return;
            }
            use darkmux_flow::FlowSinkWrite as _;
            let redis = spawn_redis();
            let today = today_utc_date();
            let stream = redis_tail_lines(
                redis.url.clone(),
                vec![WORK_STREAM.to_string(), TELEMETRY_STREAM.to_string()],
                today,
            );
            tokio::pin!(stream);
            tokio::time::sleep(Duration::from_millis(150)).await;

            let sink = capped_sink(&redis.url);
            sink.write(&flow_record(darkmux_flow::FlowAction::OperatorNote, "work-note", None)).unwrap();
            sink.write(&flow_record(darkmux_flow::FlowAction::MachineTelemetry, "sample", None)).unwrap();

            let mut seen = Vec::new();
            while seen.len() < 2 {
                match next_line(&mut stream, Duration::from_millis(3000)).await {
                    Some(line) => seen.push(line),
                    None => break,
                }
            }
            assert!(seen.iter().any(|l| l.contains("work-note")), "work record missing from the tail: {seen:?}");
            assert!(seen.iter().any(|l| l.contains("machine.telemetry")), "machine sample missing from the tail: {seen:?}");
        }


        async fn body_as_array(
            response: axum::response::Response,
        ) -> Vec<serde_json::Value> {
            let bytes = to_bytes(response.into_body(), 1024 * 1024)
                .await
                .expect("body bytes");
            let body: serde_json::Value = serde_json::from_slice(&bytes)
                .expect("body parses as JSON");
            body["records"].as_array().expect("the envelope's records array").clone()
        }

        #[tokio::test]
        #[serial]
        async fn flow_endpoint_reads_from_redis_when_url_set() {
            if !redis_server_available() {
                eprintln!("skipping: redis-server not on PATH");
                return;
            }
            let redis = spawn_redis();
            let today = today_utc_date();

            let today_record = format!(
                r#"{{"ts":"{today}T12:00:00Z","action":"redis-today","machine_id":"laptop"}}"#
            );
            let other_record = r#"{"ts":"2020-01-01T12:00:00Z","action":"redis-other","machine_id":"laptop"}"#;
            xadd_flow_record(&redis.url, &today_record);
            xadd_flow_record(&redis.url, other_record);

            // SAFETY: serial-tagged test owns the env mutation window.
            unsafe { std::env::set_var("DARKMUX_REDIS_URL", &redis.url); }

            let tmp = TempDir::new().unwrap();
            let app = build_router_local(tmp.path().to_path_buf());
            let response = app
                .oneshot(
                    Request::builder()
                        .uri(format!("/flow/{today}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();

            unsafe { std::env::remove_var("DARKMUX_REDIS_URL"); }

            assert_eq!(response.status(), StatusCode::OK, "expected 200");
            let arr = body_as_array(response).await;
            assert!(
                arr.iter().any(|r| r.get("action").and_then(|v| v.as_str()) == Some("redis-today")),
                "expected `redis-today` record in response: {arr:?}"
            );
            assert!(
                arr.iter().all(|r| r.get("action").and_then(|v| v.as_str()) != Some("redis-other")),
                "expected `redis-other` (other date) filtered out: {arr:?}"
            );
        }

        /// Not a total black hole: that blocks inside the connect, before the deadline applies.
        /// Why: #1570.
        #[test]
        fn read_flow_records_from_redis_is_deadline_bounded_not_open_ended() {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let started = std::time::Instant::now();
                let r = super::read_flow_records_from_redis("redis://127.0.0.1:1", Some("2026-08-15"), super::FleetScope::WithSamples);
                let _ = tx.send((r.is_err(), started.elapsed()));
            });

            match rx.recv_timeout(std::time::Duration::from_secs(15)) {
                Ok((is_err, elapsed)) => {
                    assert!(is_err, "an unreachable peer must yield Err, not Ok");
                    assert!(
                        elapsed < std::time::Duration::from_secs(10),
                        "took {elapsed:?} — the Redis attempt is not bounded"
                    );
                }
                Err(_) => panic!(
                    "read_flow_records_from_redis did not return within 15s — it is \
                     blocking indefinitely, which is exactly the wedge #1570 exists \
                     to prevent"
                ),
            }
        }

        /// Redis unions with the local file, never replaces it. Why: #1570.
        #[test]
        fn union_output_is_chronological_when_local_only_records_predate_redis() {
            // Why: #2410.
            let rec = |ts: &str, action: &str| serde_json::json!({ "ts": ts, "action": action, "handle": "h" });
            let redis = vec![rec("2026-09-05T13:49:59Z", "machine.telemetry"), rec("2026-09-05T16:21:49Z", "machine.telemetry")];
            let local = vec![rec("2026-09-05T00:08:17Z", "dispatch.start"), rec("2026-09-05T13:01:32Z", "dispatch.start")];
            let out = super::union_flow_records(redis, local);
            let ts: Vec<&str> = out.iter().filter_map(|r| r.get("ts").and_then(|v| v.as_str())).collect();
            assert_eq!(
                ts,
                vec!["2026-09-05T00:08:17Z", "2026-09-05T13:01:32Z", "2026-09-05T13:49:59Z", "2026-09-05T16:21:49Z"],
                "the union must be chronological, not redis-then-local"
            );
        }

        #[test]
        fn redis_records_union_with_local_rather_than_replacing_them() {
            let rec = |ts: &str, action: &str| {
                serde_json::json!({ "ts": ts, "action": action, "handle": "h" })
            };
            let shared = rec("2026-07-29T01:00:00Z", "shared");
            let redis = vec![shared.clone(), rec("2026-07-29T03:00:00Z", "redis-only")];
            let local = vec![
                shared.clone(),
                rec("2026-07-29T02:51:56Z", "machine.online"),
            ];

            let out = super::union_flow_records(redis, local);

            let actions: Vec<&str> = out
                .iter()
                .filter_map(|r| r.get("action").and_then(|v| v.as_str()))
                .collect();
            assert_eq!(out.len(), 3, "expected union, got {actions:?}");
            assert!(actions.contains(&"redis-only"), "lost a Redis-only record");
            assert!(
                actions.contains(&"machine.online"),
                "LOST THE OUTAGE-WINDOW RECORD — this is the reported bug"
            );
            assert_eq!(
                actions.iter().filter(|a| **a == "shared").count(),
                1,
                "the overlapping record must not be duplicated"
            );
        }

        /// The refused port fails at connect; the field case (accepts, never answers) needs the deadline.
        /// Why: #1570.
        #[tokio::test]
        #[serial]
        async fn flow_endpoint_returns_empty_not_408_for_a_date_with_no_records() {
            let tmp = TempDir::new().unwrap();
            unsafe { std::env::set_var("DARKMUX_REDIS_URL", "redis://127.0.0.1:1"); }

            let started = std::time::Instant::now();
            let app = build_router_local(tmp.path().to_path_buf());
            let response = app
                .oneshot(
                    Request::builder()
                        .uri("/flow/2026-08-15")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let elapsed = started.elapsed();

            unsafe { std::env::remove_var("DARKMUX_REDIS_URL"); }

            assert_eq!(response.status(), StatusCode::OK, "a recordless date must not error");
            let arr = body_as_array(response).await;
            assert!(arr.is_empty(), "expected an empty array, got {} records", arr.len());
            assert!(
                elapsed < std::time::Duration::from_secs(10),
                "took {elapsed:?} — the Redis attempt is not bounded"
            );
        }

        #[tokio::test]
        #[serial]
        async fn flow_endpoint_falls_back_to_file_when_redis_unreachable() {
            let today = today_utc_date();
            let tmp = TempDir::new().unwrap();
            let local_record = format!(
                r#"{{"ts":"{today}T12:00:00Z","action":"local-fallback","machine_id":"local"}}"#
            );
            fs::write(
                tmp.path().join(format!("{today}.jsonl")),
                format!("{local_record}\n"),
            )
            .unwrap();

            unsafe { std::env::set_var("DARKMUX_REDIS_URL", "redis://127.0.0.1:1"); }

            let app = build_router_local(tmp.path().to_path_buf());
            let response = app
                .oneshot(
                    Request::builder()
                        .uri(format!("/flow/{today}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();

            unsafe { std::env::remove_var("DARKMUX_REDIS_URL"); }

            assert_eq!(response.status(), StatusCode::OK);
            let arr = body_as_array(response).await;
            assert!(
                arr.iter().any(|r| r.get("action").and_then(|v| v.as_str()) == Some("local-fallback")),
                "expected fallback to local file when Redis unreachable: {arr:?}"
            );
        }

        #[tokio::test]
        #[serial]
        async fn flow_endpoint_reads_local_file_when_redis_url_unset() {
            // The config tier is empty under test-support, so unset means Redis off. Why: #811.
            let today = today_utc_date();
            let tmp = TempDir::new().unwrap();
            let local_record = format!(
                r#"{{"ts":"{today}T12:00:00Z","action":"local-only","machine_id":"local"}}"#
            );
            fs::write(
                tmp.path().join(format!("{today}.jsonl")),
                format!("{local_record}\n"),
            )
            .unwrap();

            unsafe { std::env::remove_var("DARKMUX_REDIS_URL"); }

            let app = build_router_local(tmp.path().to_path_buf());
            let response = app
                .oneshot(
                    Request::builder()
                        .uri(format!("/flow/{today}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();

            assert_eq!(response.status(), StatusCode::OK);
            let arr = body_as_array(response).await;
            assert!(
                arr.iter().any(|r| r.get("action").and_then(|v| v.as_str()) == Some("local-only")),
                "expected local-only record: {arr:?}"
            );
        }

        #[tokio::test]
        async fn flow_file_read_caps_at_max_records_keeping_newest() {
            // Why: #900.
            let today = today_utc_date();
            let tmp = TempDir::new().unwrap();
            let total = MAX_FLOW_FILE_RECORDS + 5;
            let mut buf = String::with_capacity(total * 40);
            for i in 0..total {
                buf.push_str(&format!(r#"{{"ts":"{today}T00:00:00Z","n":{i}}}"#));
                buf.push('\n');
            }
            fs::write(tmp.path().join(format!("{today}.jsonl")), buf).unwrap();

            let records = read_flow_records_from_file(&today, tmp.path()).await.records;
            assert_eq!(records.len(), MAX_FLOW_FILE_RECORDS, "must cap at the max");
            assert_eq!(
                records.first().unwrap()["n"].as_u64().unwrap(),
                (total - MAX_FLOW_FILE_RECORDS) as u64
            );
            assert_eq!(records.last().unwrap()["n"].as_u64().unwrap(), (total - 1) as u64);
        }

        #[tokio::test]
        async fn flow_file_read_skips_the_schema_header_line() {
            let today = today_utc_date();
            let tmp = TempDir::new().unwrap();
            fs::write(
                tmp.path().join(format!("{today}.jsonl")),
                format!(
                    "{{\"_type\":\"schema\",\"version\":\"1.0.0\"}}\n\
                     {{\"ts\":\"{today}T00:00:00Z\",\"action\":\"dispatch.start\",\"session_id\":\"s1\"}}\n"
                ),
            )
            .unwrap();

            let records = read_flow_records_from_file(&today, tmp.path()).await.records;
            assert_eq!(records.len(), 1, "the schema header must not count as a record: {records:?}");
            assert_eq!(records[0]["action"], "dispatch.start");
        }

        /// Why: #2409.
        #[tokio::test]
        async fn flow_file_read_caps_the_bookend_ring_too() {
            // Why: #2410.
            let today = today_utc_date();
            let tmp = TempDir::new().unwrap();
            let total = MAX_FLOW_FILE_RECORDS + 50;
            let mut buf = String::with_capacity(total * 70);
            for i in 0..total {
                buf.push_str(&format!(
                    r#"{{"ts":"{today}T00:00:00Z","action":"dispatch.start","session_id":"s{i}","n":{i}}}"#
                ));
                buf.push('\n');
            }
            fs::write(tmp.path().join(format!("{today}.jsonl")), buf).unwrap();

            let records = read_flow_records_from_file(&today, tmp.path()).await.records;

            assert_eq!(records.len(), MAX_FLOW_FILE_RECORDS, "bookends alone must respect the cap");
            assert_eq!(
                records.first().unwrap()["n"].as_u64(),
                Some(50),
                "the NEWEST bookends are the ones kept: {:?}",
                records.first()
            );
            assert_eq!(records.last().unwrap()["n"].as_u64(), Some((total - 1) as u64));
        }

        #[tokio::test]
        async fn flow_file_read_keeps_dispatch_start_above_the_cap() {
            let today = today_utc_date();
            let tmp = TempDir::new().unwrap();
            let telemetry_count = MAX_FLOW_FILE_RECORDS;
            let total = telemetry_count + 2; // start + N telemetry + complete
            let mut buf = String::with_capacity(total * 60);
            buf.push_str(&format!(
                r#"{{"ts":"{today}T00:00:00Z","action":"dispatch.start","session_id":"s1"}}"#
            ));
            buf.push('\n');
            for i in 0..telemetry_count {
                buf.push_str(&format!(
                    r#"{{"ts":"{today}T00:00:01Z","action":"machine.telemetry","n":{i}}}"#
                ));
                buf.push('\n');
            }
            buf.push_str(&format!(
                r#"{{"ts":"{today}T23:59:59Z","action":"dispatch.complete","session_id":"s1"}}"#
            ));
            buf.push('\n');
            fs::write(tmp.path().join(format!("{today}.jsonl")), buf).unwrap();

            let records = read_flow_records_from_file(&today, tmp.path()).await.records;

            assert_eq!(
                records.len(),
                telemetry_count + 2,
                "both bookends plus every telemetry record must survive"
            );
            assert_eq!(
                records.first().unwrap()["action"].as_str(),
                Some("dispatch.start"),
                "the start bookend, pinned above the cap, must still be first: {:?}",
                records.first()
            );
            assert_eq!(
                records.last().unwrap()["action"].as_str(),
                Some("dispatch.complete"),
                "the complete bookend must still be last: {:?}",
                records.last()
            );
            let telemetry_between = &records[1..records.len() - 1];
            assert_eq!(telemetry_between.len(), telemetry_count);
            assert!(
                telemetry_between
                    .iter()
                    .all(|r| r["action"].as_str() == Some("machine.telemetry")),
                "everything between the bookends must be the telemetry ring, in file order"
            );
            for (i, r) in telemetry_between.iter().enumerate() {
                assert_eq!(
                    r["n"].as_u64().unwrap(),
                    i as u64,
                    "telemetry ring must stay in file (chronological) order"
                );
            }
        }

        /// Why: #2409.
        #[tokio::test]
        async fn flow_file_read_under_cap_returns_everything_unchanged() {
            let today = today_utc_date();
            let tmp = TempDir::new().unwrap();
            let mut buf = String::new();
            buf.push_str(&format!(
                r#"{{"ts":"{today}T00:00:00Z","action":"dispatch.start","session_id":"s1"}}"#
            ));
            buf.push('\n');
            for i in 0..50 {
                buf.push_str(&format!(
                    r#"{{"ts":"{today}T00:00:01Z","action":"machine.telemetry","n":{i}}}"#
                ));
                buf.push('\n');
            }
            buf.push_str(&format!(
                r#"{{"ts":"{today}T00:01:00Z","action":"dispatch.complete","session_id":"s1"}}"#
            ));
            buf.push('\n');
            fs::write(tmp.path().join(format!("{today}.jsonl")), buf).unwrap();

            let records = read_flow_records_from_file(&today, tmp.path()).await.records;

            assert_eq!(records.len(), 52, "under the cap: nothing dropped, nothing duplicated");
            assert_eq!(records.first().unwrap()["action"].as_str(), Some("dispatch.start"));
            assert_eq!(records.last().unwrap()["action"].as_str(), Some("dispatch.complete"));
            for (i, r) in records[1..51].iter().enumerate() {
                assert_eq!(r["n"].as_u64().unwrap(), i as u64);
            }
        }

        #[tokio::test]
        async fn flow_file_read_skips_a_pathological_oversize_line() {
            // Why: #925.
            let today = today_utc_date();
            let tmp = TempDir::new().unwrap();
            let mut buf = String::new();
            buf.push_str(&format!(r#"{{"ts":"{today}T00:00:00Z","n":1}}"#));
            buf.push('\n');
            buf.push('\n'); // empty line — skipped
            buf.push_str("not valid json\n"); // non-JSON — skipped
            buf.push_str(&"x".repeat(MAX_FLOW_LINE_BYTES + 100)); // over-cap — skipped
            buf.push('\n');
            buf.push_str(&format!(r#"{{"ts":"{today}T00:00:00Z","n":2}}"#));
            buf.push('\n');
            fs::write(tmp.path().join(format!("{today}.jsonl")), buf).unwrap();

            let records = read_flow_records_from_file(&today, tmp.path()).await.records;
            assert_eq!(records.len(), 2, "oversize/empty/non-JSON lines skipped, valid kept");
            assert_eq!(records[0]["n"].as_u64().unwrap(), 1);
            assert_eq!(records[1]["n"].as_u64().unwrap(), 2);
        }


        #[tokio::test]
        #[serial]
        async fn redis_tail_lines_emits_xadded_records_for_today() {
            if !redis_server_available() {
                eprintln!("skipping: redis-server not on PATH");
                return;
            }
            let redis = spawn_redis();
            let today = today_utc_date();

            let pre = format!(
                r#"{{"ts":"{today}T08:00:00Z","action":"pre-existing"}}"#
            );
            xadd_flow_record(&redis.url, &pre);

            let stream = redis_tail_lines(
                redis.url.clone(),
                vec!["darkmux:flow".to_string()],
                today.clone(),
            );
            tokio::pin!(stream);

            // Let the stream read the current last id before the next XADD.
            tokio::time::sleep(Duration::from_millis(150)).await;

            let post = format!(
                r#"{{"ts":"{today}T12:00:00Z","action":"post-open"}}"#
            );
            xadd_flow_record(&redis.url, &post);

            let got = next_line(&mut stream, Duration::from_millis(3000)).await;
            assert!(
                got.as_ref().is_some_and(|s| s.contains("post-open")),
                "expected post-open record to arrive over the tail; got {got:?}"
            );
            assert!(
                !got.as_ref().unwrap().contains("pre-existing"),
                "tail-from-now must NOT replay history; got {got:?}"
            );
        }

        #[tokio::test]
        #[serial]
        async fn the_redis_flow_stream_redacts_for_a_remote_reader_through_the_handler() {
            use futures::StreamExt;
            if !redis_server_available() {
                eprintln!("skipping: redis-server not on PATH");
                return;
            }
            let redis = spawn_redis();
            let today = today_utc_date();
            let prev = std::env::var_os("DARKMUX_REDIS_URL");
            unsafe { std::env::set_var("DARKMUX_REDIS_URL", &redis.url) };
            let mut outcomes = Vec::new();
            for from in ["10.0.0.9:5555", "127.0.0.1:5555"] {
                let app = build_router_local(PathBuf::new());
                let mut req = Request::builder().uri(format!("/flow/{today}/stream")).header("host", "localhost").body(Body::empty()).unwrap();
                req.extensions_mut().insert(ConnectInfo(crate::local_peer::operator(from.parse::<SocketAddr>().unwrap())));
                let mut body = app.oneshot(req).await.unwrap().into_body().into_data_stream();
                tokio::time::sleep(Duration::from_millis(300)).await;
                let record = format!(
                    r#"{{"ts":"{today}T12:00:00Z","action":"x.y","cwd":"/Users/someone/w","endpoint":"http://[fd7a:115c:a1e0::53]:1234/v1","peer":"100.64.7.7","marker":"redis-marker"}}"#
                );
                xadd_flow_record(&redis.url, &record);
                let mut seen = String::new();
                let _ = tokio::time::timeout(Duration::from_secs(5), async {
                    while let Some(Ok(chunk)) = body.next().await {
                        seen.push_str(&String::from_utf8_lossy(&chunk));
                        if seen.contains("redis-marker") {
                            break;
                        }
                    }
                })
                .await;
                outcomes.push(seen);
            }
            match prev {
                Some(v) => unsafe { std::env::set_var("DARKMUX_REDIS_URL", v) },
                None => unsafe { std::env::remove_var("DARKMUX_REDIS_URL") },
            }
            let (remote, local) = (&outcomes[0], &outcomes[1]);
            assert!(remote.contains("redis-marker"), "the record reached the remote reader: {remote}");
            for secret in ["someone", "fd7a", "100.64.7.7"] {
                assert!(!remote.contains(secret), "remote saw `{secret}`: {remote}");
                assert!(local.contains(secret), "this machine reads `{secret}` unchanged: {local}");
            }
        }

        /// Spawned here, not via `redis_tail_lines`, so its exit is assertable. Why: #1596.
        #[tokio::test]
        #[serial]
        async fn redis_tail_task_exits_when_consumer_drops_while_quiet() {
            if !redis_server_available() {
                eprintln!("skipping: redis-server not on PATH");
                return;
            }
            let redis = spawn_redis();
            let (tx, rx) = tokio::sync::mpsc::channel::<String>(8);
            let task = tokio::spawn(redis_tail_task(
                tx,
                redis.url.clone(),
                "darkmux:flow".to_string(),
                today_utc_date(),
            ));
            tokio::time::sleep(Duration::from_millis(300)).await;
            drop(rx);
            tokio::time::timeout(Duration::from_millis(3000), task)
                .await
                .expect("producer task must exit after the consumer drops — not loop forever")
                .expect("task must not panic");
        }

        /// Why: #3432.
        #[tokio::test]
        #[serial]
        async fn a_tail_keeps_one_connection_across_its_polls() {
            if !redis_server_available() {
                eprintln!("skipping: redis-server not on PATH");
                return;
            }
            let redis = spawn_redis();
            let today = today_utc_date();
            let mut conn = redis::Client::open(redis.url.as_str()).unwrap().get_connection().unwrap();
            let connects = |conn: &mut redis::Connection| -> u64 {
                let info: String = redis::cmd("INFO").arg("stats").query(conn).unwrap();
                info.lines()
                    .find_map(|l| l.strip_prefix("total_connections_received:"))
                    .and_then(|n| n.trim().parse().ok())
                    .unwrap()
            };
            let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(8);
            let task = tokio::spawn(redis_tail_task(tx, redis.url.clone(), "darkmux:flow".to_string(), today.clone()));
            tokio::time::sleep(Duration::from_millis(400)).await;
            let before = connects(&mut conn);
            tokio::time::sleep(Duration::from_millis(2600)).await;
            let after = connects(&mut conn);
            xadd_flow_record(&redis.url, &format!(r#"{{"ts":"{today}T12:00:00Z","action":"kept"}}"#));
            let got = tokio::time::timeout(Duration::from_millis(3000), rx.recv()).await.expect("a record within 3s");
            assert_eq!(after - before, 0, "no new connection across quiet polls");
            assert!(got.is_some_and(|s| s.contains("kept")));

            let before_kill = connects(&mut conn);
            let _: u64 = redis::cmd("CLIENT").arg("KILL").arg("TYPE").arg("normal").arg("SKIPME").arg("yes").query(&mut conn).unwrap();
            tokio::time::sleep(Duration::from_millis(2000)).await;
            xadd_flow_record(&redis.url, &format!(r#"{{"ts":"{today}T12:00:01Z","action":"reopened"}}"#));
            let got = tokio::time::timeout(Duration::from_millis(3000), rx.recv()).await.expect("a record after the reopen");
            let reopens = connects(&mut conn) - before_kill - 1; // less the xadd helper's own connection
            drop(rx);
            let _ = tokio::time::timeout(Duration::from_millis(3000), task).await;
            assert!(got.is_some_and(|s| s.contains("reopened")));
            assert_eq!(reopens, 1, "one reopen after the connection was dropped");
        }

        #[tokio::test]
        #[serial]
        async fn redis_tail_lines_filters_records_for_other_dates() {
            if !redis_server_available() {
                eprintln!("skipping: redis-server not on PATH");
                return;
            }
            let redis = spawn_redis();
            let today = today_utc_date();

            let stream = redis_tail_lines(
                redis.url.clone(),
                vec!["darkmux:flow".to_string()],
                today.clone(),
            );
            tokio::pin!(stream);

            tokio::time::sleep(Duration::from_millis(150)).await;

            xadd_flow_record(
                &redis.url,
                r#"{"ts":"2020-01-01T12:00:00Z","action":"other-date"}"#,
            );
            let today_record = format!(
                r#"{{"ts":"{today}T12:00:00Z","action":"matching-date"}}"#
            );
            xadd_flow_record(&redis.url, &today_record);

            let got = next_line(&mut stream, Duration::from_millis(3000)).await;
            assert!(
                got.as_ref().is_some_and(|s| s.contains("matching-date")),
                "expected matching-date record; got {got:?}"
            );
            assert!(
                !got.as_ref().unwrap().contains("other-date"),
                "other-date record must be filtered: {got:?}"
            );
        }

        /// Only the refused-connect case is verified; a silent timeout needs a tarpit fixture. Why: #293.
        #[tokio::test]
        async fn redis_tail_lines_exits_after_persistent_xread_failures() {
            use futures::StreamExt;
            let stream = redis_tail_lines(
                "redis://127.0.0.1:1".to_string(),
                vec!["darkmux:flow".to_string()],
                "2026-05-23".to_string(),
            );
            tokio::pin!(stream);

            let read_synthetic = async {
                while let Some(line) = stream.next().await {
                    if line.contains("\"stream.error\"") {
                        return Some(line);
                    }
                }
                None
            };
            let synthetic = tokio::time::timeout(Duration::from_secs(10), read_synthetic)
                .await
                .expect("redis_tail_lines should emit synthetic + exit within 10s");
            assert!(
                synthetic.is_some(),
                "expected a stream.error synthetic record before the channel closed"
            );
            let line = synthetic.unwrap();
            assert!(
                line.contains("redis_tail_lines"),
                "synthetic record's handle should name the source; got: {line}"
            );
            assert!(
                line.contains("darkmux:flow"),
                "synthetic record's reasoning should name the stream; got: {line}"
            );

            let post = tokio::time::timeout(Duration::from_secs(2), stream.next())
                .await
                .expect("channel close should be observable within 2s of synthetic");
            assert!(
                post.is_none(),
                "channel must close after the synthetic; got: {post:?}"
            );
        }

        #[tokio::test]
        #[serial]
        async fn flow_stream_handler_uses_redis_when_url_set() {
            if !redis_server_available() {
                eprintln!("skipping: redis-server not on PATH");
                return;
            }
            let redis = spawn_redis();
            let today = today_utc_date();
            unsafe { std::env::set_var("DARKMUX_REDIS_URL", &redis.url); }

            let tmp = TempDir::new().unwrap();
            let app = build_router_local(tmp.path().to_path_buf());
            let response = app
                .oneshot(
                    Request::builder()
                        .uri(format!("/flow/{today}/stream"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();

            assert_eq!(response.status(), StatusCode::OK);
            let content_type = response
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            assert!(
                content_type.starts_with("text/event-stream"),
                "expected SSE content-type; got {content_type}"
            );

            use futures::StreamExt;
            let mut body = response.into_body().into_data_stream();

            // Give the handler a beat to probe Redis + start XREAD.
            tokio::time::sleep(Duration::from_millis(200)).await;

            let record = format!(
                r#"{{"ts":"{today}T12:00:00Z","action":"sse-redis-end-to-end"}}"#
            );
            xadd_flow_record(&redis.url, &record);

            let read_fut = async {
                let mut acc = Vec::new();
                while let Some(Ok(chunk)) = body.next().await {
                    acc.extend_from_slice(&chunk);
                    let s = String::from_utf8_lossy(&acc);
                    if s.contains("sse-redis-end-to-end") {
                        return s.into_owned();
                    }
                }
                String::from_utf8_lossy(&acc).into_owned()
            };
            let got = tokio::time::timeout(Duration::from_secs(3), read_fut)
                .await
                .unwrap_or_default();

            unsafe { std::env::remove_var("DARKMUX_REDIS_URL"); }

            assert!(
                got.contains("sse-redis-end-to-end"),
                "expected XADD'd record to surface as SSE event; got: {got:?}"
            );
        }

        /// Why: #2101.
        #[tokio::test]
        #[serial]
        async fn flow_stream_handler_carries_the_telemetry_stream() {
            if !redis_server_available() {
                eprintln!("skipping: redis-server not on PATH");
                return;
            }
            let redis = spawn_redis();
            let today = today_utc_date();
            unsafe { std::env::set_var("DARKMUX_REDIS_URL", &redis.url); }
            let tmp = TempDir::new().unwrap();
            let app = build_router_local(tmp.path().to_path_buf());
            let response = app
                .oneshot(Request::builder().uri(format!("/flow/{today}/stream")).body(Body::empty()).unwrap())
                .await
                .unwrap();
            use futures::StreamExt;
            let mut body = response.into_body().into_data_stream();
            tokio::time::sleep(Duration::from_millis(300)).await;
            let client = redis::Client::open(redis.url.as_str()).unwrap();
            let mut conn = client.get_connection().unwrap();
            let record = format!(r#"{{"ts":"{today}T12:00:00Z","action":"sse-telemetry-sample"}}"#);
            let _: String = redis::cmd("XADD")
                .arg(TELEMETRY_STREAM).arg("*").arg("schema").arg("2.0.0").arg("record").arg(&record)
                .query(&mut conn).unwrap();
            let read_fut = async {
                let mut acc = Vec::new();
                while let Some(Ok(chunk)) = body.next().await {
                    acc.extend_from_slice(&chunk);
                    if String::from_utf8_lossy(&acc).contains("sse-telemetry-sample") {
                        break;
                    }
                }
                String::from_utf8_lossy(&acc).into_owned()
            };
            let got = tokio::time::timeout(Duration::from_secs(3), read_fut).await.unwrap_or_default();
            unsafe { std::env::remove_var("DARKMUX_REDIS_URL"); }
            assert!(got.contains("sse-telemetry-sample"), "the telemetry stream is not in the live view: {got:?}");
        }

        /// The lab records and generation heartbeats the hub never carries come from the local day file.
        /// Why: #2101, #3210.
        #[tokio::test]
        #[serial]
        async fn the_redis_flow_stream_also_sends_what_stays_off_the_hub_from_the_local_file() {
            use futures::StreamExt;
            use std::io::Write;
            if !redis_server_available() {
                eprintln!("skipping: redis-server not on PATH");
                return;
            }
            let redis = spawn_redis();
            let today = today_utc_date();
            unsafe { std::env::set_var("DARKMUX_REDIS_URL", &redis.url); }
            let tmp = TempDir::new().unwrap();
            let day_file = tmp.path().join(format!("{today}.jsonl"));
            fs::write(&day_file, "").unwrap();
            let app = build_router_local(tmp.path().to_path_buf());
            let response = app
                .oneshot(Request::builder().uri(format!("/flow/{today}/stream")).body(Body::empty()).unwrap())
                .await
                .unwrap();
            let mut body = response.into_body().into_data_stream();
            tokio::time::sleep(Duration::from_millis(300)).await;

            let lab = "pepper-grinder-deep-1792325841-1.lab.adhoc.coder.pepper-grinder";
            let work = "dispatch-coder-1792326044-38a8-0.adhoc.coder.thinkcap";
            let opener = r#"{"turn_seq":1,"cumulative_chars":0,"sampled_at_ms":1,"generated_chars":0,"prompt_chars":9000}"#;
            let beat = r#"{"turn_seq":1,"partial_index":9,"cumulative_chars":0,"sampled_at_ms":2,"generated_chars":120}"#;
            let relayed = r#"{"turn_seq":1,"partial_index":12,"cumulative_chars":0,"sampled_at_ms":3,"generated_chars":200,"hub_relay":true}"#;
            let line = |action: &str, session: &str, marker: &str, payload: &str| {
                format!(r#"{{"ts":"{today}T12:00:00Z","action":"{action}","session_id":"{session}","handle":"{marker}","payload":{payload}}}"#)
            };
            let hb = "dispatch.turn.heartbeat";
            let on_hub = [
                line("dispatch.turn", work, "work-turn", r#"{"turn_seq":1}"#),
                line(hb, work, "work-opener", opener),
                line(hb, work, "work-relayed", relayed),
            ];
            {
                let mut f = fs::OpenOptions::new().append(true).open(&day_file).unwrap();
                for l in [
                    line(hb, lab, "lab-beat", beat),
                    line(hb, lab, "lab-opener", opener),
                    line("dispatch.turn", lab, "lab-turn", r#"{"turn_seq":1}"#),
                    line(hb, work, "work-beat", beat),
                ]
                .iter()
                .chain(on_hub.iter())
                {
                    writeln!(f, "{l}").unwrap();
                }
            }
            for l in &on_hub {
                xadd_flow_record(&redis.url, l);
            }

            let wanted = ["lab-beat", "lab-opener", "lab-turn", "work-beat", "work-turn", "work-opener", "work-relayed"];
            let mut seen = String::new();
            let _ = tokio::time::timeout(Duration::from_secs(4), async {
                while let Some(Ok(chunk)) = body.next().await {
                    seen.push_str(&String::from_utf8_lossy(&chunk));
                    if wanted.iter().all(|m| seen.contains(&format!("\"{m}\""))) {
                        break;
                    }
                }
            })
            .await;
            // Long enough for another file poll: a duplicate would land by now.
            let _ = tokio::time::timeout(Duration::from_millis(700), async {
                while let Some(Ok(chunk)) = body.next().await {
                    seen.push_str(&String::from_utf8_lossy(&chunk));
                }
            })
            .await;
            unsafe { std::env::remove_var("DARKMUX_REDIS_URL"); }

            for m in wanted {
                assert_eq!(seen.matches(&format!("\"{m}\"")).count(), 1, "`{m}` reaches the viewer exactly once: {seen:?}");
            }
        }

        /// Why: #3122.
        #[tokio::test]
        #[serial]
        async fn the_redis_flow_stream_ends_when_redis_goes_away() {
            use futures::StreamExt;
            if !redis_server_available() {
                eprintln!("skipping: redis-server not on PATH");
                return;
            }
            let mut redis = spawn_redis();
            let today = today_utc_date();
            unsafe { std::env::set_var("DARKMUX_REDIS_URL", &redis.url); }
            let tmp = TempDir::new().unwrap();
            fs::write(tmp.path().join(format!("{today}.jsonl")), "").unwrap();
            let app = build_router_local(tmp.path().to_path_buf());
            let response = app
                .oneshot(Request::builder().uri(format!("/flow/{today}/stream")).body(Body::empty()).unwrap())
                .await
                .unwrap();
            let mut body = response.into_body().into_data_stream();
            tokio::time::sleep(Duration::from_millis(300)).await;
            redis.child.kill().unwrap();
            let _ = redis.child.wait();
            let mut seen = String::new();
            let ended = tokio::time::timeout(Duration::from_secs(15), async {
                while let Some(chunk) = body.next().await {
                    if let Ok(c) = chunk {
                        seen.push_str(&String::from_utf8_lossy(&c));
                    }
                }
            })
            .await;
            unsafe { std::env::remove_var("DARKMUX_REDIS_URL"); }
            assert!(ended.is_ok(), "the response stayed open after the hub tail gave up: {seen:?}");
        }

        /// Why: #2101.
        #[tokio::test]
        #[serial]
        async fn a_dispatch_replay_carries_the_peers_host_samples_from_the_hub() {
            if !redis_server_available() {
                eprintln!("skipping: redis-server not on PATH");
                return;
            }
            let redis = spawn_redis();
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
            let ts = |ago: i64| darkmux_flow::ts_utc_at(now - ago);
            let add = |stream: &str, json: String| {
                let client = redis::Client::open(redis.url.as_str()).unwrap();
                let mut conn = client.get_connection().unwrap();
                let _: String = redis::cmd("XADD").arg(stream).arg("*").arg("schema").arg("2.0.0").arg("record").arg(json).query(&mut conn).unwrap();
            };
            let rec = |action: &str, ago: i64| {
                format!(r#"{{"ts":"{}","action":"{action}","session_id":"sess-peer","machine_uid":"UID-PEER","handle":"h"}}"#, ts(ago))
            };
            add(WORK_STREAM, rec("dispatch.start", 60));
            add(WORK_STREAM, rec("dispatch.complete", 20));
            add(TELEMETRY_STREAM, format!(r#"{{"ts":"{}","action":"machine.telemetry","machine_uid":"UID-PEER","handle":"sample"}}"#, ts(40)));
            unsafe { std::env::set_var("DARKMUX_REDIS_URL", &redis.url); }
            let tmp = TempDir::new().unwrap();
            let app = build_router_local(tmp.path().to_path_buf());
            let response = app
                .oneshot(Request::builder().uri("/flow-dispatch/sess-peer").body(Body::empty()).unwrap())
                .await
                .unwrap();
            unsafe { std::env::remove_var("DARKMUX_REDIS_URL"); }
            let arr = body_as_array(response).await;
            let actions: Vec<&str> = arr.iter().filter_map(|r| r["action"].as_str()).collect();
            assert!(actions.contains(&"machine.telemetry"), "the peer's host sample is missing from its run's records: {actions:?}");
            assert!(actions.contains(&"dispatch.start"), "{actions:?}");
        }

        /// Why: #2101.
        #[tokio::test]
        #[serial]
        async fn a_tail_that_loses_one_stream_closes_instead_of_staying_half_alive() {
            if !redis_server_available() {
                eprintln!("skipping: redis-server not on PATH");
                return;
            }
            use futures::StreamExt;
            let redis = spawn_redis();
            let client = redis::Client::open(redis.url.as_str()).unwrap();
            let mut conn = client.get_connection().unwrap();
            let _: () = redis::cmd("SET").arg("not-a-stream").arg("x").query(&mut conn).unwrap();
            let stream = redis_tail_lines(
                redis.url.clone(),
                vec![WORK_STREAM.to_string(), "not-a-stream".to_string()],
                today_utc_date(),
            );
            tokio::pin!(stream);
            let drained = tokio::time::timeout(Duration::from_secs(20), async { while stream.next().await.is_some() {} }).await;
            assert!(drained.is_ok(), "the tail stayed open on the healthy stream after the other stream's task ended");
        }

        /// Why: #2101.
        #[tokio::test]
        async fn one_tail_task_ending_closes_the_channel() {
            let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(4);
            let mut tasks = tokio::task::JoinSet::new();
            let forever = tx.clone();
            tasks.spawn(async move {
                let _held = forever;
                std::future::pending::<()>().await;
            });
            tasks.spawn(async {});
            drop(tx);
            tokio::spawn(super::end_tail_when_any_task_ends(tasks));
            let closed = tokio::time::timeout(Duration::from_secs(3), rx.recv()).await;
            assert!(matches!(closed, Ok(None)), "the channel must close once any task ends: {closed:?}");
        }

        // The peer-graph proxy test moved to `tests/e2e_mission_graph_peer_proxy.rs`, where a skip fails.
        // Why: #1466, #1662.

        /// Why: #3432.
        #[tokio::test]
        #[serial]
        async fn the_presence_readers_share_one_read_per_key_space() {
            if !redis_server_available() {
                eprintln!("skipping: redis-server not on PATH");
                return;
            }
            let redis = spawn_redis();
            let mut conn = redis::Client::open(redis.url.as_str()).unwrap().get_connection().unwrap();
            let now = darkmux_flow::presence::now_ms();
            for uid in ["UID-A", "UID-B"] {
                let beat = serde_json::json!({ "machine_uid": uid, "display_name": uid, "schema_version": "1", "beat_ts_ms": now });
                let _: () = redis::cmd("SET").arg(darkmux_flow::presence::presence_key(uid)).arg(beat.to_string()).arg("EX").arg(60).query(&mut conn).unwrap();
            }
            for sid in ["S-1", "S-2", "S-3"] {
                let beat = serde_json::json!({ "session_id": sid, "display_name": "laptop", "beat_ts_ms": now, "mission_id": "M-1" });
                let _: () = redis::cmd("SET").arg(darkmux_flow::session_presence::session_key(sid)).arg(beat.to_string()).arg("EX").arg(60).query(&mut conn).unwrap();
            }
            let stat = |conn: &mut redis::Connection, name: &str| -> u64 {
                let info: String = redis::cmd("INFO").arg("all").query(conn).unwrap();
                info.lines()
                    .find_map(|l| l.strip_prefix(name))
                    .and_then(|rest| rest.trim_start_matches(':').split([',', '\r']).next())
                    .map(|v| v.trim_start_matches("calls="))
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(0)
            };
            let (connects0, gets0, scans0) =
                (stat(&mut conn, "total_connections_received"), stat(&mut conn, "cmdstat_get:"), stat(&mut conn, "cmdstat_scan:"));
            unsafe { std::env::set_var("DARKMUX_REDIS_URL", &redis.url) };
            let tmp = TempDir::new().unwrap();
            let get = |uri: &'static str| {
                let app = build_router_local(tmp.path().to_path_buf());
                async move {
                    let response = app.oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap()).await.unwrap();
                    let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
                    serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
                }
            };
            let machines = get("/fleet/machines/live").await;
            let dispatches = get("/fleet/dispatches/live").await;
            let again = (get("/fleet/machines/live").await, get("/fleet/dispatches/live").await);
            let live = tokio::task::spawn_blocking(super::super::live_session_ids).await.unwrap();
            unsafe { std::env::remove_var("DARKMUX_REDIS_URL") };
            let (connects, gets, scans) = (
                stat(&mut conn, "total_connections_received") - connects0,
                stat(&mut conn, "cmdstat_get:") - gets0,
                stat(&mut conn, "cmdstat_scan:") - scans0,
            );
            assert_eq!(machines["machines"].as_array().map(Vec::len), Some(2), "{machines}");
            assert_eq!(dispatches["dispatches"].as_array().map(Vec::len), Some(3), "{dispatches}");
            assert_eq!((&again.0, &again.1), (&machines, &dispatches), "served from the same reads");
            assert_eq!(live.map(|s| s.len()), Some(4), "three sessions and their mission");
            assert_eq!(scans, 2, "one read per key space for five reads");
            assert_eq!(connects, 1, "both key spaces read on the one kept connection");
            assert_eq!(gets, 0, "beats come back in one MGET, not a GET each");
        }

        fn hub_stat(conn: &mut redis::Connection, name: &str) -> u64 {
            let info: String = redis::cmd("INFO").arg("all").query(conn).unwrap();
            info.lines()
                .find_map(|l| l.strip_prefix(name))
                .and_then(|rest| rest.trim_start_matches(':').split([',', '\r']).next())
                .map(|v| v.trim_start_matches("calls="))
                .and_then(|n| n.parse().ok())
                .unwrap_or(0)
        }

        fn seeded_hub() -> (RedisFixture, redis::Connection) {
            let redis = spawn_redis();
            let mut conn = redis::Client::open(redis.url.as_str()).unwrap().get_connection().unwrap();
            let now = darkmux_flow::presence::now_ms();
            for uid in ["UID-A", "UID-B"] {
                let beat = serde_json::json!({ "machine_uid": uid, "display_name": uid, "schema_version": "1", "beat_ts_ms": now });
                let _: () = redis::cmd("SET").arg(darkmux_flow::presence::presence_key(uid)).arg(beat.to_string()).arg("EX").arg(60).query(&mut conn).unwrap();
            }
            for sid in ["S-1", "S-2", "S-3"] {
                let beat = serde_json::json!({ "session_id": sid, "display_name": "laptop", "beat_ts_ms": now });
                let _: () = redis::cmd("SET").arg(darkmux_flow::session_presence::session_key(sid)).arg(beat.to_string()).arg("EX").arg(60).query(&mut conn).unwrap();
            }
            let record = serde_json::json!({ "ts": "2026-11-16T00:00:00Z", "level": "info", "action": "dispatch.start", "session_id": "S-1" });
            let _: String = redis::cmd("XADD").arg(WORK_STREAM).arg("*").arg("schema").arg("1.8.0").arg("record").arg(record.to_string()).query(&mut conn).unwrap();
            (redis, conn)
        }

        fn refresh_hub_view(url: &darkmux_flow::RawRedisUrl, caches: &crate::fleet_window::FleetCaches, at: std::time::SystemTime) -> (usize, usize, bool, usize) {
            use super::super::{machine_beats, session_beats, PresenceRead};
            let (machines, m_state) = machine_beats(url, PresenceRead::FRESH);
            let (sessions, s_state) = session_beats(url, PresenceRead::FRESH);
            assert!(matches!(m_state, source_state::SourceState::Ok), "machines: {m_state:?}");
            assert!(matches!(s_state, source_state::SourceState::Ok), "sessions: {s_state:?}");
            let clock = super::super::hub_time_ms(url).is_some();
            let window = crate::fleet_window::read_fleet_cached(caches, FleetScope::WithSamples, at, || Some(url.clone()));
            assert!(matches!(window.state, source_state::SourceState::Ok), "window: {:?}", window.state);
            (machines.len(), sessions.len(), clock, window.records.len())
        }

        /// Why: #3432.
        #[test]
        #[serial]
        fn hub_view_refreshes_open_a_constant_number_of_connections() {
            if !redis_server_available() {
                eprintln!("skipping: redis-server not on PATH");
                return;
            }
            let (redis, mut conn) = seeded_hub();
            let url = darkmux_flow::RawRedisUrl::new(redis.url.clone());
            let caches = crate::fleet_window::FleetCaches::default();
            let t0 = std::time::SystemTime::now();
            let connects0 = hub_stat(&mut conn, "total_connections_received");
            for i in 0..5u64 {
                let seen = refresh_hub_view(&url, &caches, t0 + Duration::from_secs(10 * i));
                assert_eq!(seen, (2, 3, true, 1), "refresh {i}");
            }
            let connects = hub_stat(&mut conn, "total_connections_received") - connects0;
            eprintln!("hub connections opened over 5 view refreshes: {connects}");
            assert_eq!(connects, 2, "one kept connection for presence and the clock, one for the fleet window");
        }

        /// Why: #3432.
        #[test]
        #[serial]
        fn a_dropped_hub_connection_is_opened_again_and_the_read_answers() {
            if !redis_server_available() {
                eprintln!("skipping: redis-server not on PATH");
                return;
            }
            let (redis, mut conn) = seeded_hub();
            let url = darkmux_flow::RawRedisUrl::new(redis.url.clone());
            let caches = crate::fleet_window::FleetCaches::default();
            let t0 = std::time::SystemTime::now();
            let connects0 = hub_stat(&mut conn, "total_connections_received");
            assert_eq!(refresh_hub_view(&url, &caches, t0), (2, 3, true, 1));
            for i in 1..3u64 {
                let killed: u64 = redis::cmd("CLIENT").arg("KILL").arg("TYPE").arg("normal").arg("SKIPME").arg("yes").query(&mut conn).unwrap();
                assert_eq!(killed, 2, "the two kept connections were open");
                assert_eq!(refresh_hub_view(&url, &caches, t0 + Duration::from_secs(10 * i)), (2, 3, true, 1), "refresh {i}");
            }
            let connects = hub_stat(&mut conn, "total_connections_received") - connects0;
            assert_eq!(connects, 6, "each drop costs one new connection per kept one");
        }

        /// After a failed read (a deadline can leave a reply on the socket) the next opens anew. Why: #3432.
        #[test]
        #[serial]
        fn a_failed_read_gives_up_its_kept_connection() {
            if !redis_server_available() {
                eprintln!("skipping: redis-server not on PATH");
                return;
            }
            let (redis, mut conn) = seeded_hub();
            let kept = crate::hub_conn::KeptHubConnection::new();
            let ping = |c: &mut redis::Connection| anyhow::Ok(redis::cmd("PING").query::<String>(c)?);
            let connects0 = hub_stat(&mut conn, "total_connections_received");
            kept.read(&redis.url, "a probe", ping).unwrap();
            assert!(kept.is_kept());
            assert!(kept.read(&redis.url, "a probe", |_| anyhow::Ok(Err::<(), _>(anyhow::anyhow!("a failed read"))?)).is_err());
            assert!(!kept.is_kept(), "a failed read keeps nothing");
            kept.read(&redis.url, "a probe", ping).unwrap();
            assert_eq!(hub_stat(&mut conn, "total_connections_received") - connects0, 2, "the read after the failure opened a new one");
        }

        /// Why: #3432.
        #[test]
        #[serial]
        fn a_kept_connection_is_never_used_for_another_hub() {
            if !redis_server_available() {
                eprintln!("skipping: redis-server not on PATH");
                return;
            }
            let (a, b) = (spawn_redis(), spawn_redis());
            for (hub, value) in [(&a, "a"), (&b, "b")] {
                let mut c = redis::Client::open(hub.url.as_str()).unwrap().get_connection().unwrap();
                let _: () = redis::cmd("SET").arg("which").arg(value).query(&mut c).unwrap();
            }
            let kept = crate::hub_conn::KeptHubConnection::new();
            let which = |c: &mut redis::Connection| anyhow::Ok(redis::cmd("GET").arg("which").query::<String>(c)?);
            assert_eq!(kept.read(&a.url, "a probe", which).unwrap(), "a");
            assert_eq!(kept.read(&b.url, "a probe", which).unwrap(), "b");
            assert_eq!(kept.read(&a.url, "a probe", which).unwrap(), "a");
        }

        /// Redis keeps an authenticated connection when the password changes. Why: #3432.
        #[test]
        #[serial]
        fn a_rotated_password_stops_working_within_its_lifetime() {
            if !redis_server_available() {
                eprintln!("skipping: redis-server not on PATH");
                return;
            }
            use crate::hub_conn::{KeptHubConnection, ROTATED_PASSWORD_LIFETIME};
            let redis = spawn_redis();
            let mut admin = redis::Client::open(redis.url.as_str()).unwrap().get_connection().unwrap();
            let _: () = redis::cmd("CONFIG").arg("SET").arg("requirepass").arg("old-pass").query(&mut admin).unwrap();
            let url = redis.url.replacen("redis://", "redis://:old-pass@", 1);
            let kept = KeptHubConnection::new();
            let ping = |c: &mut redis::Connection| anyhow::Ok(redis::cmd("PING").query::<String>(c)?);
            let t0 = std::time::Instant::now();
            kept.read_at(&url, "a probe", t0, ping).expect("the old password reads");
            let _: () = redis::cmd("CONFIG").arg("SET").arg("requirepass").arg("new-pass").query(&mut admin).unwrap();
            let young = t0 + ROTATED_PASSWORD_LIFETIME - Duration::from_secs(1);
            kept.read_at(&url, "a probe", young, ping).expect("a younger kept connection still reads");
            let refused = kept.read_at(&url, "a probe", t0 + ROTATED_PASSWORD_LIFETIME, ping);
            assert!(refused.is_err(), "the rotated password still worked past its lifetime");
            assert!(!kept.is_kept());
        }

        /// Why: #3432.
        #[test]
        #[serial]
        fn a_reopened_connection_counts_its_age_from_the_reopening() {
            if !redis_server_available() {
                eprintln!("skipping: redis-server not on PATH");
                return;
            }
            use crate::hub_conn::{KeptHubConnection, ROTATED_PASSWORD_LIFETIME};
            let (redis, mut conn) = seeded_hub();
            let kept = KeptHubConnection::new();
            let ping = |c: &mut redis::Connection| anyhow::Ok(redis::cmd("PING").query::<String>(c)?);
            let t0 = std::time::Instant::now();
            kept.read_at(&redis.url, "a probe", t0, ping).unwrap();
            let _: u64 = redis::cmd("CLIENT").arg("KILL").arg("TYPE").arg("normal").arg("SKIPME").arg("yes").query(&mut conn).unwrap();
            let reopened = t0 + ROTATED_PASSWORD_LIFETIME - Duration::from_secs(1);
            kept.read_at(&redis.url, "a probe", reopened, ping).unwrap();
            let connects0 = hub_stat(&mut conn, "total_connections_received");
            kept.read_at(&redis.url, "a probe", t0 + ROTATED_PASSWORD_LIFETIME + Duration::from_secs(1), ping).unwrap();
            assert_eq!(hub_stat(&mut conn, "total_connections_received") - connects0, 0, "the reopened connection was aged from the first open");
        }

        /// Why: #3432.
        #[test]
        #[serial]
        fn a_hub_turned_off_closes_the_kept_connections() {
            if !redis_server_available() {
                eprintln!("skipping: redis-server not on PATH");
                return;
            }
            let (redis, mut conn) = seeded_hub();
            let url = darkmux_flow::RawRedisUrl::new(redis.url.clone());
            let caches = crate::fleet_window::FleetCaches::default();
            let clients = |conn: &mut redis::Connection| hub_stat(conn, "connected_clients");
            let before = clients(&mut conn);
            refresh_hub_view(&url, &caches, std::time::SystemTime::now());
            assert_eq!(clients(&mut conn), before + 2, "presence and the window each keep one");
            assert!(crate::hub_conn::url_or_forget(None, &crate::hub_conn::PRESENCE_READS).is_none());
            let off = crate::fleet_window::read_fleet_cached(&caches, FleetScope::WithSamples, std::time::SystemTime::now(), || None);
            assert!(matches!(off.state, source_state::SourceState::Off));
            assert!(!crate::hub_conn::PRESENCE_READS.is_kept() && !caches.keeps_a_connection());
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while clients(&mut conn) != before && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(clients(&mut conn), before, "the hub still holds the daemon's connections");
        }

        /// Why: #3432.
        #[test]
        #[serial]
        fn a_shared_presence_read_is_this_hubs_and_a_fresh_one_reads_anew() {
            if !redis_server_available() {
                eprintln!("skipping: redis-server not on PATH");
                return;
            }
            use super::super::{session_beats, PresenceRead};
            let (a, b) = (spawn_redis(), spawn_redis());
            let beat = |url: &str, sid: &str| {
                let mut conn = redis::Client::open(url).unwrap().get_connection().unwrap();
                let json = serde_json::json!({ "session_id": sid, "display_name": "laptop", "beat_ts_ms": darkmux_flow::presence::now_ms() });
                let _: () = redis::cmd("SET").arg(darkmux_flow::session_presence::session_key(sid)).arg(json.to_string()).arg("EX").arg(60).query(&mut conn).unwrap();
            };
            let ids = |r: (Vec<darkmux_flow::session_presence::SessionBeat>, _)| {
                let mut v: Vec<String> = r.0.into_iter().map(|b| b.session_id).collect();
                v.sort();
                v
            };
            let url = |s: &str| darkmux_flow::RawRedisUrl::new(s.to_string());
            beat(&a.url, "S-a");
            beat(&b.url, "S-b");
            assert_eq!(ids(session_beats(&url(&a.url), PresenceRead::QUIET)), ["S-a"]);
            assert_eq!(ids(session_beats(&url(&b.url), PresenceRead::QUIET)), ["S-b"], "another hub is another read");
            beat(&b.url, "S-b2");
            assert_eq!(ids(session_beats(&url(&b.url), PresenceRead::QUIET)), ["S-b"], "inside the TTL: the shared read");
            assert_eq!(ids(session_beats(&url(&b.url), PresenceRead::FRESH)), ["S-b", "S-b2"], "a fresh read sees the new beat");
        }

        /// Why: #3432.
        #[test]
        #[serial]
        fn a_failed_presence_read_is_kept_for_the_ttl() {
            use super::super::{machine_beats, PresenceRead};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let accepts = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
            let counted = accepts.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    counted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    drop(stream);
                }
            });
            let url = darkmux_flow::RawRedisUrl::new(format!("redis://127.0.0.1:{port}"));
            let first = machine_beats(&url, PresenceRead::QUIET);
            let second = machine_beats(&url, PresenceRead::QUIET);
            assert!(matches!(first.1, crate::source_state::SourceState::Unavailable { .. }));
            assert_eq!(first.1, second.1);
            assert_eq!(accepts.load(std::sync::atomic::Ordering::Relaxed), 1, "one attempt for both reads");
        }

        // Own cache and clock; parses counted with `STREAM_ENTRY_PARSES`, nothing timed. Why: #3217.
        mod fleet_window_reads {
            use super::*;
            use std::time::{Duration, SystemTime};
            use crate::fleet_fixture;

            fn now_secs() -> u64 {
                SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs()
            }

            fn parses() -> u64 {
                crate::fleet_window::STREAM_ENTRY_PARSES.load(std::sync::atomic::Ordering::Relaxed)
            }

            fn conn(url: &str) -> redis::Connection {
                redis::Client::open(url).expect("client").get_connection().expect("conn")
            }

            fn xadd_all(url: &str, stream: &str, records: &[serde_json::Value]) {
                let mut pipe = redis::pipe();
                for r in records {
                    pipe.cmd("XADD").arg(stream).arg("*").arg("schema").arg("1.8.0").arg("record").arg(r.to_string()).ignore();
                }
                let () = pipe.query(&mut conn(url)).expect("XADD pipeline");
            }

            fn xadd_with_id(url: &str, stream: &str, id: &str, record: &serde_json::Value) {
                let _: String = redis::cmd("XADD")
                    .arg(stream)
                    .arg(id)
                    .arg("record")
                    .arg(record.to_string())
                    .query(&mut conn(url))
                    .expect("XADD with id");
            }

            fn values(read: &FleetRead) -> Vec<serde_json::Value> {
                read.records.iter().map(|r| r.full()).collect()
            }

            fn fresh(url: &str, scope: FleetScope) -> Vec<serde_json::Value> {
                super::super::read_flow_records_from_redis(url, None, scope).expect("fresh read").records
            }

            fn read_at(caches: &FleetCaches, url: &str, scope: FleetScope, at: SystemTime) -> FleetRead {
                let url = url.to_string();
                read_fleet_cached(caches, scope, at, move || Some(darkmux_flow::RawRedisUrl::new(url)))
            }

            #[test]
            #[serial]
            fn a_repeated_read_does_not_parse_entries_it_already_holds() {
                if !redis_server_available() {
                    eprintln!("skipping: redis-server not on PATH");
                    return;
                }
                let redis = spawn_redis();
                xadd_all(&redis.url, WORK_STREAM, &fleet_fixture::realistic_records(50, now_secs()));
                let caches = FleetCaches::default();
                let t0 = SystemTime::now();
                let first = read_at(&caches, &redis.url, FleetScope::Work, t0);
                assert_eq!(first.records.len(), 50);
                xadd_all(&redis.url, WORK_STREAM, &fleet_fixture::realistic_records(1, now_secs()));
                let before = parses();
                let within = read_at(&caches, &redis.url, FleetScope::Work, t0 + Duration::from_millis(500));
                assert_eq!(values(&within), values(&first), "a read inside the cache window went to the hub");
                let after = read_at(&caches, &redis.url, FleetScope::Work, t0 + Duration::from_secs(10));
                assert_eq!(parses() - before, 1, "a repeated read re-parsed entries it already held");
                assert_eq!(values(&after), fresh(&redis.url, FleetScope::Work));
                assert_eq!(after.state, source_state::SourceState::Ok);
            }

            #[test]
            #[serial]
            fn new_entries_are_read_and_only_they_are_parsed() {
                if !redis_server_available() {
                    eprintln!("skipping: redis-server not on PATH");
                    return;
                }
                let redis = spawn_redis();
                let records = fleet_fixture::realistic_records(53, now_secs());
                xadd_all(&redis.url, WORK_STREAM, &records[..50]);
                let caches = FleetCaches::default();
                let t0 = SystemTime::now();
                read_at(&caches, &redis.url, FleetScope::Work, t0);
                xadd_all(&redis.url, WORK_STREAM, &records[50..]);
                let before = parses();
                let next = read_at(&caches, &redis.url, FleetScope::Work, t0 + Duration::from_secs(10));
                assert_eq!(parses() - before, 3, "only the three new entries are parsed");
                assert_eq!(next.records.len(), 53);
                assert_eq!(values(&next), fresh(&redis.url, FleetScope::Work));
            }

            /// Why: #3431.
            #[test]
            #[serial]
            fn a_day_from_the_window_equals_a_fresh_day_read_of_the_hub() {
                if !redis_server_available() {
                    eprintln!("skipping: redis-server not on PATH");
                    return;
                }
                let redis = spawn_redis();
                // 2026-10-28T00:05:00Z: forty records 15s apart span 23:55 to 00:05.
                let base = 1_793_145_900;
                let work = fleet_fixture::realistic_records(40, base);
                let sample = |i: u64| serde_json::json!({ "ts": fleet_fixture::iso(base - 600 + i * 60), "action": "machine.telemetry", "machine_uid": "UID-STUDIO", "payload": { "cpu_pct": i } });
                // Hub ids at each record's own time, so the fixture decides the cut, not the clock.
                let id_of = |r: &serde_json::Value, seq: usize| {
                    let ts = r["ts"].as_str().unwrap();
                    let secs = darkmux_flow::parse_ts_utc(ts).unwrap();
                    format!("{}-{seq}", secs * 1000)
                };
                // A stream id only grows, so an earlier-stamped record takes the previous millisecond.
                let mut last_ms = 0u64;
                for (i, r) in work.iter().enumerate() {
                    let ms: u64 = id_of(r, 0).trim_end_matches("-0").parse().unwrap();
                    last_ms = last_ms.max(ms);
                    xadd_with_id(&redis.url, WORK_STREAM, &format!("{last_ms}-{i}"), r);
                }
                for i in 0..10 {
                    let s = sample(i);
                    xadd_with_id(&redis.url, TELEMETRY_STREAM, &id_of(&s, 0), &s);
                }
                let caches = FleetCaches::default();
                let t0 = SystemTime::now();
                let both = read_at(&caches, &redis.url, FleetScope::WithSamples, t0);
                let work_only = read_at(&caches, &redis.url, FleetScope::Work, t0);
                for maxlen in ["0", "5"] {
                    unsafe { std::env::set_var("DARKMUX_REDIS_MAXLEN", maxlen) };
                    for date in ["2026-10-27", "2026-10-28", "2026-10-29"] {
                        let want = super::super::read_flow_records_from_redis(&redis.url, Some(date), FleetScope::WithSamples)
                            .expect("fresh day read");
                        let got = super::super::fleet_day_records(date, &both.records, &work_only.records);
                        assert_eq!(got.records, want.records, "{date}, maxlen {maxlen}");
                        assert_eq!(got.cut, want.cut, "{date}, maxlen {maxlen}");
                    }
                }
                unsafe { std::env::remove_var("DARKMUX_REDIS_MAXLEN") };
                unsafe { std::env::set_var("DARKMUX_REDIS_MAXLEN", "5") };
                let cut = |date| super::super::fleet_day_records(date, &both.records, &work_only.records).cut;
                assert_eq!((cut("2026-10-27"), cut("2026-10-28")), (true, false));
                unsafe { std::env::remove_var("DARKMUX_REDIS_MAXLEN") };
                let day = super::super::fleet_day_records("2026-10-28", &both.records, &work_only.records);
                assert!(day.records.iter().any(|r| r["action"] == "machine.telemetry"), "the day's samples are in it");
                assert!(day.records.len() < 50, "the other day's records are not");
            }

            /// Why: #3431.
            #[tokio::test]
            #[serial]
            async fn a_repeated_day_request_does_not_read_the_hubs_window_again() {
                if !redis_server_available() {
                    eprintln!("skipping: redis-server not on PATH");
                    return;
                }
                let redis = spawn_redis();
                let now = now_secs();
                xadd_all(&redis.url, WORK_STREAM, &fleet_fixture::realistic_records(20, now));
                let xrevranges = || -> u64 {
                    let info: String = redis::cmd("INFO").arg("commandstats").query(&mut conn(&redis.url)).unwrap();
                    info.lines()
                        .find_map(|l| l.strip_prefix("cmdstat_xrevrange:calls="))
                        .and_then(|rest| rest.split(',').next())
                        .and_then(|n| n.parse().ok())
                        .unwrap_or(0)
                };
                let date = &fleet_fixture::iso(now)[..10];
                unsafe { std::env::set_var("DARKMUX_REDIS_URL", &redis.url) };
                let tmp = TempDir::new().unwrap();
                let get = || async {
                    let response = build_router_local(tmp.path().to_path_buf())
                        .oneshot(Request::builder().uri(format!("/flow/{date}")).body(Body::empty()).unwrap())
                        .await
                        .unwrap();
                    let bytes = to_bytes(response.into_body(), 16 * 1024 * 1024).await.unwrap();
                    serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
                };
                let first = get().await;
                let before = xrevranges();
                let second = get().await;
                let after = xrevranges();
                unsafe { std::env::remove_var("DARKMUX_REDIS_URL") };
                assert_eq!(after - before, 0, "the second request asked the hub for its whole window");
                assert_eq!(first["meta"]["coverage"], second["meta"]["coverage"]);
                assert_eq!(first["records"], second["records"]);
                assert!(first["count"].as_u64().is_some_and(|n| n > 0), "{first}");
            }

            /// Why: #3431.
            #[test]
            fn a_day_reads_the_hub_directly_only_when_the_window_has_nothing() {
                use crate::source_state::SourceState;
                let day = |records: Vec<serde_json::Value>| super::super::SourceRead { records, cut: false };
                let window = |state: SourceState| move |_: FleetScope| FleetRead { records: FleetRecords::default(), state: state.clone() };
                let hub_record = serde_json::json!({ "ts": "2026-10-28T00:00:01Z", "action": "dispatch.start" });

                let unavailable = SourceState::Unavailable { detail: "x" };
                let (got, state) = super::super::hub_day("2026-10-28", window(unavailable.clone()), || Ok(day(vec![hub_record.clone()])));
                assert_eq!(got.map(|d| d.records), Some(vec![hub_record.clone()]), "the direct read's records");
                assert_eq!(state, SourceState::Ok);

                let (got, state) = super::super::hub_day("2026-10-28", window(unavailable.clone()), || Err(anyhow::anyhow!("down")));
                assert!(got.is_none());
                assert_eq!(state, unavailable, "both failed: local only, unavailable");

                for state in [SourceState::Ok, SourceState::Stale { age_ms: 5, detail: "x" }] {
                    let (got, served) = super::super::hub_day("2026-10-28", window(state.clone()), || panic!("read the hub with a window to serve"));
                    assert!(got.is_some());
                    assert_eq!(served, state);
                }
                let (got, state) = super::super::hub_day("2026-10-28", window(SourceState::Off), || panic!("read the hub with none configured"));
                assert!(got.is_none());
                assert_eq!(state, SourceState::Off);
            }

            #[test]
            #[serial]
            fn a_samples_read_is_incremental_on_both_streams() {
                if !redis_server_available() {
                    eprintln!("skipping: redis-server not on PATH");
                    return;
                }
                let redis = spawn_redis();
                let work = fleet_fixture::realistic_records(20, now_secs());
                let sample = |i: usize| serde_json::json!({ "ts": fleet_fixture::iso(now_secs() - 5), "action": "machine.telemetry", "machine_uid": "UID-STUDIO", "payload": { "cpu_pct": i } });
                xadd_all(&redis.url, WORK_STREAM, &work[..10]);
                xadd_all(&redis.url, TELEMETRY_STREAM, &(0..10).map(sample).collect::<Vec<_>>());
                let caches = FleetCaches::default();
                let t0 = SystemTime::now();
                read_at(&caches, &redis.url, FleetScope::WithSamples, t0);
                xadd_all(&redis.url, TELEMETRY_STREAM, &[sample(10), sample(11)]);
                xadd_all(&redis.url, WORK_STREAM, &work[10..]);
                let before = parses();
                let next = read_at(&caches, &redis.url, FleetScope::WithSamples, t0 + Duration::from_secs(10));
                assert_eq!(parses() - before, 12, "two new samples and ten new work records");
                assert_eq!(values(&next), fresh(&redis.url, FleetScope::WithSamples));
                let before = parses();
                let work_only = read_at(&caches, &redis.url, FleetScope::Work, t0 + Duration::from_secs(10));
                assert_eq!(parses() - before, 0);
                assert_eq!(values(&work_only), fresh(&redis.url, FleetScope::Work));
            }

            #[test]
            #[serial]
            fn entries_trimmed_off_the_stream_leave_the_window() {
                if !redis_server_available() {
                    eprintln!("skipping: redis-server not on PATH");
                    return;
                }
                let redis = spawn_redis();
                let records = fleet_fixture::realistic_records(42, now_secs());
                xadd_all(&redis.url, WORK_STREAM, &records[..40]);
                let caches = FleetCaches::default();
                let t0 = SystemTime::now();
                read_at(&caches, &redis.url, FleetScope::Work, t0);
                let _: u64 = redis::cmd("XTRIM").arg(WORK_STREAM).arg("MAXLEN").arg(15).query(&mut conn(&redis.url)).unwrap();
                xadd_all(&redis.url, WORK_STREAM, &records[40..]);
                let next = read_at(&caches, &redis.url, FleetScope::Work, t0 + Duration::from_secs(10));
                assert_eq!(next.records.len(), 17);
                assert_eq!(values(&next), fresh(&redis.url, FleetScope::Work));
            }

            #[test]
            #[serial]
            fn a_stream_that_lost_the_last_entry_read_is_read_afresh() {
                if !redis_server_available() {
                    eprintln!("skipping: redis-server not on PATH");
                    return;
                }
                let redis = spawn_redis();
                let records = fleet_fixture::realistic_records(60, now_secs());
                let caches = FleetCaches::default();
                let mut at = SystemTime::now();
                let mut step = |caches: &FleetCaches| {
                    at += Duration::from_secs(10);
                    read_at(caches, &redis.url, FleetScope::Work, at)
                };
                xadd_all(&redis.url, WORK_STREAM, &records[..20]);
                step(&caches);

                let _: u64 = redis::cmd("DEL").arg(WORK_STREAM).query(&mut conn(&redis.url)).unwrap();
                xadd_all(&redis.url, WORK_STREAM, &records[20..25]);
                let next = step(&caches);
                assert_eq!(values(&next), fresh(&redis.url, FleetScope::Work), "after a delete and rewrite");
                assert_eq!(next.records.len(), 5);

                let _: u64 = redis::cmd("DEL").arg(WORK_STREAM).query(&mut conn(&redis.url)).unwrap();
                for (i, r) in records[25..28].iter().enumerate() {
                    xadd_with_id(&redis.url, WORK_STREAM, &format!("1-{}", i + 1), r);
                }
                let next = step(&caches);
                assert_eq!(values(&next), fresh(&redis.url, FleetScope::Work), "after ids went backwards");
                assert_eq!(next.records.len(), 3);

                xadd_all(&redis.url, WORK_STREAM, &records[28..30]);
                step(&caches);
                let _: u64 = redis::cmd("XTRIM").arg(WORK_STREAM).arg("MAXLEN").arg(0).query(&mut conn(&redis.url)).unwrap();
                xadd_all(&redis.url, WORK_STREAM, &records[30..34]);
                let next = step(&caches);
                assert_eq!(values(&next), fresh(&redis.url, FleetScope::Work), "after a trim past the cursor");
                assert_eq!(next.records.len(), 4);

                let _: u64 = redis::cmd("DEL").arg(WORK_STREAM).query(&mut conn(&redis.url)).unwrap();
                assert!(step(&caches).records.is_empty(), "an emptied stream serves nothing");
            }

            #[test]
            #[serial]
            fn a_window_read_from_another_hub_starts_over() {
                if !redis_server_available() {
                    eprintln!("skipping: redis-server not on PATH");
                    return;
                }
                let (a, b) = (spawn_redis(), spawn_redis());
                let records = fleet_fixture::realistic_records(6, now_secs());
                for (i, r) in records[..3].iter().enumerate() {
                    xadd_with_id(&a.url, WORK_STREAM, &format!("5-{i}"), r);
                }
                for (i, r) in records[3..].iter().enumerate() {
                    xadd_with_id(&b.url, WORK_STREAM, &format!("5-{}", i + 2), r);
                }
                let caches = FleetCaches::default();
                let t0 = SystemTime::now();
                read_at(&caches, &a.url, FleetScope::Work, t0);
                let next = read_at(&caches, &b.url, FleetScope::Work, t0 + Duration::from_secs(10));
                assert_eq!(values(&next), fresh(&b.url, FleetScope::Work));
            }

            /// Why: #3217.
            #[test]
            #[serial]
            fn a_url_with_credentials_and_a_database_still_connects() {
                if !redis_server_available() {
                    eprintln!("skipping: redis-server not on PATH");
                    return;
                }
                let redis = spawn_redis();
                let mut admin = conn(&redis.url);
                let _: () = redis::cmd("SELECT").arg(2).query(&mut admin).unwrap();
                let _: () = redis::cmd("SET").arg("which-db").arg("two").query(&mut admin).unwrap();
                let _: () = redis::cmd("CONFIG").arg("SET").arg("requirepass").arg("s3cret").query(&mut admin).unwrap();
                let hostport = redis.url.trim_start_matches("redis://").to_string();
                for userinfo in [":s3cret@", "default:s3cret@"] {
                    let url = format!("redis://{userinfo}{hostport}/2");
                    let mut c = super::super::bounded_redis_connection(&url, "a probe").unwrap_or_else(|e| panic!("{userinfo}: {e:#}"));
                    let got: String = redis::cmd("GET").arg("which-db").query(&mut c).unwrap();
                    assert_eq!(got, "two", "{userinfo} reached database 2");
                }
                assert!(super::super::bounded_redis_connection(&format!("redis://:wrong@{hostport}/2"), "a probe").is_err());
                assert!(super::super::bounded_redis_connection(&format!("redis://{hostport}"), "a probe")
                    .and_then(|mut c| Ok(redis::cmd("GET").arg("which-db").query::<Option<String>>(&mut c)?))
                    .is_err(), "no password, no read");
            }

            #[test]
            #[serial]
            fn an_unreachable_hub_serves_the_last_window_as_stale() {
                if !redis_server_available() {
                    eprintln!("skipping: redis-server not on PATH");
                    return;
                }
                let redis = spawn_redis();
                let url = redis.url.clone();
                xadd_all(&url, WORK_STREAM, &fleet_fixture::realistic_records(10, now_secs()));
                let caches = FleetCaches::default();
                let t0 = SystemTime::now();
                let first = read_at(&caches, &url, FleetScope::Work, t0);
                drop(redis);
                let later = read_at(&caches, &url, FleetScope::Work, t0 + Duration::from_secs(10));
                assert_eq!(later.state, source_state::SourceState::Stale { age_ms: 10_000, detail: FLEET_READ_ERROR_DETAIL });
                assert_eq!(values(&later), values(&first));
                let samples = read_at(&caches, &url, FleetScope::WithSamples, t0 + Duration::from_secs(10));
                assert_eq!(samples.state, source_state::SourceState::Unavailable { detail: FLEET_READ_ERROR_DETAIL });
                assert!(samples.records.is_empty());
            }

            #[test]
            #[serial]
            fn runs_from_the_compact_window_equal_runs_from_a_full_read() {
                if !redis_server_available() {
                    eprintln!("skipping: redis-server not on PATH");
                    return;
                }
                let _isolated = darkmux_types::test_isolation::IsolatedState::new();
                let redis = spawn_redis();
                let records = fleet_fixture::realistic_records(1_200, now_secs());
                xadd_all(&redis.url, WORK_STREAM, &records[..1_000]);
                let caches = FleetCaches::default();
                let t0 = SystemTime::now();
                read_at(&caches, &redis.url, FleetScope::Work, t0);
                xadd_all(&redis.url, WORK_STREAM, &records[1_000..]);
                let window = read_at(&caches, &redis.url, FleetScope::Work, t0 + Duration::from_secs(10));
                let full = fresh(&redis.url, FleetScope::Work);
                let flows = tempfile::tempdir().unwrap();
                let a = runs::build_runs_with_usage(flows.path(), None, &window.records, None);
                let b = runs::build_runs_with_usage(flows.path(), None, &full[..], None);
                assert!(a.runs.len() >= 10, "the fixture must build real rows: {}", a.runs.len());
                // `build_runs` folds through hash maps, so row order is not compared.
                let sorted = |runs: &[runs::Run]| {
                    let mut rows: Vec<serde_json::Value> = runs.iter().map(|r| serde_json::to_value(r).unwrap()).collect();
                    rows.sort_by_key(|r| r["id"].to_string());
                    rows
                };
                assert_eq!(sorted(&a.runs), sorted(&b.runs));
                assert_eq!(serde_json::to_value(&a.usage).unwrap(), serde_json::to_value(&b.usage).unwrap());
                let missions_a = serde_json::to_value(super::super::scan_flow_missions(flows.path(), &window.records)).unwrap();
                let missions_b = serde_json::to_value(super::super::scan_flow_missions(flows.path(), &full[..])).unwrap();
                assert_eq!(missions_a, missions_b);
            }
        }
    }


    #[test]
    fn path_is_within_accepts_path_under_base() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("sub")).unwrap();
        assert!(path_is_within(
            &tmp.path().join("sub"),
            tmp.path(),
        ));
    }

    #[test]
    fn path_is_within_rejects_path_outside_base() {
        let tmp = TempDir::new().unwrap();
        assert!(
            !path_is_within(
                StdPath::new("/tmp"),
                tmp.path(),
            )
        );
    }

    #[test]
    fn path_is_within_rejects_missing_worktree() {
        let tmp = TempDir::new().unwrap();
        assert!(
            !path_is_within(
                &tmp.path().join("does_not_exist"),
                tmp.path(),
            )
        );
    }

    // Synthetic fixtures shaped like the real types; nothing from any private corpus. Why: #1247.

    fn write_synthetic_funnel_run(dir: &StdPath, case_id: &str, crew: &str) {
        fs::create_dir_all(dir).unwrap();
        let funnels = serde_json::json!([{
            "case_id": case_id,
            "crew": crew,
            "mode": "sequential",
            "members": [],
            "steps": [],
            "bundles": 5,
            "raw_flags": 8,
            "deduped_flags": 6,
            "flags": [],
            "judged": [],
            "confirmed": 2,
            "needs_check": 1,
            "archived": 3,
            "fingerprint": {},
            "staffing": {
                "probes": [
                    {"name": "demo-probe", "model": "darkmux:demo-probe-model", "k": 1, "n_ctx": 32768, "max_tokens": 3000}
                ],
                "judge": {"name": "demo-judge", "model": "darkmux:demo-judge-model", "k": 3, "n_ctx": 65536, "max_tokens": 20000, "role_id": "judge", "unmanaged": true, "endpoint": "provider.example", "passes": 2}
            }
        }]);
        fs::write(dir.join("funnels.json"), serde_json::to_vec_pretty(&funnels).unwrap()).unwrap();

        // Why: #1434.
        let events = format!(
            "{}\n{}\n",
            serde_json::json!({
                "ts": "2026-01-01T00:00:00Z", "level": "info", "category": "work",
                "tier": "local", "stage": "dispatch", "action": "step.result",
                "handle": "bundle", "session_id": case_id, "source": "review",
                "payload": {"step_id": "bundle", "kind": "review.bundle", "items_out": 5}
            }),
            serde_json::json!({
                "ts": "2026-01-01T00:05:00Z", "level": "info", "category": "work",
                "tier": "local", "stage": "dispatch", "action": "step.result",
                "handle": "judge", "session_id": case_id, "source": "review",
                "payload": {"step_id": "judge", "kind": "dispatch.map", "items_in": 6, "items_out": 6}
            }),
        );
        fs::write(dir.join("funnel-events.jsonl"), events).unwrap();

        let scores = serde_json::json!({
            "schema_version": "1.0.0",
            "provenance": {
                "run_id": format!("demo-run-{case_id}"),
                "ts": "2026-01-01T00:05:00Z",
                "machine": {"machine_id": "test-machine"},
                "profile": "demo-profile",
                "loaded_drift": false
            },
            "rows": [],
            "crew": crew,
            "exec_mode": "sequential",
            "mode": "funnel",
            "k": "(one per probe role)"
        });
        fs::write(dir.join("scores.json"), serde_json::to_vec_pretty(&scores).unwrap()).unwrap();
    }

    /// Why: #1434.
    fn write_synthetic_live_run(dir: &StdPath, case_id: &str, _crew: &str) {
        fs::create_dir_all(dir).unwrap();
        let record = serde_json::json!({
            "ts": "2026-01-01T00:00:00Z", "level": "info", "category": "work",
            "tier": "local", "stage": "dispatch", "action": "step.result",
            "handle": "bundle", "session_id": case_id, "source": "review",
            "payload": {"step_id": "bundle", "kind": "review.bundle", "items_out": 12}
        });
        fs::write(dir.join("funnel-events.jsonl"), format!("{record}\n")).unwrap();
    }

    #[test]
    fn resolve_lab_run_dir_accepts_valid_relative_subdir() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join("case-a/run1")).unwrap();
        let resolved = resolve_lab_run_dir(tmp.path(), "case-a/run1");
        assert_eq!(resolved, Some(tmp.path().join("case-a/run1")));
    }

    #[test]
    fn resolve_lab_run_dir_rejects_absolute_path() {
        let tmp = TempDir::new().unwrap();
        assert_eq!(resolve_lab_run_dir(tmp.path(), "/etc/passwd"), None);
    }

    #[test]
    fn resolve_lab_run_dir_rejects_parent_dir_traversal() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join("case-a")).unwrap();
        assert_eq!(resolve_lab_run_dir(tmp.path(), "case-a/../../etc"), None);
        assert_eq!(resolve_lab_run_dir(tmp.path(), "../outside"), None);
    }

    #[test]
    fn resolve_lab_run_dir_empty_resolves_to_lab_dir_itself() {
        // Why: #1247.
        let tmp = TempDir::new().unwrap();
        assert_eq!(resolve_lab_run_dir(tmp.path(), ""), Some(tmp.path().to_path_buf()));
    }

    #[test]
    fn resolve_lab_run_dir_rejects_nonexistent_subdir() {
        let tmp = TempDir::new().unwrap();
        assert_eq!(resolve_lab_run_dir(tmp.path(), "does-not-exist"), None);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_lab_run_dir_rejects_symlink_escape() {
        // Only canonicalizing catches a symlink out; the string-shape checks cannot.
        let lab = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        fs::create_dir_all(outside.path().join("secret")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret"), lab.path().join("escape")).unwrap();
        assert_eq!(resolve_lab_run_dir(lab.path(), "escape"), None);
    }

    #[test]
    fn scan_lab_runs_finds_a_finished_run_and_computes_headline_counts() {
        let tmp = TempDir::new().unwrap();
        write_synthetic_funnel_run(&tmp.path().join("case-a/run1"), "demo-case-a", "demo-crew");
        let runs = scan_lab_runs(tmp.path());
        assert_eq!(runs.len(), 1, "expected exactly one run cluster: {runs:?}");
        let r = &runs[0];
        assert_eq!(r.dir, "case-a/run1");
        assert_eq!(r.case_ids, vec!["demo-case-a".to_string()]);
        assert_eq!(r.crew.as_deref(), Some("demo-crew"));
        assert_eq!(r.exec_mode.as_deref(), Some("sequential"));
        assert_eq!(r.bundles, 5);
        assert_eq!(r.raw_flags, 8);
        assert_eq!(r.deduped_flags, 6);
        assert_eq!(r.confirmed, 2);
        assert_eq!(r.needs_check, 1);
        assert_eq!(r.archived, 3);
        assert!(!r.degenerate);
        assert!(r.finished, "scores.json present => finished");
        assert!(r.has_reviews);
        assert!(r.has_events);
        let staffing = r.staffing.as_ref().expect("staffing snapshot present");
        assert_eq!(staffing.probes.len(), 1);
        assert_eq!(staffing.probes[0].model, "darkmux:demo-probe-model");
        assert_eq!(staffing.judge.as_ref().unwrap().model, "darkmux:demo-judge-model");
    }

    /// Why: #1434.
    #[test]
    fn scan_lab_runs_discovers_a_live_events_only_run_without_headline_meta() {
        let tmp = TempDir::new().unwrap();
        write_synthetic_live_run(&tmp.path().join("case-b/gate-1"), "demo-case-b", "demo-gate-crew");
        let runs = scan_lab_runs(tmp.path());
        assert_eq!(runs.len(), 1);
        let r = &runs[0];
        assert_eq!(r.dir, "case-b/gate-1");
        assert!(r.case_ids.is_empty(), "no case has completed, so no case ids yet: {:?}", r.case_ids);
        assert!(r.crew.is_none(), "crew meta lands only once a case completes");
        assert!(r.exec_mode.is_none(), "exec_mode meta lands only once a case completes");
        assert!(!r.finished, "no scores.json yet => not finished");
        assert!(!r.has_reviews, "no case has completed yet");
        assert!(r.has_events);
        assert!(r.staffing.is_none(), "no envelope snapshot exists yet");
    }

    #[test]
    fn scan_lab_runs_does_not_descend_into_a_matched_runs_worktrees() {
        // `LAB_SCAN_SKIP_DIRS` keeps the scan out of a run's own worktrees, matched or not.
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("probe-27b-527");
        write_synthetic_funnel_run(&run_dir, "demo-case-c", "demo-crew");
        let decoy = run_dir.join("worktrees/demo-case-c/nested");
        fs::create_dir_all(&decoy).unwrap();
        fs::write(decoy.join("scores.json"), "{}").unwrap();

        let runs = scan_lab_runs(tmp.path());
        assert_eq!(runs.len(), 1, "the decoy under worktrees/ must not surface as a second run: {runs:?}");
        assert_eq!(runs[0].dir, "probe-27b-527");
    }

    /// Why: #1247.
    #[test]
    fn scan_lab_runs_a_stray_marker_at_lab_dir_root_does_not_hide_nested_runs() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("funnels.json"), "[]").unwrap();
        write_synthetic_funnel_run(&tmp.path().join("case-a/run1"), "demo-case-a", "demo-crew");
        write_synthetic_funnel_run(&tmp.path().join("case-b/run1"), "demo-case-b", "demo-crew");

        let runs = scan_lab_runs(tmp.path());
        let dirs: Vec<&str> = runs.iter().map(|r| r.dir.as_str()).collect();
        assert!(dirs.contains(&""), "the root's own stray marker still surfaces as a run: {dirs:?}");
        assert!(dirs.contains(&"case-a/run1"), "nested runs must survive a matching root: {dirs:?}");
        assert!(dirs.contains(&"case-b/run1"), "nested runs must survive a matching root: {dirs:?}");
        assert_eq!(runs.len(), 3, "{runs:?}");
    }

    #[test]
    fn scan_lab_runs_respects_max_depth() {
        let tmp = TempDir::new().unwrap();
        let deep = tmp
            .path()
            .join("a/b/c/d/e/f");
        write_synthetic_funnel_run(&deep, "too-deep", "demo-crew");
        let runs = scan_lab_runs(tmp.path());
        assert!(runs.is_empty(), "a run past the depth cap must not surface: {runs:?}");
    }

    #[test]
    fn scan_lab_runs_multiple_case_dirs_sorted_newest_first() {
        let tmp = TempDir::new().unwrap();
        write_synthetic_funnel_run(&tmp.path().join("older/run1"), "case-older", "crew-x");
        // A newer mtime without racing timestamp resolution.
        std::thread::sleep(std::time::Duration::from_millis(20));
        write_synthetic_funnel_run(&tmp.path().join("newer/run1"), "case-newer", "crew-x");

        let runs = scan_lab_runs(tmp.path());
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].dir, "newer/run1", "newest run sorts first: {runs:?}");
        assert_eq!(runs[1].dir, "older/run1");
    }

    /// Why: #1982.
    fn write_lab_run_with_manifest_bytes(dir: &StdPath, run_id: &str, manifest: Option<&str>) {
        fs::create_dir_all(dir).unwrap();
        fs::write(
            dir.join(darkmux_lab::lab::lifecycle::LIFECYCLE_FILE),
            serde_json::to_string(&serde_json::json!({
                "schema_version": "1.0",
                "run_id": run_id,
                "kind": "lab",
                "workload": "demo-workload",
                "profile": "default",
                "started_at_ms": 1_700_000_000_000u64,
                "status": "running",
            }))
            .unwrap(),
        )
        .unwrap();
        if let Some(bytes) = manifest {
            fs::write(dir.join("manifest.json"), bytes).unwrap();
        }
    }

    /// The positive control: an extraction that always returned `None` would pass the three below. Why: #1982.
    #[test]
    fn scan_lab_runs_session_id_is_read_from_a_well_formed_manifest() {
        let tmp = TempDir::new().unwrap();
        write_lab_run_with_manifest_bytes(
            &tmp.path().join("run1"),
            "run1",
            Some(r#"{"schema_version":3,"run_id":"run1","session_id":"darkmux-coding-demo-1787676109556"}"#),
        );
        let runs = scan_lab_runs(tmp.path());
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert_eq!(
            runs[0].session_id.as_deref(),
            Some("darkmux-coding-demo-1787676109556"),
            "a well-formed manifest's session_id must be read back verbatim"
        );
    }

    /// Never falls back to the run id or any guessable string. Why: #1982, #2511.
    #[test]
    fn scan_lab_runs_session_id_is_none_when_the_manifest_has_not_been_written_yet() {
        let tmp = TempDir::new().unwrap();
        write_lab_run_with_manifest_bytes(&tmp.path().join("run1"), "run1", None);
        let runs = scan_lab_runs(tmp.path());
        assert_eq!(runs.len(), 1, "the run is still DISCOVERED via lifecycle.json: {runs:?}");
        assert_eq!(
            runs[0].session_id, None,
            "neither the manifest nor this fixture's lifecycle record carries a session_id — \
             never a fallback to the run id: {runs:?}"
        );
    }

    /// Why: #1982.
    #[test]
    fn scan_lab_runs_session_id_is_none_for_a_malformed_manifest() {
        let tmp = TempDir::new().unwrap();
        write_lab_run_with_manifest_bytes(
            &tmp.path().join("run1"),
            "run1",
            Some(r#"{"schema_version":3,"run_id":"run1","session_id":"darkmux-coding-de"#),
        );
        let runs = scan_lab_runs(tmp.path());
        assert_eq!(runs.len(), 1, "a malformed manifest must not hide the run: {runs:?}");
        assert_eq!(runs[0].session_id, None, "{runs:?}");
    }

    /// Why: #1982.
    #[test]
    fn scan_lab_runs_session_id_is_none_when_the_manifest_value_is_not_a_string() {
        let tmp = TempDir::new().unwrap();
        write_lab_run_with_manifest_bytes(
            &tmp.path().join("run1"),
            "run1",
            Some(r#"{"schema_version":3,"run_id":"run1","session_id":123}"#),
        );
        let runs = scan_lab_runs(tmp.path());
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert_eq!(runs[0].session_id, None, "{runs:?}");
    }

    /// Why: #2511.
    fn write_lab_run_with_lifecycle_session_id(
        dir: &StdPath,
        run_id: &str,
        lifecycle_session_id: Option<&str>,
        manifest: Option<&str>,
    ) {
        fs::create_dir_all(dir).unwrap();
        let mut lifecycle = serde_json::json!({
            "schema_version": "1.1",
            "run_id": run_id,
            "kind": "lab",
            "workload": "demo-workload",
            "profile": "default",
            "started_at_ms": 1_700_000_000_000u64,
            "status": "running",
        });
        if let Some(sid) = lifecycle_session_id {
            lifecycle["session_id"] = serde_json::Value::String(sid.to_string());
        }
        fs::write(
            dir.join(darkmux_lab::lab::lifecycle::LIFECYCLE_FILE),
            serde_json::to_string(&lifecycle).unwrap(),
        )
        .unwrap();
        if let Some(bytes) = manifest {
            fs::write(dir.join("manifest.json"), bytes).unwrap();
        }
    }

    /// Why: #2860.
    #[test]
    fn scan_lab_runs_reads_the_manifests_ok_into_run_ok() {
        for (manifest, want) in [
            (r#"{"session_id":"s","ok":false}"#, Some(false)),
            (r#"{"session_id":"s","ok":true}"#, Some(true)),
            (r#"{"session_id":"s"}"#, None),
        ] {
            let tmp = TempDir::new().unwrap();
            write_lab_run_with_lifecycle_session_id(&tmp.path().join("run1"), "run1", None, Some(manifest));
            let runs = scan_lab_runs(tmp.path());
            assert_eq!(runs.len(), 1, "{runs:?}");
            assert_eq!(runs[0].run_ok, want, "manifest {manifest}");
        }
    }

    #[test]
    fn scan_lab_runs_reads_the_manifests_escalation() {
        for (manifest, want) in [
            (r#"{"session_id":"s","ok":false,"escalation":"escalation_compaction_reread_loop"}"#, Some("escalation_compaction_reread_loop")),
            (r#"{"session_id":"s","ok":false}"#, None),
        ] {
            let tmp = TempDir::new().unwrap();
            write_lab_run_with_lifecycle_session_id(&tmp.path().join("run1"), "run1", None, Some(manifest));
            let runs = scan_lab_runs(tmp.path());
            assert_eq!(runs.len(), 1, "{runs:?}");
            assert_eq!(runs[0].escalation.as_deref(), want, "manifest {manifest}");
        }
    }

    /// Why: #2494.
    #[test]
    fn scan_lab_runs_reads_workload_and_verify_passed_from_the_manifest() {
        for (manifest, want_verify) in [
            (r#"{"workload":"quick-coding","ok":true,"verify":{"passed":false,"details":"x"}}"#, Some(false)),
            (r#"{"workload":"quick-coding","ok":true,"verify":{"passed":true,"details":"x"}}"#, Some(true)),
            (r#"{"workload":"quick-coding","ok":true,"verify":null}"#, None),
            (r#"{"workload":"quick-coding","ok":true}"#, None),
        ] {
            let tmp = TempDir::new().unwrap();
            write_lab_run_with_lifecycle_session_id(&tmp.path().join("run1"), "run1", None, Some(manifest));
            let runs = scan_lab_runs(tmp.path());
            assert_eq!(runs.len(), 1, "{runs:?}");
            assert_eq!(runs[0].verify_passed, want_verify, "manifest {manifest}");
            assert_eq!(runs[0].workload.as_deref(), Some("quick-coding"), "manifest {manifest}");
        }
    }

    /// Why: #2511.
    #[test]
    fn scan_lab_runs_session_id_is_read_from_lifecycle_before_the_manifest_exists() {
        let tmp = TempDir::new().unwrap();
        write_lab_run_with_lifecycle_session_id(
            &tmp.path().join("run1"),
            "run1",
            Some("darkmux-coding-demo-1787676109556"),
            None,
        );
        let runs = scan_lab_runs(tmp.path());
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert_eq!(
            runs[0].session_id.as_deref(),
            Some("darkmux-coding-demo-1787676109556"),
            "a live run's lifecycle-reported session id must surface before the run finishes"
        );
    }

    #[test]
    fn scan_lab_runs_session_id_is_none_when_lifecycle_never_minted_one() {
        let tmp = TempDir::new().unwrap();
        write_lab_run_with_lifecycle_session_id(&tmp.path().join("run1"), "run1", None, None);
        let runs = scan_lab_runs(tmp.path());
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert_eq!(
            runs[0].session_id, None,
            "no mint means nothing to claim — never a fallback to the run id: {runs:?}"
        );
    }

    /// Only `coding-task` and `prompt` populate both; not a general manifest-wins rule. Why: #2511.
    #[test]
    fn scan_lab_runs_session_id_prefers_manifest_over_lifecycle_when_both_exist() {
        let tmp = TempDir::new().unwrap();
        write_lab_run_with_lifecycle_session_id(
            &tmp.path().join("run1"),
            "run1",
            Some("darkmux-coding-demo-mid-run"),
            Some(r#"{"schema_version":3,"run_id":"run1","session_id":"darkmux-coding-demo-final"}"#),
        );
        let runs = scan_lab_runs(tmp.path());
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert_eq!(
            runs[0].session_id.as_deref(),
            Some("darkmux-coding-demo-final"),
            "the finished-run manifest is authoritative once it exists"
        );
    }

    #[test]
    fn tail_lab_events_backfills_from_zero_then_returns_only_new_lines() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        fs::write(dir.join("funnel-events.jsonl"), "{\"a\":1}\n{\"a\":2}\n").unwrap();

        let first = tail_lab_events(dir, 0);
        assert_eq!(first.lines.len(), 2);
        assert!(!first.finished);
        assert!(first.next_offset > 0);

        let stale = tail_lab_events(dir, first.next_offset);
        assert!(stale.lines.is_empty());
        assert_eq!(stale.next_offset, first.next_offset);

        use std::io::Write;
        let mut f = fs::OpenOptions::new().append(true).open(dir.join("funnel-events.jsonl")).unwrap();
        writeln!(f, "{{\"a\":3}}").unwrap();
        drop(f);

        let second = tail_lab_events(dir, first.next_offset);
        assert_eq!(second.lines.len(), 1, "only the newly-appended line: {second:?}");
        assert_eq!(second.lines[0]["a"], 3);
    }

    #[test]
    fn tail_lab_events_leaves_a_torn_trailing_line_for_the_next_poll() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        fs::write(dir.join("funnel-events.jsonl"), "{\"a\":1}\n{\"a\":2").unwrap();

        let resp = tail_lab_events(dir, 0);
        assert_eq!(resp.lines.len(), 1, "the torn line must not be parsed yet: {resp:?}");
        assert_eq!(resp.lines[0]["a"], 1);
        assert_eq!(resp.next_offset, "{\"a\":1}\n".len() as u64);
    }

    /// Why: #3752.
    #[test]
    fn tail_lab_events_passes_a_line_longer_than_one_read_and_waits_for_one_still_being_written() {
        let tmp = TempDir::new().unwrap();
        let events = tmp.path().join("funnel-events.jsonl");
        let long = format!("{{\"a\":\"{}\"}}", "x".repeat(MAX_LAB_EVENTS_READ_BYTES + 1024));
        fs::write(&events, &long).unwrap();
        assert_eq!(tail_lab_events(tmp.path(), 0).next_offset, 0, "a line with no end yet is not passed");

        fs::write(&events, format!("{long}\n{{\"a\":2}}\n")).unwrap();
        let passed = tail_lab_events(tmp.path(), 0);
        assert!(passed.lines.is_empty());
        assert_eq!(passed.next_offset, long.len() as u64 + 1, "the next line's first byte");
        assert_eq!(tail_lab_events(tmp.path(), passed.next_offset).lines[0]["a"], 2);
    }

    #[test]
    fn tail_lab_events_reports_finished_once_scores_json_exists() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        fs::write(dir.join("funnel-events.jsonl"), "{\"a\":1}\n").unwrap();
        assert!(!tail_lab_events(dir, 0).finished);
        fs::write(dir.join("scores.json"), "{}").unwrap();
        assert!(tail_lab_events(dir, 0).finished);
    }

    #[test]
    fn tail_lab_events_missing_file_returns_empty_not_error() {
        let tmp = TempDir::new().unwrap();
        let resp = tail_lab_events(tmp.path(), 0);
        assert!(resp.lines.is_empty());
        assert_eq!(resp.next_offset, 0);
        assert!(!resp.finished);
    }

    #[tokio::test]
    async fn lab_runs_handler_reports_unconfigured_when_no_lab_dir() {
        let flows = TempDir::new().unwrap();
        let app = build_router_full_local(flows.path().to_path_buf(), None);
        let response = app
            .oneshot(Request::builder().uri("/lab/runs").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["configured"], false);
        assert_eq!(json["runs"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn lab_runs_handler_lists_a_configured_runs_directory() {
        let flows = TempDir::new().unwrap();
        let lab = TempDir::new().unwrap();
        write_synthetic_funnel_run(&lab.path().join("case-a/run1"), "demo-case-a", "demo-crew");
        let app = build_router_full_local(
            flows.path().to_path_buf(),
            Some(lab.path().to_path_buf()),
        );
        let response = app
            .oneshot(Request::builder().uri("/lab/runs").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["configured"], true);
        let runs = json["runs"].as_array().unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0]["dir"], "case-a/run1");
        assert_eq!(runs[0]["crew"], "demo-crew");
    }

    #[tokio::test]
    async fn lab_runs_serves_the_staffing_view_and_has_reviews() {
        let flows = TempDir::new().unwrap();
        let lab = TempDir::new().unwrap();
        write_synthetic_funnel_run(&lab.path().join("case-a/run1"), "demo-case-a", "demo-crew");
        let app = build_router_full_local(flows.path().to_path_buf(), Some(lab.path().to_path_buf()));
        let response = app
            .oneshot(Request::builder().uri("/lab/runs").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let run = &json["runs"][0];
        let mut judge_keys: Vec<&str> =
            run["staffing"]["judge"].as_object().unwrap().keys().map(String::as_str).collect();
        judge_keys.sort_unstable();
        assert_eq!(judge_keys, ["k", "max_tokens", "model", "n_ctx", "name"], "{run}");
        assert_eq!(run["has_reviews"], true);
        assert!(run.get("has_funnels").is_none(), "the retired field name must not be served: {run}");
    }

    #[tokio::test]
    async fn lab_run_detail_handler_returns_reviews_and_scores() {
        let flows = TempDir::new().unwrap();
        let lab = TempDir::new().unwrap();
        write_synthetic_funnel_run(&lab.path().join("case-a/run1"), "demo-case-a", "demo-crew");
        let app = build_router_full_local(
            flows.path().to_path_buf(),
            Some(lab.path().to_path_buf()),
        );
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/lab/run/detail?dir=case-a%2Frun1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["dir"], "case-a/run1");
        let reviews = json["reviews"].as_array().unwrap();
        assert_eq!(reviews.len(), 1);
        assert_eq!(reviews[0]["case_id"], "demo-case-a");
        assert!(json["scores"].is_object(), "a readable scores.json is reported: {json}");
        assert!(json.get("funnels").is_none(), "the retired field name must not be served: {json}");
    }

    #[tokio::test]
    async fn lab_run_detail_handler_resolves_a_run_matched_at_lab_dir_root() {
        // Why: #1247.
        let flows = TempDir::new().unwrap();
        let lab = TempDir::new().unwrap();
        write_synthetic_funnel_run(lab.path(), "demo-case-root", "demo-crew");
        let app = build_router_full_local(
            flows.path().to_path_buf(),
            Some(lab.path().to_path_buf()),
        );
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/lab/run/detail?dir=")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["reviews"].as_array().unwrap()[0]["case_id"], "demo-case-root");
    }

    #[tokio::test]
    async fn lab_run_detail_handler_rejects_traversal_dir() {
        let flows = TempDir::new().unwrap();
        let lab = TempDir::new().unwrap();
        write_synthetic_funnel_run(&lab.path().join("case-a/run1"), "demo-case-a", "demo-crew");
        let app = build_router_full_local(
            flows.path().to_path_buf(),
            Some(lab.path().to_path_buf()),
        );
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/lab/run/detail?dir=..%2F..%2Fetc")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn lab_run_detail_handler_404s_when_not_configured() {
        let flows = TempDir::new().unwrap();
        let app = build_router_full_local(flows.path().to_path_buf(), None);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/lab/run/detail?dir=case-a%2Frun1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn lab_run_events_handler_backfills_then_deltas_across_two_polls() {
        let flows = TempDir::new().unwrap();
        let lab = TempDir::new().unwrap();
        let run_dir = lab.path().join("live/gate-1");
        write_synthetic_live_run(&run_dir, "demo-case-b", "demo-gate-crew");
        let app = build_router_full_local(
            flows.path().to_path_buf(),
            Some(lab.path().to_path_buf()),
        );

        let first = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/lab/run/events?dir=live%2Fgate-1&offset=0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let bytes = to_bytes(first.into_body(), 65536).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["lines"].as_array().unwrap().len(), 1);
        assert!(!json["finished"].as_bool().unwrap());
        let next_offset = json["next_offset"].as_u64().unwrap();
        assert!(next_offset > 0);

        use std::io::Write;
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(run_dir.join("funnel-events.jsonl"))
            .unwrap();
        writeln!(
            f,
            "{}",
            serde_json::json!({
                "ts": "2026-01-01T00:01:00Z", "level": "info", "category": "work",
                "tier": "local", "stage": "dispatch", "action": "step.result",
                "handle": "dedup", "session_id": "demo-case-b", "source": "review",
                "payload": {"step_id": "dedup", "kind": "review.dedup", "items_in": 1, "items_out": 12, "wall_ms": 0}
            })
        )
        .unwrap();
        drop(f);

        let second = app
            .oneshot(
                Request::builder()
                    .uri(format!("/lab/run/events?dir=live%2Fgate-1&offset={next_offset}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(second.status(), StatusCode::OK);
        let bytes = to_bytes(second.into_body(), 65536).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let lines = json["lines"].as_array().unwrap();
        assert_eq!(lines.len(), 1, "only the newly-appended record: {lines:?}");
        assert_eq!(lines[0]["action"], "step.result");
    }

    #[tokio::test]
    async fn lab_run_events_handler_rejects_traversal_dir() {
        let flows = TempDir::new().unwrap();
        let lab = TempDir::new().unwrap();
        write_synthetic_live_run(&lab.path().join("live/gate-1"), "demo-case-b", "demo-gate-crew");
        let app = build_router_full_local(
            flows.path().to_path_buf(),
            Some(lab.path().to_path_buf()),
        );
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/lab/run/events?dir=%2Fetc%2Fpasswd&offset=0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn lab_run_events_handler_404s_when_not_configured() {
        let flows = TempDir::new().unwrap();
        let app = build_router_full_local(flows.path().to_path_buf(), None);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/lab/run/events?dir=live%2Fgate-1&offset=0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }


    /// It sets `HOME`, which every child reads, so a test using it runs in its own process.
    struct CrewDirGuard {
        prev: Option<String>,
        prev_home: Option<String>,
        _tmp: TempDir,
    }
    impl CrewDirGuard {
        fn new() -> Self {
            let tmp = TempDir::new().unwrap();
            let prev = std::env::var("DARKMUX_HOME").ok();
            let prev_home = std::env::var("HOME").ok();
            // HOME too: a path resolved from the home directory must not reach the operator's state.
            unsafe {
                std::env::set_var("DARKMUX_HOME", tmp.path());
                std::env::set_var("HOME", tmp.path());
            }
            Self { prev, prev_home, _tmp: tmp }
        }
    }
    impl Drop for CrewDirGuard {
        fn drop(&mut self) {
            unsafe {
                match &self.prev {
                    Some(v) => std::env::set_var("DARKMUX_HOME", v),
                    None => std::env::remove_var("DARKMUX_HOME"),
                }
                match &self.prev_home {
                    Some(v) => std::env::set_var("HOME", v),
                    None => std::env::remove_var("HOME"),
                }
            }
        }
    }

    fn now_unix() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    fn save_test_mission(mission: &darkmux_crew::types::Mission) {
        darkmux_crew::lifecycle::save_mission(mission).expect("save mission");
    }
    fn save_test_phase(phase: &darkmux_crew::types::Phase) {
        darkmux_crew::lifecycle::save_phase(phase).expect("save phase");
    }

    fn minimal_mission(id: &str, phase_ids: Vec<String>) -> darkmux_crew::types::Mission {
        darkmux_crew::types::Mission {
            id: id.to_string(),
            description: format!("test mission {id}"),
            status: darkmux_crew::types::MissionStatus::Active,
            phase_ids,
            created_ts: now_unix(),
            started_ts: None,
            finalized_ts: None,
            source_input: None,
            ticket: None,
            spec: None,
            machine: None,
        }
    }

    fn minimal_phase(id: &str, mission_id: &str) -> darkmux_crew::types::Phase {
        darkmux_crew::types::Phase {
            id: id.to_string(),
            mission_id: mission_id.to_string(),
            description: format!("phase {id}"),
            display_name: None,
            status: darkmux_crew::types::PhaseStatus::Running,
            created_ts: now_unix(),
            started_ts: Some(now_unix()),
            completed_ts: None,
            abandoned_ts: None,
            task_ids: Vec::new(),
        }
    }

    // Wiring only: the fold itself is tested in `runs.rs`. Why: #1508.

    /// Why: #3428.
    #[tokio::test]
    #[serial_test::serial]
    async fn runs_requests_inside_the_ttl_share_one_build() {
        darkmux_types::run_in_own_process!();
        let _guard = CrewDirGuard::new();
        let flows = TempDir::new().unwrap();
        let builds = || super::RUNS_BUILDS.load(std::sync::atomic::Ordering::Relaxed);
        let get = || async {
            let response = build_router_full_local(flows.path().to_path_buf(), None)
                .oneshot(Request::builder().uri("/runs").body(Body::empty()).unwrap())
                .await
                .unwrap();
            let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        };
        let before = builds();
        let first = get().await;
        save_test_mission(&minimal_mission("runs-cache-later", vec![]));
        let second = get().await;
        assert_eq!(builds() - before, 1, "one build for both requests");
        assert_eq!(first["runs"], second["runs"]);
        assert_eq!(first["generated_at_ms"], second["generated_at_ms"], "the build's own time");

        let today = darkmux_flow::ts_utc_at(now_unix() as i64);
        fs::write(
            flows.path().join(format!("{}.jsonl", &today[..10])),
            format!("{{\"action\":\"dispatch.start\",\"session_id\":\"S-new\",\"execution_id\":\"exec-00000001-0000-0001\",\"ts\":\"{today}\"}}\n"),
        )
        .unwrap();
        let third = get().await;
        assert_eq!(builds() - before, 2, "a new record means a new build");
        assert_ne!(third["runs"], first["runs"], "{third}");

        let other = TempDir::new().unwrap();
        let response = build_router_full_local(other.path().to_path_buf(), None)
            .oneshot(Request::builder().uri("/runs").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(builds() - before, 3);
    }

    /// Why: #3428.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_runs_poll_past_the_ttl_with_nothing_new_is_served_while_it_rebuilds() {
        darkmux_types::run_in_own_process!();
        let _guard = CrewDirGuard::new();
        let flows = TempDir::new().unwrap();
        let builds = || super::RUNS_BUILDS.load(std::sync::atomic::Ordering::Relaxed);
        let get = || async {
            let response = build_router_full_local(flows.path().to_path_buf(), None)
                .oneshot(Request::builder().uri("/runs").body(Body::empty()).unwrap())
                .await
                .unwrap();
            let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        };
        let before = builds();
        get().await;
        assert_eq!(builds() - before, 1);
        {
            let mut slot = super::runs_cache().lock().await;
            let built = slot.built.as_mut().expect("the first request's build");
            built.at -= super::RUNS_CACHE_TTL + Duration::from_secs(1);
            built.built_at_ms = 1;
        }
        let served = get().await;
        assert_eq!(served["generated_at_ms"], 1, "the poll waited on a rebuild: {served}");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while builds() - before < 2 {
            assert!(std::time::Instant::now() < deadline, "the background rebuild never ran");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let next = get().await;
            if next["generated_at_ms"] != 1 {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "the background rebuild was never kept");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(builds() - before, 2, "one rebuild, kept, and served inside the TTL");
    }

    /// Why: #3428.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_live_runs_rebuild_superseded_by_new_work_is_dropped_and_runs_alone() {
        darkmux_types::run_in_own_process!();
        let _guard = CrewDirGuard::new();
        let flows = TempDir::new().unwrap();
        let builds = || super::RUNS_BUILDS.load(std::sync::atomic::Ordering::Relaxed);
        let get = || async {
            let response = build_router_full_local(flows.path().to_path_buf(), None)
                .oneshot(Request::builder().uri("/runs").body(Body::empty()).unwrap())
                .await
                .unwrap();
            let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        };
        let age = || async {
            super::runs_cache().lock().await.built.as_mut().expect("a build").at -=
                super::RUNS_CACHE_TTL + Duration::from_secs(1);
        };
        let deadline = || std::time::Instant::now() + Duration::from_secs(10);
        get().await;
        age().await;
        let before = builds();
        super::RUNS_BUILD_DELAY_MS.store(1_500, std::sync::atomic::Ordering::SeqCst);
        get().await;
        let until = deadline();
        while super::RUNS_BUILD_DELAY_MS.load(std::sync::atomic::Ordering::SeqCst) != 0 {
            assert!(std::time::Instant::now() < until, "the background rebuild never began");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let today = darkmux_flow::ts_utc_at(now_unix() as i64);
        fs::write(
            flows.path().join(format!("{}.jsonl", &today[..10])),
            format!("{{\"action\":\"dispatch.start\",\"session_id\":\"S-new\",\"execution_id\":\"exec-00000001-0000-0001\",\"ts\":\"{today}\"}}\n"),
        )
        .unwrap();
        get().await;
        age().await;
        let kept = super::runs_cache().lock().await.built.as_ref().expect("the foreground build").at;
        get().await;
        let until = deadline();
        while super::runs_cache().lock().await.rebuild_in_flight.load(std::sync::atomic::Ordering::SeqCst) {
            assert!(std::time::Instant::now() < until, "the background rebuild never returned");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(builds() - before, 2, "a rebuild ran beside the superseded one");
        assert_eq!(
            super::runs_cache().lock().await.built.as_ref().expect("a build").at,
            kept,
            "the superseded rebuild replaced the foreground build"
        );
    }

    #[test]
    #[serial_test::serial]
    fn runs_inputs_change_only_with_what_runs_folds() {
        unsafe { std::env::remove_var("DARKMUX_REDIS_URL") };
        let flows = TempDir::new().unwrap();
        let now = darkmux_flow::ts_utc_at(now_unix() as i64);
        let today = flows.path().join(format!("{}.jsonl", &now[..10]));
        let append = |line: String| {
            let mut f = fs::OpenOptions::new().create(true).append(true).open(&today).unwrap();
            std::io::Write::write_all(&mut f, format!("{line}\n").as_bytes()).unwrap();
        };
        append(format!("{{\"action\":\"dispatch.start\",\"session_id\":\"S-1\",\"ts\":\"{now}\"}}"));
        let before = super::runs_inputs(flows.path());
        append(format!("{{\"action\":\"machine.telemetry\",\"machine_id\":\"laptop\",\"ts\":\"{now}\",\"payload\":{{\"cpu_pct\":3}}}}"));
        assert_eq!(super::runs_inputs(flows.path()), before, "host telemetry is not an input to /runs");
        append(format!("{{\"action\":\"dispatch.complete\",\"session_id\":\"S-1\",\"ts\":\"{now}\"}}"));
        assert_ne!(super::runs_inputs(flows.path()), before, "a record /runs folds is");
    }

    /// Why: #3428.
    #[tokio::test]
    #[serial_test::serial]
    async fn the_first_runs_poll_after_an_idle_hour_waits_for_a_new_build() {
        darkmux_types::run_in_own_process!();
        let _guard = CrewDirGuard::new();
        let flows = TempDir::new().unwrap();
        let get = || async {
            let response = build_router_full_local(flows.path().to_path_buf(), None)
                .oneshot(Request::builder().uri("/runs").body(Body::empty()).unwrap())
                .await
                .unwrap();
            let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        };
        get().await;
        save_test_mission(&minimal_mission("runs-idle-hour", vec![]));
        super::runs_cache().lock().await.built.as_mut().expect("the first request's build").at -=
            Duration::from_secs(3_600);
        let after = get().await;
        assert!(after.to_string().contains("runs-idle-hour"), "an hour-old build was served: {after}");
    }

    /// Why: #3428.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_board_with_no_running_row_reads_no_view_and_no_beats() {
        darkmux_types::run_in_own_process!();
        use std::sync::atomic::Ordering;
        let _guard = CrewDirGuard::new();
        let flows = TempDir::new().unwrap();
        let sources = std::sync::Arc::new(crate::fleet_view::tests::Scripted::default());
        let get = |sources: std::sync::Arc<crate::fleet_view::tests::Scripted>| {
            let app = build_router_full(flows.path().to_path_buf(), None, None, crate::fleet_view::FleetContext::with_sources(sources))
                .layer(from_fn(assume_loopback_peer));
            async move {
                let response = app.oneshot(Request::builder().uri("/runs").body(Body::empty()).unwrap()).await.unwrap();
                assert_eq!(response.status(), StatusCode::OK);
            }
        };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let hub = format!("redis://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let accepts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = accepts.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                counted.fetch_add(1, Ordering::Relaxed);
                drop(stream);
            }
        });
        unsafe { std::env::set_var("DARKMUX_REDIS_URL", &hub) };
        get(sources.clone()).await; // builds (its own hub reads are the build's)
        let built = accepts.load(Ordering::Relaxed);
        get(sources.clone()).await; // served from the build
        unsafe { std::env::remove_var("DARKMUX_REDIS_URL") };
        assert_eq!(sources.local_cards.load(Ordering::Relaxed), 0, "an idle board gathers no view");
        let beat_reads = accepts.load(Ordering::Relaxed) - built;

        let other = TempDir::new().unwrap();
        let now = darkmux_flow::ts_utc_at(now_unix() as i64);
        fs::write(
            other.path().join(format!("{}.jsonl", &now[..10])),
            format!("{{\"action\":\"dispatch.start\",\"session_id\":\"S-live\",\"execution_id\":\"exec-00000001-0000-0001\",\"ts\":\"{now}\"}}\n"),
        )
        .unwrap();
        let app = build_router_full(other.path().to_path_buf(), None, None, crate::fleet_view::FleetContext::with_sources(sources.clone()))
            .layer(from_fn(assume_loopback_peer));
        let response = app.oneshot(Request::builder().uri("/runs").body(Body::empty()).unwrap()).await.unwrap();
        let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(json["runs"].as_array().unwrap().iter().any(|r| r["status"] == "running"), "{json}");
        assert_eq!(sources.local_cards.load(Ordering::Relaxed), 1, "a running row is judged against the view");
        assert_eq!(beat_reads, 0, "a request served from the build reads no live beats");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn runs_handler_lists_a_tracked_mission_run() {
        darkmux_types::run_in_own_process!();
        let _guard = CrewDirGuard::new();
        let mission = minimal_mission("runs-test-mission", vec![]);
        save_test_mission(&mission);

        let flows = TempDir::new().unwrap();
        let app = build_router_full_local(flows.path().to_path_buf(), None);
        let response = app
            .oneshot(Request::builder().uri("/runs").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(json["generated_at_ms"].as_u64().unwrap() > 0);
        let runs = json["runs"].as_array().unwrap();
        let run = runs
            .iter()
            .find(|r| r["id"] == "runs-test-mission")
            .expect("the saved mission appears in /runs");
        assert_eq!(run["kind"], "mission");
        // Why: #1523.
        assert_eq!(run["status"], "planned");
        assert_eq!(run["tracked"], true);
    }

    #[tokio::test]
    #[serial_test::serial] // pins HOME and DARKMUX_HOME
    async fn runs_handler_publishes_its_lifecycle_policy() {
        darkmux_types::run_in_own_process!();
        let _home = CrewDirGuard::new();
        let flows = TempDir::new().unwrap();
        let app = build_router_full_local(flows.path().to_path_buf(), None);
        let response = app.oneshot(Request::builder().uri("/runs").body(Body::empty()).unwrap()).await.unwrap();
        let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let policy = crate::runs::runs_policy();
        assert_eq!(json["policy"]["stale_after_ms"].as_u64(), Some(policy.stale_after_ms));
        assert_eq!(json["policy"]["budget_wait_grace_ms"].as_u64(), Some(policy.budget_wait_grace_ms));
    }

    /// Why: #3067.
    #[tokio::test]
    #[serial_test::serial] // pins HOME and DARKMUX_HOME
    async fn runs_handler_names_the_tokens_on_no_run_so_rows_plus_it_reconcile() {
        darkmux_types::run_in_own_process!();
        let _home = CrewDirGuard::new();
        let flows = TempDir::new().unwrap();
        let ts = darkmux_flow::ts_utc_now();
        let usage = |sid: Option<&str>, total: u64| {
            let mut r = serde_json::json!({
                "ts": ts, "category": "telemetry", "source": "tokens", "action": "telemetry.tokens",
                "payload": { "call_kind": "single_shot", "token_source": "provider", "total_tokens": total },
            });
            if let Some(sid) = sid {
                r["session_id"] = serde_json::json!(sid);
            }
            r.to_string()
        };
        let start = serde_json::json!({ "ts": ts, "action": "dispatch.start", "session_id": "s-run", "handle": "coder" }).to_string();
        let lines = [start, usage(Some("s-run"), 100), usage(None, 9), usage(None, 4), usage(Some("s-orphan"), 50)].join("\n");
        fs::write(flows.path().join(format!("{}.jsonl", &ts[..10])), lines + "\n").unwrap();
        let app = build_router_full_local(flows.path().to_path_buf(), None);
        let response = app.oneshot(Request::builder().uri("/runs").body(Body::empty()).unwrap()).await.unwrap();
        let bytes = to_bytes(response.into_body(), 262144).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["no_run"]["tokens"], 13, "{json}");
        assert_eq!(json["no_run"]["calls"], 2);
        let rows: u64 = json["runs"].as_array().unwrap().iter().filter_map(|r| r["tokens"].as_u64()).sum();
        assert_eq!((json["unlisted"]["tokens"].as_u64(), json["unlisted"]["calls"].as_u64()), (Some(50), Some(1)), "a session with no start record has no row");
        let off = json["no_run"]["tokens"].as_u64().unwrap() + json["unlisted"]["tokens"].as_u64().unwrap();
        assert_eq!(rows + off, 163, "rows plus no_run plus unlisted are the total");
    }

    #[tokio::test]
    #[serial_test::serial] // pins HOME, DARKMUX_HOME and DARKMUX_REDIS_URL
    async fn runs_handler_marks_a_running_row_on_a_down_peer_not_reporting() {
        darkmux_types::run_in_own_process!();
        use crate::fleet_view::{tests as fv, CardOutcome, FleetContext, UnreachableReason};
        let _home = CrewDirGuard::new();
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        unsafe { std::env::remove_var("DARKMUX_REDIS_URL") };
        let flows = TempDir::new().unwrap();
        let ts = darkmux_flow::ts_utc_now();
        let record = |sid: &str, machine: &str| {
            serde_json::json!({
                "ts": ts, "level": "info", "category": "work", "stage": "dispatch",
                "action": "dispatch.start", "handle": "coder", "session_id": sid,
                "source": "crew_dispatch", "machine_id": machine,
            })
            .to_string()
        };
        let lines = [record("s-down", "far-peer"), record("s-up", "near-peer")].join("\n");
        fs::write(flows.path().join(format!("{}.jsonl", &ts[..10])), lines + "\n").unwrap();
        let s = fv::Scripted {
            local: fv::identity("laptop", None, Some("nLAPTOP")),
            roster: vec![fv::entry("far-peer"), fv::entry("near-peer")],
            beats: vec![fv::beat("laptop", "U1", None), fv::beat("near-peer", "U2", None)],
            ..Default::default()
        };
        let unreadable = || CardOutcome::Unreachable { reason: UnreachableReason::ListenerOff, detail: None };
        fv::peer_says(&s, "far-peer", 0, unreadable(), crate::fleet_view::AcceptsState::Unknown);
        fv::peer_says(&s, "near-peer", 0, unreadable(), crate::fleet_view::AcceptsState::Unknown);
        let app = build_router_full(flows.path().to_path_buf(), None, None, FleetContext::with_sources(std::sync::Arc::new(s)))
            .layer(from_fn(assume_loopback_peer));
        let response = app.oneshot(Request::builder().uri("/runs").body(Body::empty()).unwrap()).await.unwrap();
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        unsafe {
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let flag = |id: &str| json["runs"].as_array().unwrap().iter().find(|r| r["id"] == id).map(|r| r["not_reporting"].as_bool().unwrap_or(false));
        assert_eq!(flag("s-down"), Some(true), "{json}");
        assert_eq!(flag("s-up"), Some(false), "a peer with a beat is up: {json}");
    }

    #[test]
    fn apply_not_reporting_marks_nothing_without_both_the_view_and_the_beats() {
        use crate::fleet_view::{gather_view, tests as fv, CardOutcome, Liveness, FLEET_VIEW_CACHE_TTL};
        let s = fv::scripted(fv::identity("laptop", None, Some("nLAPTOP")), vec![]);
        let mut view = gather_view(&s, FLEET_VIEW_CACHE_TTL);
        let mut down = view.machines[0].clone();
        down.is_this_machine = false;
        down.entry = Some(crate::wire::RosterMachineEntry::from(&fv::entry("far-peer")));
        down.liveness = Liveness::NoBeat;
        down.card = CardOutcome::Unknown;
        view.machines.push(down);
        let row = || {
            let mut r = crate::runs::tests_support_run("r");
            r.machine = Some("far-peer".into());
            r
        };
        let none = std::collections::HashSet::new();
        let mut rows = vec![row()];
        apply_not_reporting(&mut rows, Some(&view), Some(&none));
        assert!(rows[0].not_reporting, "both reads succeeded: marked");
        let mut rows = vec![row()];
        apply_not_reporting(&mut rows, Some(&view), None);
        assert!(!rows[0].not_reporting, "a failed beat read marks nothing");
        let mut rows = vec![row()];
        apply_not_reporting(&mut rows, None, Some(&none));
        assert!(!rows[0].not_reporting, "no view marks nothing");
    }

    /// Why: #3432.
    #[test]
    fn a_failed_read_never_replaces_a_good_shared_one() {
        static SLOT: PresenceSlot<u32> = std::sync::Mutex::new(None);
        let url = darkmux_flow::RawRedisUrl::new("redis://127.0.0.1:1".to_string());
        let good = shared_presence(&SLOT, &url, "t", PresenceRead::QUIET, |_| Ok(vec![1]));
        let failed = shared_presence(&SLOT, &url, "t", PresenceRead::FRESH, |_| Err(anyhow::anyhow!("down")));
        let after = shared_presence(&SLOT, &url, "t", PresenceRead::QUIET, |_| panic!("read again inside the TTL"));
        assert_eq!(good.0, vec![1]);
        assert!(matches!(failed.1, source_state::SourceState::Unavailable { .. }));
        assert_eq!(after, good, "the good read is still the shared one");
    }

    /// Why: #3432.
    #[test]
    fn a_confirming_read_takes_a_shared_read_under_a_second_old() {
        static SLOT: PresenceSlot<u32> = std::sync::Mutex::new(None);
        let url = darkmux_flow::RawRedisUrl::new("redis://127.0.0.1:1".to_string());
        shared_presence(&SLOT, &url, "t", PresenceRead::QUIET, |_| Ok(vec![1]));
        let confirmed = shared_presence(&SLOT, &url, "t", PresenceRead::CONFIRM, |_| panic!("read anew under a second"));
        assert_eq!(confirmed.0, vec![1]);
        let fresh = shared_presence(&SLOT, &url, "t", PresenceRead::FRESH, |_| Ok(vec![2]));
        assert_eq!(fresh.0, vec![2], "FRESH always reads");
    }

    /// Why: #3432.
    #[test]
    fn a_snapshot_mark_is_confirmed_on_a_fresh_read() {
        use crate::fleet_view::{gather_view, tests as fv, CardOutcome, Liveness, FLEET_VIEW_CACHE_TTL};
        let s = fv::scripted(fv::identity("laptop", None, Some("nLAPTOP")), vec![]);
        let mut view = gather_view(&s, FLEET_VIEW_CACHE_TTL);
        let mut down = view.machines[0].clone();
        down.is_this_machine = false;
        down.entry = Some(crate::wire::RosterMachineEntry::from(&fv::entry("far-peer")));
        down.liveness = Liveness::NoBeat;
        down.card = CardOutcome::Unknown;
        view.machines.push(down);
        let row = || {
            let mut r = crate::runs::tests_support_run("r");
            r.machine = Some("far-peer".into());
            r
        };
        let stale: std::collections::HashSet<String> = Default::default();
        let fresh: std::collections::HashSet<String> = ["r".to_string()].into();

        let mut rows = vec![row()];
        mark_not_reporting_served(&mut rows, Some(&view), Some(stale.clone()), || Some(fresh.clone()));
        assert!(!rows[0].not_reporting, "the fresh read holds its beat");

        let mut rows = vec![row()];
        mark_not_reporting_served(&mut rows, Some(&view), Some(stale.clone()), || Some(stale.clone()));
        assert!(rows[0].not_reporting, "gone on the fresh read too: marked");

        let mut rows = vec![row()];
        mark_not_reporting_served(&mut rows, Some(&view), Some(fresh.clone()), || panic!("read again with nothing to mark"));
        assert!(!rows[0].not_reporting);
    }

    #[tokio::test]
    #[serial_test::serial] // pins HOME and DARKMUX_HOME
    async fn runs_handler_includes_lab_runs_with_kind_lab() {
        darkmux_types::run_in_own_process!();
        let _home = CrewDirGuard::new();
        let flows = TempDir::new().unwrap();
        let lab = TempDir::new().unwrap();
        write_synthetic_funnel_run(&lab.path().join("case-a/run1"), "demo-case-a", "demo-crew");
        let app = build_router_full_local(
            flows.path().to_path_buf(),
            Some(lab.path().to_path_buf()),
        );
        let response = app
            .oneshot(Request::builder().uri("/runs").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let runs = json["runs"].as_array().unwrap();
        let run = runs
            .iter()
            .find(|r| r["id"] == "case-a/run1")
            .expect("the lab run appears in /runs");
        assert_eq!(run["kind"], "lab");
        assert_eq!(run["tracked"], true);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn runs_handler_never_errors_with_no_sources_configured() {
        darkmux_types::run_in_own_process!();
        let _guard = CrewDirGuard::new();
        let flows = TempDir::new().unwrap();
        let app = build_router_full_local(flows.path().to_path_buf(), None);
        let response = app
            .oneshot(Request::builder().uri("/runs").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["runs"].as_array().unwrap().len(), 0);
    }

    /// The handler's path reports exactly what a direct `build_runs` call does, as `run list` calls it.
    /// Why: #1905.
    #[tokio::test]
    #[serial_test::serial]
    async fn run_list_verb_and_runs_handler_agree_on_the_same_fixture() {
        darkmux_types::run_in_own_process!();
        let _guard = CrewDirGuard::new();
        let mission = minimal_mission("conformance-mission", vec![]);
        save_test_mission(&mission);

        let flows = TempDir::new().unwrap();
        let lab = TempDir::new().unwrap();
        write_synthetic_funnel_run(&lab.path().join("case-a/run1"), "demo-case-a", "demo-crew");

        let direct = build_runs(flows.path(), Some(lab.path()), &[]);
        assert_eq!(direct.len(), 2, "fixture sanity: one mission + one lab run");

        let app = build_router_full_local(
            flows.path().to_path_buf(),
            Some(lab.path().to_path_buf()),
        );
        let response = app
            .oneshot(Request::builder().uri("/runs").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let handler_runs = json["runs"].as_array().expect("/runs always returns a runs array");

        let mut direct_triples: Vec<(String, String, String)> = direct
            .iter()
            .map(|r| {
                (
                    r.id.clone(),
                    serde_json::to_value(r.kind).unwrap().as_str().unwrap().to_string(),
                    serde_json::to_value(r.status).unwrap().as_str().unwrap().to_string(),
                )
            })
            .collect();
        direct_triples.sort();

        let mut handler_triples: Vec<(String, String, String)> = handler_runs
            .iter()
            .map(|r| {
                (
                    r["id"].as_str().unwrap().to_string(),
                    r["kind"].as_str().unwrap().to_string(),
                    r["status"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        handler_triples.sort();

        assert_eq!(
            direct_triples, handler_triples,
            "darkmux run list (a direct build_runs call) and GET /runs disagree on the SAME \
             fixture -- the \"one union\" contract (#1905) is broken: either the handler \
             transformed the rows on the way out, or one of the two call sites stopped passing \
             the same inputs"
        );
    }

    /// Why: #1403.
    #[tokio::test]
    async fn web_manifest_served_standalone() {
        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(Request::builder().uri("/manifest.webmanifest").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let ct = response.headers().get("content-type").unwrap().to_str().unwrap().to_string();
        assert!(ct.starts_with("application/manifest+json"), "content-type was `{ct}`");
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["display"], "standalone");
        assert!(json["icons"].as_array().map(|a| !a.is_empty()).unwrap_or(false));
    }

    /// Why: #1403.
    #[tokio::test]
    async fn app_icons_served_as_png() {
        for path in ["/apple-touch-icon.png", "/icon-192.png", "/icon-512.png", "/favicon-32.png", "/favicon-16.png"] {
            let app = build_router_local(PathBuf::new());
            let response = app
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path} status");
            assert_eq!(response.headers().get("content-type").unwrap(), "image/png", "{path} ct");
            let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
            assert!(bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47]), "{path} not a PNG");
        }
    }

    /// Why: #1403, #1800, #1868.
    #[test]
    fn html_shell_declares_standalone_app() {
        assert!(
            NEXT_HTML.contains("rel=\"manifest\"") && NEXT_HTML.contains("/manifest.webmanifest"),
            "next.html lost its web-manifest link (#1403 standalone shell)"
        );
        assert!(
            NEXT_HTML.contains("apple-touch-icon"),
            "next.html lost its apple-touch-icon link (#1403 standalone shell)"
        );
        assert!(
            NEXT_HTML.contains("apple-mobile-web-app-capable"),
            "next.html lost the apple-mobile-web-app-capable meta (#1403)"
        );
    }

    /// Why: #1403.
    #[test]
    fn step_row_serializes_raw_kind() {
        let row = crate::mission_graph::StepRow {
            id: "s1".to_string(),
            label: "Dispatch".to_string(),
            kind: "dispatch.internal".to_string(),
            status: darkmux_crew::types::NodeStatus::Running,
            waiting: false,
            started_ts: None,
            completed_ts: None,
            tokens_final: None,
            tokens_utility: None,
            turns_final: None,
            model: None,
            error: None,
            abandoned_reason: None,
        };
        let v = serde_json::to_value(&row).unwrap();
        assert_eq!(v["kind"], "dispatch.internal");
        assert_eq!(v["label"], "Dispatch");
        // Why: #1432.
        assert!(v.get("tokensFinal").is_none());
        assert!(v.get("turnsFinal").is_none());
        // Why: #2902.
        assert!(v.get("cloud").is_none());
        assert!(v.get("localOk").is_none());
        // Why: #1481.
        assert!(v.get("model").is_none());
    }

    /// Why: #1481.
    #[test]
    fn step_row_serializes_resolved_model() {
        let row = crate::mission_graph::StepRow {
            id: "review-probe-0-step".to_string(),
            label: "Probe".to_string(),
            kind: "dispatch.map".to_string(),
            status: darkmux_crew::types::NodeStatus::Running,
            waiting: false,
            started_ts: None,
            completed_ts: None,
            tokens_final: None,
            tokens_utility: None,
            turns_final: None,
            model: Some("darkmux:qwen/qwen3.6-27b".to_string()),
            error: None,
            abandoned_reason: None,
        };
        let v = serde_json::to_value(&row).unwrap();
        assert_eq!(v["model"], "darkmux:qwen/qwen3.6-27b");
    }

    /// Why: #881.
    #[tokio::test]
    #[serial_test::serial]
    async fn mission_graph_json_requires_token_from_remote_peer() {
        set_read_auth_env();
        let app = build_router_local(PathBuf::new());
        let mut req = Request::builder()
            .uri("/mission/some-mission/graph.json")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(remote_peer());
        let resp = app.oneshot(req).await.unwrap();
        clear_auth_env();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn mission_graph_json_returns_404_for_unknown_mission() {
        darkmux_types::run_in_own_process!();
        let _guard = CrewDirGuard::new();
        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/mission/does-not-exist/graph.json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn mission_graph_json_rejects_invalid_id() {
        darkmux_types::run_in_own_process!();
        let _guard = CrewDirGuard::new();
        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/mission/..%2F..%2Fetc/graph.json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn mission_graph_json_legacy_mission_is_phases_only_with_a_note() {
        darkmux_types::run_in_own_process!();
        let _guard = CrewDirGuard::new();
        let mission = minimal_mission("legacy-mission", vec!["only-phase".to_string()]);
        save_test_mission(&mission);
        save_test_phase(&minimal_phase("only-phase", "legacy-mission"));

        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/mission/legacy-mission/graph.json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["legacy"], true);
        assert!(json["note"].is_string(), "legacy mission must carry a note: {json}");
        let nodes = json["nodes"].as_array().unwrap();
        assert_eq!(nodes.len(), 1, "phases-only: exactly the one phase node, no tasks/steps: {nodes:?}");
        assert_eq!(nodes[0]["kind"], "phase");
        assert_eq!(nodes[0]["id"], "only-phase");
        assert_eq!(json["edges"].as_array().unwrap().len(), 0);
    }

    /// Why: #1401.
    #[tokio::test]
    #[serial_test::serial]
    async fn mission_graph_json_fan_in_shape() {
        darkmux_types::run_in_own_process!();
        let _guard = CrewDirGuard::new();
        let mission_id = "fanin-mission";
        let mission = minimal_mission(mission_id, vec!["p1".to_string()]);
        save_test_mission(&mission);
        save_test_phase(&minimal_phase("p1", mission_id));

        let task_a = darkmux_crew::types::Task {
            repo_root: None,
            branch: None,
            run_on: darkmux_crew::types::default_run_on(),
            id: "task-a".to_string(),
            phase_id: "p1".to_string(),
            description: "task a".to_string(),
            display_name: None,
            step_ids: vec!["task-a-step".to_string()],
            depends_on: vec![],
            reads: Vec::new(),
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
        };
        let task_b = darkmux_crew::types::Task {
            repo_root: None,
            branch: None,
            run_on: darkmux_crew::types::default_run_on(),
            id: "task-b".to_string(),
            phase_id: "p1".to_string(),
            description: "task b".to_string(),
            display_name: None,
            step_ids: vec!["task-b-step".to_string()],
            depends_on: vec![],
            reads: Vec::new(),
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
        };
        let task_c = darkmux_crew::types::Task {
            repo_root: None,
            branch: None,
            run_on: darkmux_crew::types::default_run_on(),
            id: "task-c".to_string(),
            phase_id: "p1".to_string(),
            description: "task c (dedup-like)".to_string(),
            display_name: Some("Dedup".to_string()),
            step_ids: vec!["task-c-step".to_string()],
            depends_on: vec!["task-a".to_string(), "task-b".to_string()],
            reads: Vec::new(),
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
        };
        for t in [&task_a, &task_b, &task_c] {
            darkmux_crew::lifecycle::save_task(mission_id, t).unwrap();
        }
        let step_a = darkmux_crew::types::Step {
            id: "task-a-step".to_string(),
            task_id: "task-a".to_string(),
            gate: None,
            kind: "procedural.noop".to_string(),
            status: darkmux_crew::types::NodeStatus::Complete,
            config: serde_json::Value::Null,
            started_ts: Some(1),
            completed_ts: Some(2),
            output: None,
            stop_reason: None,
        };
        let step_b = darkmux_crew::types::Step {
            id: "task-b-step".to_string(),
            task_id: "task-b".to_string(),
            gate: None,
            kind: "procedural.noop".to_string(),
            status: darkmux_crew::types::NodeStatus::Running,
            config: serde_json::Value::Null,
            started_ts: Some(1),
            completed_ts: None,
            output: None,
            stop_reason: None,
        };
        let step_c = darkmux_crew::types::Step {
            id: "task-c-step".to_string(),
            task_id: "task-c".to_string(),
            gate: None,
            kind: "procedural.noop".to_string(),
            status: darkmux_crew::types::NodeStatus::Planned,
            config: serde_json::Value::Null,
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        };
        for s in [&step_a, &step_b, &step_c] {
            darkmux_crew::lifecycle::save_step(mission_id, "p1", s).unwrap();
        }

        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(
                Request::builder()
                    .uri(format!("/mission/{mission_id}/graph.json"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["legacy"], false);

        let nodes = json["nodes"].as_array().unwrap();
        // Why: #1401.
        assert_eq!(nodes.len(), 4, "{nodes:?}");
        let node = |id: &str| nodes.iter().find(|n| n["id"] == id).unwrap_or_else(|| panic!("missing node {id}: {nodes:?}"));
        assert_eq!(node("task-a")["status"], "complete");
        assert_eq!(node("task-b")["status"], "running");
        assert_eq!(node("task-c")["status"], "planned");

        // Why: #1398.
        assert_eq!(node("task-a")["label"], "task-a");
        assert_eq!(node("task-c")["label"], "Dedup");

        let task_a_steps = node("task-a")["steps"].as_array().unwrap();
        assert_eq!(task_a_steps.len(), 1, "{task_a_steps:?}");
        assert_eq!(task_a_steps[0]["id"], "task-a-step");
        assert_eq!(task_a_steps[0]["label"], "No-op");
        assert_eq!(task_a_steps[0]["status"], "complete");
        assert_eq!(task_a_steps[0]["startedTs"], 1);
        assert_eq!(task_a_steps[0]["completedTs"], 2);
        let task_b_steps = node("task-b")["steps"].as_array().unwrap();
        assert_eq!(task_b_steps[0]["status"], "running");

        // The page's JS reads these exact keys; a rename on either side collapses the layout.
        assert_eq!(node("task-a")["parentId"], "p1");
        assert!(
            node("task-a")["parent_id"].is_null(),
            "snake_case parent_id must NOT be on the wire (JS reads parentId)"
        );
        assert!(
            task_a_steps[0]["started_ts"].is_null(),
            "snake_case started_ts must NOT be on a step row's wire form (camelCase contract)"
        );
        assert!(node("task-a")["depth"].is_number());
        assert!(json["mission_id"].is_string(), "envelope stays snake_case (JS reads g.mission_id)");
        assert!(json["mission_status"].is_string(), "envelope stays snake_case (JS reads g.mission_status)");

        let edges = json["edges"].as_array().unwrap();
        let has_edge = |source: &str, target: &str, kind: &str| {
            edges.iter().any(|e| e["source"] == source && e["target"] == target && e["kind"] == kind)
        };
        assert!(has_edge("p1", "task-a", "contains"));
        assert!(has_edge("p1", "task-b", "contains"));
        assert!(has_edge("p1", "task-c", "contains"));
        assert!(has_edge("task-a", "task-c", "depends_on"));
        assert!(has_edge("task-b", "task-c", "depends_on"));
        assert!(!edges.iter().any(|e| e["target"] == "task-a-step"));

        // React keys must be unique: a duplicate `depends_on` emits one edge.
        let mut ids: Vec<&str> = edges.iter().filter_map(|e| e["id"].as_str()).collect();
        let before = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), before, "duplicate edge ids in {edges:?}");
    }

    /// Why: #2406.
    #[tokio::test]
    #[serial_test::serial]
    async fn mission_graph_json_live_mixed_phase_renders_running_with_counts() {
        darkmux_types::run_in_own_process!();
        let _guard = CrewDirGuard::new();
        let mission_id = "mixed-2406";
        let mission = minimal_mission(mission_id, vec!["p1".to_string()]);
        save_test_mission(&mission);
        save_test_phase(&minimal_phase("p1", mission_id));

        let mut task_statuses: Vec<(String, darkmux_crew::types::NodeStatus)> = Vec::new();
        for i in 0..7 {
            task_statuses.push((format!("unit-{i}"), darkmux_crew::types::NodeStatus::Complete));
        }
        task_statuses.push(("unit-7".to_string(), darkmux_crew::types::NodeStatus::Error));
        for i in 8..12 {
            task_statuses.push((format!("unit-{i}"), darkmux_crew::types::NodeStatus::Running));
        }
        for (task_id, status) in &task_statuses {
            let step_id = format!("{task_id}-step");
            let task = darkmux_crew::types::Task {
                repo_root: None,
                branch: None,
                run_on: darkmux_crew::types::default_run_on(),
                id: task_id.clone(),
                phase_id: "p1".to_string(),
                description: task_id.clone(),
                display_name: None,
                step_ids: vec![step_id.clone()],
                depends_on: vec![],
                reads: Vec::new(),
                role_id: None,
                profile_name: None,
                workdir: None,
                image: None,
            };
            darkmux_crew::lifecycle::save_task(mission_id, &task).unwrap();
            let step = darkmux_crew::types::Step {
                id: step_id,
                task_id: task_id.clone(),
                gate: None,
                kind: "procedural.noop".to_string(),
                status: *status,
                config: serde_json::Value::Null,
                started_ts: Some(1),
                completed_ts: if *status == darkmux_crew::types::NodeStatus::Complete { Some(2) } else { None },
                output: None,
                stop_reason: None,
            };
            darkmux_crew::lifecycle::save_step(mission_id, "p1", &step).unwrap();
        }

        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(
                Request::builder()
                    .uri(format!("/mission/{mission_id}/graph.json"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();

        let nodes = json["nodes"].as_array().unwrap();
        let phase = nodes.iter().find(|n| n["id"] == "p1").unwrap_or_else(|| panic!("missing phase node p1: {nodes:?}"));
        assert_eq!(
            phase["status"], "running",
            "1 errored + 7 complete + 4 running must NOT read `error` or `abandoned` — the phase isn't over: {phase:?}"
        );
        let note = phase["statusNote"].as_str().expect("statusNote present on a live mixed phase");
        assert!(note.contains("7 complete"), "note: {note}");
        assert!(note.contains("1 errored"), "note: {note}");
        assert!(note.contains("4 running"), "note: {note}");
    }

    /// Pins the call site that threads a step's `started_ts` into the rollup, not just the helper. Why: #2343.
    #[tokio::test]
    // Serial: `CrewDirGuard` sets a process-global env var. Why: #2343.
    #[serial_test::serial]
    async fn mission_graph_json_admitted_not_dispatched_task_reads_waiting_not_running() {
        darkmux_types::run_in_own_process!();
        let _guard = CrewDirGuard::new();
        let mission_id = "waiting-2343";
        let mission = minimal_mission(mission_id, vec!["p1".to_string()]);
        save_test_mission(&mission);
        save_test_phase(&minimal_phase("p1", mission_id));

        let task = darkmux_crew::types::Task {
            repo_root: None,
            branch: None,
            run_on: darkmux_crew::types::default_run_on(),
            id: "unit-0".to_string(),
            phase_id: "p1".to_string(),
            description: "unit-0".to_string(),
            display_name: None,
            step_ids: vec!["unit-0-map".to_string(), "unit-0-collect".to_string()],
            depends_on: vec![],
            reads: Vec::new(),
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
        };
        darkmux_crew::lifecycle::save_task(mission_id, &task).unwrap();

        let map_step = darkmux_crew::types::Step {
            id: "unit-0-map".to_string(),
            task_id: "unit-0".to_string(),
            gate: None,
            kind: "dispatch.map".to_string(),
            status: darkmux_crew::types::NodeStatus::Complete,
            config: serde_json::Value::Null,
            started_ts: Some(1),
            completed_ts: Some(2),
            output: None,
            stop_reason: None,
        };
        darkmux_crew::lifecycle::save_step(mission_id, "p1", &map_step).unwrap();

        let collect_step = darkmux_crew::types::Step {
            id: "unit-0-collect".to_string(),
            task_id: "unit-0".to_string(),
            gate: None,
            kind: "review.probe-collect".to_string(),
            status: darkmux_crew::types::NodeStatus::Running,
            config: serde_json::Value::Null,
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        };
        darkmux_crew::lifecycle::save_step(mission_id, "p1", &collect_step).unwrap();

        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(
                Request::builder()
                    .uri(format!("/mission/{mission_id}/graph.json"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();

        let nodes = json["nodes"].as_array().unwrap();
        let task_node = nodes
            .iter()
            .find(|n| n["id"] == "unit-0")
            .unwrap_or_else(|| panic!("missing task node unit-0: {nodes:?}"));
        assert_eq!(
            task_node["status"], "waiting",
            "admitted-but-not-dispatched must read `waiting`, not `running`: {task_node:?}"
        );

        let phase_node = nodes
            .iter()
            .find(|n| n["id"] == "p1")
            .unwrap_or_else(|| panic!("missing phase node p1: {nodes:?}"));
        assert_eq!(
            phase_node["status"], "waiting",
            "the phase's ONLY task is waiting, nothing is genuinely running — the phase must not \
             launder back to `running` on the persisted-status tie (#2343): {phase_node:?}"
        );

        // Why: #3195.
        let steps = task_node["steps"].as_array().unwrap();
        let step = |id: &str| steps.iter().find(|s| s["id"] == id).cloned().unwrap_or_default();
        assert_eq!(step("unit-0-collect")["status"], "running", "{steps:?}");
        assert_eq!(step("unit-0-collect")["waiting"], true, "admitted, not dispatched: {steps:?}");
        assert_eq!(step("unit-0-map")["status"], "complete");
        assert!(step("unit-0-map").get("waiting").is_none(), "absent when it does not wait: {steps:?}");
    }

    /// Graph runners persist steps only after the graph returns, so a mid-run page has none on disk.
    /// Why: #1401, #1402.
    #[tokio::test]
    #[serial_test::serial]
    async fn mission_graph_json_synthesizes_planned_steps_for_unpersisted_step_files() {
        darkmux_types::run_in_own_process!();
        let _guard = CrewDirGuard::new();
        let mission_id = "midrun-mission";
        save_test_mission(&minimal_mission(mission_id, vec!["p1".to_string()]));
        save_test_phase(&minimal_phase("p1", mission_id));

        let task_a = darkmux_crew::types::Task {
            repo_root: None,
            branch: None,
            run_on: darkmux_crew::types::default_run_on(),
            id: "task-a".to_string(),
            phase_id: "p1".to_string(),
            description: "task a".to_string(),
            display_name: None,
            step_ids: vec!["task-a-step".to_string()],
            depends_on: vec![],
            reads: Vec::new(),
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
        };
        let task_b = darkmux_crew::types::Task {
            repo_root: None,
            branch: None,
            run_on: darkmux_crew::types::default_run_on(),
            id: "task-b".to_string(),
            phase_id: "p1".to_string(),
            description: "task b".to_string(),
            display_name: None,
            step_ids: vec!["task-b-step-1".to_string(), "task-b-step-2".to_string()],
            depends_on: vec!["task-a".to_string()],
            reads: Vec::new(),
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
        };
        for t in [&task_a, &task_b] {
            darkmux_crew::lifecycle::save_task(mission_id, t).unwrap();
        }

        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(
                Request::builder()
                    .uri(format!("/mission/{mission_id}/graph.json"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["legacy"], false);

        let nodes = json["nodes"].as_array().unwrap();
        assert_eq!(nodes.len(), 3, "{nodes:?}");
        let node = |id: &str| {
            nodes
                .iter()
                .find(|n| n["id"] == id)
                .unwrap_or_else(|| panic!("missing node {id}: {nodes:?}"))
        };
        assert_eq!(node("task-a")["status"], "planned");
        assert_eq!(node("task-b")["status"], "planned");

        let task_a_steps = node("task-a")["steps"].as_array().unwrap();
        assert_eq!(task_a_steps.len(), 1);
        assert_eq!(task_a_steps[0]["id"], "task-a-step");
        assert_eq!(task_a_steps[0]["status"], "planned", "synthesized step must be planned: {task_a_steps:?}");
        assert_eq!(
            task_a_steps[0]["label"], "task-a-step",
            "no config-snapshot to recover a kind from -> label falls back to the step id \
             itself, not the deep 'unknown' (#1402): {task_a_steps:?}"
        );

        let task_b_steps = node("task-b")["steps"].as_array().unwrap();
        assert_eq!(task_b_steps.len(), 2, "both synthesized rows present, in step_ids order");
        assert_eq!(task_b_steps[0]["id"], "task-b-step-1");
        assert_eq!(task_b_steps[1]["id"], "task-b-step-2");
        for row in task_b_steps {
            assert_eq!(row["status"], "planned");
        }

        let node_ids: std::collections::BTreeSet<&str> =
            nodes.iter().filter_map(|n| n["id"].as_str()).collect();
        let edges = json["edges"].as_array().unwrap();
        for e in edges {
            for end in ["source", "target"] {
                let id = e[end].as_str().unwrap();
                assert!(node_ids.contains(id), "edge {e} references missing node {id}");
            }
        }
        assert!(edges
            .iter()
            .any(|e| e["source"] == "task-a" && e["target"] == "task-b" && e["kind"] == "depends_on"));
    }

    /// The map body only: the same actions appear in `applyRecordToMetrics`, so a whole-file scan is vacuous.
    /// Why: #1868.
    fn graph_ts_status_actions_map() -> &'static str {
        let graph_ts = include_str!("../../../ui/src/lenses/mission/graph.ts");
        let (_, after) = graph_ts
            .split_once("const STATUS_ACTIONS")
            .expect("STATUS_ACTIONS map not found in ui/src/lenses/mission/graph.ts — the pin lost its subject");
        let (body, _) = after
            .split_once("]);")
            .expect("STATUS_ACTIONS map has no closing `]);` in ui/src/lenses/mission/graph.ts: the pin lost its subject");
        body
    }

    /// Spelled with the Rust variant's name, so a rename breaks the pin.
    fn ts_action_key(action: &darkmux_flow::FlowAction) -> String {
        let wire = action.as_str();
        let k = darkmux_flow::FlowAction::KNOWN_WIRE
            .iter()
            .position(|w| *w == wire)
            .unwrap_or_else(|| panic!("`{wire}` is not a current FlowAction"));
        format!("ACTION.{}", darkmux_flow::FlowAction::VARIANT_NAMES[k])
    }

    /// A rename on either side must fail a test; the emit side is pinned in darkmux-crew.
    /// Why: #1868.
    #[test]
    fn mission_graph_lens_pins_flow_action_strings() {
        use darkmux_flow::FlowAction;
        let map = graph_ts_status_actions_map();
        for action in [
            FlowAction::StepStart,
            FlowAction::StepComplete,
            FlowAction::StepError,
            FlowAction::PhaseStart,
            FlowAction::PhaseComplete,
            FlowAction::PhaseAbandon,
            FlowAction::MissionStart,
            FlowAction::MissionClose,
        ] {
            let key = ts_action_key(&action);
            assert!(
                map.contains(&format!("[{key},")),
                "ui/src/lenses/mission/graph.ts lost the {key} entry from its \
                 STATUS_ACTIONS map: the SSE delta layer silently stops animating that transition"
            );
        }
    }

    /// Iterates `STEP_LIFECYCLE_ACTIONS` itself, so the Rust constant and the TS map cannot drift.
    /// Why: #1397, #1399, #1868.
    #[test]
    fn mission_graph_lens_contains_every_scheduler_step_lifecycle_action() {
        let map = graph_ts_status_actions_map();
        for action in darkmux_crew::scheduler::STEP_LIFECYCLE_ACTIONS {
            let key = ts_action_key(&action);
            assert!(
                map.contains(&format!("[{key},")),
                "ui/src/lenses/mission/graph.ts's STATUS_ACTIONS map is missing scheduler \
                 STEP_LIFECYCLE_ACTIONS entry {key}: the graph lens would silently \
                 stop animating that step transition"
            );
        }
    }

    /// `review` and `create-mods` tasks grow at run time, so `interpret` alone mints 9. Why: #1512, #2310.
    #[tokio::test]
    #[serial_test::serial]
    async fn mission_graph_json_review_config_interpreted_shape() {
        darkmux_types::run_in_own_process!();
        let _guard = CrewDirGuard::new();
        let loaded = darkmux_crew::mission_config::load("review").expect("embedded review config loads");

        let params = darkmux_crew::mission_config::LaunchParams {
            phase_ids: std::collections::BTreeMap::new(),
            task_overrides: std::collections::BTreeMap::new(),
            step_config_overrides: std::collections::BTreeMap::new(),
            input_values: std::collections::BTreeMap::new(),
        };
        let (tasks, steps, _warnings) = darkmux_crew::mission_config::interpret(&loaded.config, &params)
            .expect("interpret succeeds against the embedded review config");

        let mission_id = "review-shape-mission";
        let phase_ids: Vec<String> = loaded.config.phases.iter().map(|p| p.id.clone()).collect();
        save_test_mission(&minimal_mission(mission_id, phase_ids.clone()));
        for phase_id in &phase_ids {
            save_test_phase(&minimal_phase(phase_id, mission_id));
        }
        for task in &tasks {
            darkmux_crew::lifecycle::save_task(mission_id, task).unwrap();
        }
        for step in steps.values() {
            darkmux_crew::lifecycle::save_step(mission_id, &tasks.iter().find(|t| t.id == step.task_id).unwrap().phase_id, step).unwrap();
        }

        let app = build_router_local(PathBuf::new());
        let response = app
            .oneshot(
                Request::builder()
                    .uri(format!("/mission/{mission_id}/graph.json"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["legacy"], false);

        let nodes = json["nodes"].as_array().unwrap();
        let count_kind = |kind: &str| nodes.iter().filter(|n| n["kind"] == kind).count();
        assert_eq!(count_kind("phase"), 5, "plan/review/summarize/create-mods/deliver: {nodes:?}");
        assert_eq!(
            count_kind("task"),
            9,
            "expected 7 plan tasks + summary + deliver: {nodes:?}"
        );
        assert_eq!(count_kind("step"), 0, "steps are rows now, not nodes (#1401): {nodes:?}");
        let total_step_rows: usize = nodes
            .iter()
            .filter(|n| n["kind"] == "task")
            .map(|n| n["steps"].as_array().map(|a| a.len()).unwrap_or(0))
            .sum();
        assert_eq!(
            total_step_rows,
            10,
            "plan + summary carry one row each, deliver carries two: {nodes:?}"
        );
        assert_eq!(tasks.len(), 9);
        assert_eq!(steps.len(), 10);

        // Launch-owned kinds are registered by the launcher, so their rows show the raw kind id. Why: #1402, #2310.
        let all_labels: Vec<String> = nodes
            .iter()
            .filter(|n| n["kind"] == "task")
            .flat_map(|n| n["steps"].as_array().cloned().unwrap_or_default())
            .filter_map(|row| row["label"].as_str().map(String::from))
            .collect();
        for expected in ["plan.sites", "dispatch.summary", "records.gather", "deliver.github_review"] {
            assert!(
                all_labels.iter().any(|l| l == expected),
                "expected a \"{expected}\" row label among {all_labels:?}"
            );
        }
    }

    /// Why: #1432.
    #[tokio::test]
    #[serial_test::serial]
    async fn mission_graph_json_backfills_completed_step_totals_from_flow_records() {
        darkmux_types::run_in_own_process!();
        use darkmux_crew::types::{NodeStatus, Step, Task};
        let _guard = CrewDirGuard::new();
        let mission_id = "backfill-mission";
        let phase_id = "p1";
        save_test_mission(&minimal_mission(mission_id, vec![phase_id.to_string()]));
        save_test_phase(&minimal_phase(phase_id, mission_id));

        let mk_task = |id: &str, step: &str| Task {
            repo_root: None,
            branch: None,
            run_on: darkmux_crew::types::default_run_on(),
            id: id.to_string(),
            phase_id: phase_id.to_string(),
            description: format!("task {id}"),
            display_name: None,
            step_ids: vec![step.to_string()],
            depends_on: Vec::new(),
            reads: Vec::new(),
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
        };
        let mk_step = |id: &str, status: NodeStatus| Step {
            id: id.to_string(),
            task_id: format!("{id}-task"),
            gate: None,
            kind: "dispatch.internal".to_string(),
            status,
            config: serde_json::Value::Null,
            started_ts: Some(now_unix()),
            completed_ts: if status == NodeStatus::Complete { Some(now_unix()) } else { None },
            output: None,
            stop_reason: None,
        };
        darkmux_crew::lifecycle::save_task(mission_id, &mk_task("ran-task", "ran-step")).unwrap();
        darkmux_crew::lifecycle::save_task(mission_id, &mk_task("idle-task", "idle-step")).unwrap();
        darkmux_crew::lifecycle::save_step(mission_id, phase_id, &mk_step("ran-step", NodeStatus::Complete)).unwrap();
        darkmux_crew::lifecycle::save_step(mission_id, phase_id, &mk_step("idle-step", NodeStatus::Planned)).unwrap();

        // Today's day stem: the backfill scans only the mission's lifetime window. Why: #1445.
        let flows = TempDir::new().unwrap();
        let complete = serde_json::json!({
            "action": "dispatch.complete",
            "session_id": format!("{mission_id}.step.ran-step"),
            "payload": { "total_tokens": 99999, "total_turns": 7 }
        });
        let usage = serde_json::json!({
            "action": "telemetry.tokens", "category": "telemetry", "source": "tokens",
            "session_id": format!("{mission_id}.step.ran-step"),
            "payload": { "call_kind": "turn", "token_source": "provider", "total_tokens": 12345 }
        });
        let today = crate::mission_graph::epoch_days_to_stem((now_unix() / 86400) as i64);
        std::fs::write(
            flows.path().join(format!("{today}.jsonl")),
            format!("{}\n{}\n", serde_json::to_string(&complete).unwrap(), serde_json::to_string(&usage).unwrap()),
        )
        .unwrap();

        let app = build_router_local(flows.path().to_path_buf());
        let response = app
            .oneshot(
                Request::builder()
                    .uri(format!("/mission/{mission_id}/graph.json"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let rows: Vec<serde_json::Value> = json["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|n| n["kind"] == "task")
            .flat_map(|n| n["steps"].as_array().cloned().unwrap_or_default())
            .collect();
        let ran = rows.iter().find(|r| r["id"] == "ran-step").expect("ran-step row");
        assert_eq!(ran["tokensFinal"], 12345, "completed step backfilled from flow records");
        assert_eq!(ran["turnsFinal"], 7);
        let idle = rows.iter().find(|r| r["id"] == "idle-step").expect("idle-step row");
        assert!(idle.get("tokensFinal").is_none(), "never-ran step has no backfill (honest absent)");
        assert!(idle.get("turnsFinal").is_none());
    }

    /// Why: #1432.
    #[tokio::test]
    #[serial_test::serial]
    async fn mission_graph_json_backfill_absent_when_no_flow_records() {
        darkmux_types::run_in_own_process!();
        use darkmux_crew::types::{NodeStatus, Step, Task};
        let _guard = CrewDirGuard::new();
        let mission_id = "no-records-mission";
        let phase_id = "p1";
        save_test_mission(&minimal_mission(mission_id, vec![phase_id.to_string()]));
        save_test_phase(&minimal_phase(phase_id, mission_id));
        let task = Task {
            repo_root: None,
            branch: None,
            run_on: darkmux_crew::types::default_run_on(),
            id: "t1".to_string(),
            phase_id: phase_id.to_string(),
            description: "t1".to_string(),
            display_name: None,
            step_ids: vec!["s1".to_string()],
            depends_on: Vec::new(),
            reads: Vec::new(),
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
        };
        darkmux_crew::lifecycle::save_task(mission_id, &task).unwrap();
        darkmux_crew::lifecycle::save_step(
            mission_id,
            phase_id,
            &Step {
                id: "s1".to_string(),
                task_id: "t1".to_string(),
                gate: None,
                kind: "dispatch.internal".to_string(),
                status: NodeStatus::Complete,
                config: serde_json::Value::Null,
                started_ts: Some(now_unix()),
                completed_ts: Some(now_unix()),
                output: None,
                stop_reason: None,
            },
        )
        .unwrap();

        let empty = TempDir::new().unwrap();
        let app = build_router_local(empty.path().to_path_buf());
        let response = app
            .oneshot(
                Request::builder()
                    .uri(format!("/mission/{mission_id}/graph.json"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let row = json["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|n| n["kind"] == "task")
            .flat_map(|n| n["steps"].as_array().cloned().unwrap_or_default())
            .find(|r| r["id"] == "s1")
            .expect("s1 row");
        assert!(row.get("tokensFinal").is_none(), "no flow records -> no backfill");
    }

    /// Review step ids repeat across missions, so a planned step must ignore a collided record. Why: #1488.
    #[tokio::test]
    #[serial_test::serial]
    async fn mission_graph_json_planned_step_shows_no_phantom_tokens_from_collided_record() {
        darkmux_types::run_in_own_process!();
        use darkmux_crew::types::{NodeStatus, Step, Task};
        let _guard = CrewDirGuard::new();
        let mission_id = "phantom-tokens-mission";
        let phase_id = "p1";
        save_test_mission(&minimal_mission(mission_id, vec![phase_id.to_string()]));
        save_test_phase(&minimal_phase(phase_id, mission_id));

        let task = Task {
            repo_root: None,
            branch: None,
            run_on: darkmux_crew::types::default_run_on(),
            id: "verify-task".to_string(),
            phase_id: phase_id.to_string(),
            description: "verify-task".to_string(),
            display_name: None,
            step_ids: vec!["review-verify-step".to_string()],
            depends_on: Vec::new(),
            reads: Vec::new(),
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
        };
        darkmux_crew::lifecycle::save_task(mission_id, &task).unwrap();
        darkmux_crew::lifecycle::save_step(
            mission_id,
            phase_id,
            &Step {
                id: "review-verify-step".to_string(),
                task_id: "verify-task".to_string(),
                gate: None,
                kind: "dispatch.map".to_string(),
                status: NodeStatus::Planned,
                config: serde_json::Value::Null,
                started_ts: None,
                completed_ts: None,
                output: None,
                stop_reason: None,
            },
        )
        .unwrap();

        let flows = TempDir::new().unwrap();
        let rec = serde_json::json!({
            "action": "dispatch.complete",
            "session_id": "step-review-verify-step",
            "payload": { "total_tokens": 46_832, "total_turns": 5 }
        });
        let today = crate::mission_graph::epoch_days_to_stem((now_unix() / 86400) as i64);
        std::fs::write(
            flows.path().join(format!("{today}.jsonl")),
            format!("{}\n", serde_json::to_string(&rec).unwrap()),
        )
        .unwrap();

        let app = build_router_local(flows.path().to_path_buf());
        let response = app
            .oneshot(
                Request::builder()
                    .uri(format!("/mission/{mission_id}/graph.json"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let row = json["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|n| n["kind"] == "task")
            .flat_map(|n| n["steps"].as_array().cloned().unwrap_or_default())
            .find(|r| r["id"] == "review-verify-step")
            .expect("review-verify-step row");
        assert_eq!(row["status"], "planned");
        assert!(row["startedTs"].is_null(), "planned step must have no startedTs");
        assert!(
            row.get("tokensFinal").is_none(),
            "a planned step must show no tokens even when a same-named record exists: {row:?}"
        );
        assert!(row.get("turnsFinal").is_none());
    }

    /// Why: #1914.
    mod fleet_snapshot_handoff {
        use super::*;
        use serial_test::serial;
        use std::io::Write;

        fn sample_records() -> Vec<serde_json::Value> {
            vec![serde_json::json!({
                "ts": "2026-08-20T00:00:00Z",
                "action": "dispatch.turn",
                "session_id": "snapshot-handoff-selftest-s1",
            })]
        }

        #[test]
        fn snapshot_round_trips_every_source_state() {
            let cases = vec![
                FleetRead { records: sample_records().into(), state: source_state::SourceState::Ok },
                FleetRead { records: FleetRecords::default(), state: source_state::SourceState::Off },
                FleetRead {
                    records: sample_records().into(),
                    state: source_state::SourceState::Stale {
                        age_ms: 4200,
                        detail: FLEET_READ_ERROR_DETAIL,
                    },
                },
                FleetRead {
                    records: FleetRecords::default(),
                    state: source_state::SourceState::Unavailable { detail: FLEET_READ_ERROR_DETAIL },
                },
            ];
            for read in cases {
                let file = write_fleet_snapshot_file(&read).expect("write snapshot");
                let back = read_fleet_snapshot_file(file.path()).expect("read snapshot back");
                assert_eq!(
                    back.records, read.records,
                    "records must round-trip for state {:?}",
                    read.state
                );
                assert_eq!(back.state, read.state, "state must round-trip exactly");
            }
        }

        #[test]
        fn missing_snapshot_file_reads_as_none() {
            let path = std::path::Path::new(
                "/nonexistent/darkmux-fleet-snapshot-handoff-selftest-missing.json",
            );
            assert!(read_fleet_snapshot_file(path).is_none());
        }

        #[test]
        fn malformed_snapshot_file_reads_as_none() {
            let mut file = tempfile::NamedTempFile::new().unwrap();
            file.write_all(b"not json").unwrap();
            assert!(read_fleet_snapshot_file(file.path()).is_none());
        }

        #[test]
        fn unknown_kind_reads_as_none() {
            let mut file = tempfile::NamedTempFile::new().unwrap();
            file.write_all(br#"{"kind":"from-the-future","age_ms":null,"records":[]}"#).unwrap();
            assert!(read_fleet_snapshot_file(file.path()).is_none());
        }

        /// The test build's config tier is empty, so `Ok` with the planted record can only be the snapshot.
        #[test]
        #[serial]
        fn fleet_records_for_runs_prefers_a_valid_snapshot_over_a_live_read() {
            unsafe {
                std::env::remove_var("DARKMUX_REDIS_URL");
            }
            let planted =
                FleetRead { records: sample_records().into(), state: source_state::SourceState::Ok };
            let file = write_fleet_snapshot_file(&planted).expect("write snapshot");
            unsafe {
                std::env::set_var(FLEET_SNAPSHOT_ENV_VAR, file.path());
            }

            let read = fleet_records_for_runs();

            unsafe {
                std::env::remove_var(FLEET_SNAPSHOT_ENV_VAR);
            }

            assert_eq!(read.state, source_state::SourceState::Ok);
            assert_eq!(read.records, planted.records);
        }

        #[test]
        #[serial]
        fn fleet_records_for_runs_falls_back_when_the_snapshot_file_is_missing() {
            unsafe {
                std::env::remove_var("DARKMUX_REDIS_URL");
            }
            unsafe {
                std::env::set_var(
                    FLEET_SNAPSHOT_ENV_VAR,
                    "/nonexistent/darkmux-fleet-snapshot-handoff-selftest-missing.json",
                );
            }

            let read = fleet_records_for_runs();

            unsafe {
                std::env::remove_var(FLEET_SNAPSHOT_ENV_VAR);
            }

            assert_eq!(
                read.state,
                source_state::SourceState::Off,
                "must fall back to the live (Off) path, not fabricate a result"
            );
            assert!(read.records.is_empty());
        }

        /// `#[ignore]`: needs a reachable Redis (`-- --ignored`). Why: #1914.
        #[test]
        #[ignore]
        fn fleet_snapshot_matches_a_live_read() {
            let Some(_url) =
                std::env::var("DARKMUX_REDIS_URL").ok().filter(|s| !s.trim().is_empty())
            else {
                eprintln!("DARKMUX_REDIS_URL unset — skipping live fleet snapshot proof");
                return;
            };
            let started = std::time::Instant::now();
            let live = super::fleet_flow_records();
            let live_elapsed = started.elapsed();
            eprintln!(
                "live fleet_flow_records(): {} records, state={:?}, {live_elapsed:?}",
                live.records.len(),
                live.state
            );

            let file = write_fleet_snapshot_file(&live).expect("write snapshot");
            unsafe {
                std::env::set_var(FLEET_SNAPSHOT_ENV_VAR, file.path());
            }
            let started = std::time::Instant::now();
            let via_snapshot = fleet_records_for_runs();
            let snapshot_elapsed = started.elapsed();
            unsafe {
                std::env::remove_var(FLEET_SNAPSHOT_ENV_VAR);
            }
            eprintln!(
                "fleet_records_for_runs() via snapshot: {} records, state={:?}, {snapshot_elapsed:?}",
                via_snapshot.records.len(),
                via_snapshot.state
            );

            assert_eq!(
                via_snapshot.records.len(),
                live.records.len(),
                "row count must match exactly — the handoff must not drop or duplicate rows"
            );
            assert_eq!(via_snapshot.records, live.records, "records must match byte-for-byte");
            assert_eq!(via_snapshot.state, live.state, "state must match exactly");
        }

        /// `#[ignore]`: needs a live Redis and `target/release/darkmux`. Why: #1914.
        #[test]
        #[ignore]
        fn fleet_snapshot_cli_end_to_end_matches_a_bare_invocation() {
            let Some(_url) =
                std::env::var("DARKMUX_REDIS_URL").ok().filter(|s| !s.trim().is_empty())
            else {
                eprintln!("DARKMUX_REDIS_URL unset — skipping the CLI end-to-end proof");
                return;
            };
            let bin = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/release/darkmux");
            if !bin.exists() {
                eprintln!(
                    "no release binary at {} — run `cargo build --release --bin darkmux` first; \
                     skipping the CLI end-to-end proof",
                    bin.display()
                );
                return;
            }

            fn run_list_json(
                bin: &std::path::Path,
                extra_env: Option<(&str, &std::path::Path)>,
            ) -> (std::time::Duration, serde_json::Value) {
                let mut cmd = std::process::Command::new(bin);
                cmd.args(["run", "list", "--json", "--limit", "10"]);
                if let Some((k, v)) = extra_env {
                    cmd.env(k, v);
                }
                let started = std::time::Instant::now();
                let out = cmd.output().expect("spawn darkmux run list --json");
                let elapsed = started.elapsed();
                assert!(
                    out.status.success(),
                    "darkmux run list --json exited {:?}; stderr: {}",
                    out.status.code(),
                    String::from_utf8_lossy(&out.stderr)
                );
                let json: serde_json::Value =
                    serde_json::from_slice(&out.stdout).expect("run list --json must be valid JSON");
                (elapsed, json)
            }

            let (bare_elapsed, bare_json) = run_list_json(&bin, None);
            eprintln!("bare `run list --json`: {bare_elapsed:?}");

            let read = super::fleet_flow_records();
            let file = write_fleet_snapshot_file(&read).expect("write snapshot");
            let (snapshot_elapsed, snapshot_json) =
                run_list_json(&bin, Some((FLEET_SNAPSHOT_ENV_VAR, file.path())));
            eprintln!("snapshot-backed `run list --json`: {snapshot_elapsed:?}");

            let extract_triples = |json: &serde_json::Value| -> Vec<(String, String, String)> {
                json["runs"]
                    .as_array()
                    .expect("run list --json always has a runs array")
                    .iter()
                    .map(|r| {
                        (
                            r["id"].as_str().unwrap_or_default().to_string(),
                            r["kind"].as_str().unwrap_or_default().to_string(),
                            r["status"].as_str().unwrap_or_default().to_string(),
                        )
                    })
                    .collect()
            };
            let bare_triples = extract_triples(&bare_json);
            let snapshot_triples = extract_triples(&snapshot_json);
            assert_eq!(
                snapshot_triples.len(),
                bare_triples.len(),
                "row count must match — the snapshot-backed invocation must not drop or add rows"
            );
            assert_eq!(
                snapshot_triples, bare_triples,
                "id/kind/status, in order, must match exactly between the two invocations"
            );
        }
    }

/// Scans tag spans, not lines: a soft-wrapped `<meta` once passed. The demo build injects it, one way.
/// Why: #2019, #2027.
#[test]
fn served_viewer_ships_no_static_source_meta() {
    const FORBIDDEN: &[&str] = &[
        "darkmux-flow-src",
        "darkmux-runs-src",
        "darkmux-lab-runs-src",
        "darkmux-missions-src",
        "darkmux-phases-src",
        "darkmux-panels-src",
        "darkmux-machine-src",
    ];

    let mut rest = NEXT_HTML;
    while let Some(open) = rest.find("<meta") {
        let after = &rest[open..];
        // An unterminated `<meta` is scanned to the end, so a missing `>` hides nothing.
        let span_end = after.find('>').map(|i| i + 1).unwrap_or(after.len());
        let span = &after[..span_end];
        for name in FORBIDDEN {
            assert!(
                !span.contains(name),
                "assets/next.html ships a static-source meta, which would put every \
                 daemon-served viewer into daemon-less mode and replay the demo's \
                 fictional fleet at real operators:\n  {}\n\
                 These belong ONLY in the generated docs/demo/index.html, injected \
                 by scripts/build-demo.sh.",
                span.trim()
            );
        }
        rest = &after[span_end..];
    }
}

/// Why: #2022.
#[test]
fn every_manifest_icon_has_a_route() {
    let manifest: serde_json::Value =
        serde_json::from_str(WEB_MANIFEST).expect("manifest.webmanifest must be valid JSON");
    let icons = manifest["icons"].as_array().expect("manifest declares an icons array");
    assert!(!icons.is_empty(), "a manifest with no icons is not a PWA");

    for icon in icons {
        let src = icon["src"].as_str().expect("every icon declares a src");
        assert!(
            ROUTED_ICON_PATHS.contains(&src),
            "manifest.webmanifest names {src}, which has no route in `app()`. Add the \
             include_bytes!, a handler and a `.route()` — or stop naming it here."
        );
    }
}

/// Independent of the router on purpose: derived from it, the check would compare it with itself.
#[cfg(test)]
const ROUTED_ICON_PATHS: &[&str] = &[
    "/icon-192.png",
    "/favicon-32.png",
    "/favicon-16.png",
    "/icon-512.png",
    "/icon-512-maskable.png",
    "/apple-touch-icon.png",
];


#[test]
fn for_each_flow_record_in_day_range_bounds_to_the_window_days() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("2026-01-01.jsonl"), "{\"action\":\"a\",\"ts\":\"2026-01-01T00:00:00Z\"}\n").unwrap();
    fs::write(tmp.path().join("2026-01-02.jsonl"), "{\"action\":\"b\",\"ts\":\"2026-01-02T00:00:00Z\"}\n").unwrap();
    fs::write(tmp.path().join("2026-01-03.jsonl"), "{\"action\":\"c\",\"ts\":\"2026-01-03T00:00:00Z\"}\n").unwrap();

    let mut seen_dates: std::collections::HashSet<String> = std::collections::HashSet::new();
    let files_scanned = for_each_flow_record_in_day_range(tmp.path(), "2026-01-02", "2026-01-02", |date, _v| {
        seen_dates.insert(date.to_string());
        std::ops::ControlFlow::Continue(())
    });
    assert_eq!(
        seen_dates,
        std::collections::HashSet::from(["2026-01-02".to_string()]),
        "only the middle day's file is walked"
    );
    assert_eq!(files_scanned, 1, "exactly one day file falls in the window");
}

#[test]
fn for_each_flow_record_in_day_range_spans_a_midnight_boundary() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("2026-01-01.jsonl"), "{\"action\":\"a\",\"ts\":\"2026-01-01T23:59:00Z\"}\n").unwrap();
    fs::write(tmp.path().join("2026-01-02.jsonl"), "{\"action\":\"b\",\"ts\":\"2026-01-02T00:01:00Z\"}\n").unwrap();
    fs::write(tmp.path().join("2026-01-03.jsonl"), "{\"action\":\"c\",\"ts\":\"2026-01-03T00:00:00Z\"}\n").unwrap();

    let mut seen_dates: Vec<String> = Vec::new();
    let files_scanned = for_each_flow_record_in_day_range(tmp.path(), "2026-01-01", "2026-01-02", |date, _v| {
        seen_dates.push(date.to_string());
        std::ops::ControlFlow::Continue(())
    });
    seen_dates.sort();
    assert_eq!(
        seen_dates,
        vec!["2026-01-01".to_string(), "2026-01-02".to_string()],
        "a window spanning midnight opens exactly the two overlapping day files, never the third"
    );
    assert_eq!(files_scanned, 2);
}

/// Why: #3988.
#[test]
fn for_each_flow_record_in_day_range_reads_past_an_undecodable_line_and_stops_when_told() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("2026-01-01.jsonl"), b"{\"action\":\"a\"}\n\xff\xfe\n\n{\"action\":\"b\"}\n{\"action\":\"c\"}\n").unwrap();
    fs::write(tmp.path().join("2026-01-02.jsonl"), "{\"action\":\"d\"}\n").unwrap();
    let walk = |last: &str| {
        let mut seen = String::new();
        let files = for_each_flow_record_in_day_range(tmp.path(), "2026-01-01", "2026-01-02", |_date, v| {
            seen.push_str(v["action"].as_str().unwrap());
            if seen.ends_with(last) { std::ops::ControlFlow::Break(()) } else { std::ops::ControlFlow::Continue(()) }
        });
        (seen, files)
    };
    assert_eq!(walk("never"), ("abcd".to_string(), 2));
    assert_eq!(walk("b"), ("ab".to_string(), 2), "a break ends the walk, the next day's file included");
}

#[test]
fn for_each_flow_record_in_day_range_skips_the_schema_header_line() {
    let tmp = TempDir::new().unwrap();
    fs::write(
        tmp.path().join("2026-01-01.jsonl"),
        "{\"_type\":\"schema\",\"version\":\"1.0.0\"}\n{\"action\":\"a\",\"ts\":\"2026-01-01T00:00:00Z\"}\n",
    )
    .unwrap();

    let mut count = 0;
    for_each_flow_record_in_day_range(tmp.path(), "2026-01-01", "2026-01-01", |_date, _v| {
        count += 1;
        std::ops::ControlFlow::Continue(())
    });
    assert_eq!(count, 1, "the schema header must not be visited as a record");
}


#[test]
fn join_host_samples_pulls_in_window_machine_telemetry_and_drops_out_of_window() {
    let tmp = TempDir::new().unwrap();
    let day = "2026-01-01";
    let in_window = serde_json::json!({
        "ts": "2026-01-01T00:00:05Z",
        "action": "machine.telemetry",
        "machine_uid": "m-1",
        "payload": {"cpu": 42},
    });
    let out_of_window = serde_json::json!({
        "ts": "2026-01-01T00:05:00Z",
        "action": "machine.telemetry",
        "machine_uid": "m-1",
        "payload": {"cpu": 99},
    });
    let other_machine = serde_json::json!({
        "ts": "2026-01-01T00:00:06Z",
        "action": "machine.telemetry",
        "machine_uid": "m-2",
        "payload": {"cpu": 7},
    });
    let contents = format!("{in_window}\n{out_of_window}\n{other_machine}\n");
    fs::write(tmp.path().join(format!("{day}.jsonl")), contents).unwrap();

    let mut records = vec![
        serde_json::json!({
            "ts": "2026-01-01T00:00:00Z",
            "action": "dispatch.start",
            "session_id": "s-1",
            "machine_uid": "m-1",
        }),
        serde_json::json!({
            "ts": "2026-01-01T00:00:10Z",
            "action": "dispatch.complete",
            "session_id": "s-1",
            "machine_uid": "m-1",
        }),
    ];
    let stats = join_host_samples_into_session_records(tmp.path(), &[], &mut records, 0);

    let telemetry: Vec<&serde_json::Value> =
        records.iter().filter(|r| r["action"] == "machine.telemetry").collect();
    assert_eq!(telemetry.len(), 1, "exactly the in-window, same-machine sample joins: {records:#?}");
    assert_eq!(telemetry[0]["payload"]["cpu"], serde_json::json!(42));
    assert_eq!(stats.days_scanned, 1, "the run's whole window sits in one day file");
}

// Why: #2413.
#[test]
fn join_host_samples_joins_between_a_sessions_dispatch_bookends() {
    let tmp = TempDir::new().unwrap();
    let day = "2026-01-01";
    let in_window = serde_json::json!({
        "ts": "2026-01-01T00:00:05Z",
        "action": "machine.telemetry",
        "machine_uid": "m-1",
        "payload": {"cpu": 42},
    });
    let out_of_window = serde_json::json!({
        "ts": "2026-01-01T00:05:00Z",
        "action": "machine.telemetry",
        "machine_uid": "m-1",
        "payload": {"cpu": 99},
    });
    let other_machine = serde_json::json!({
        "ts": "2026-01-01T00:00:06Z",
        "action": "machine.telemetry",
        "machine_uid": "m-2",
        "payload": {"cpu": 7},
    });
    let contents = format!("{in_window}\n{out_of_window}\n{other_machine}\n");
    fs::write(tmp.path().join(format!("{day}.jsonl")), contents).unwrap();

    let mut records = vec![
        serde_json::json!({
            "ts": "2026-01-01T00:00:00Z",
            "action": "dispatch.start",
            "session_id": "s-1",
            "machine_uid": "m-1",
        }),
        serde_json::json!({
            "ts": "2026-01-01T00:00:10Z",
            "action": "dispatch.complete",
            "session_id": "s-1",
            "machine_uid": "m-1",
        }),
    ];
    join_host_samples_into_session_records(tmp.path(), &[], &mut records, 0);

    let telemetry: Vec<&serde_json::Value> =
        records.iter().filter(|r| r["action"] == "machine.telemetry").collect();
    assert_eq!(telemetry.len(), 1, "exactly the in-window, same-machine sample joins: {records:#?}");
    assert_eq!(telemetry[0]["payload"]["cpu"], serde_json::json!(42));
}

#[test]
fn join_host_samples_is_a_noop_when_the_session_carries_no_machine_uid() {
    let tmp = TempDir::new().unwrap();
    let mut records = vec![serde_json::json!({
        "ts": "2026-01-01T00:00:00Z",
        "action": "dispatch.start",
        "session_id": "s-1",
    })];
    let before = records.clone();
    join_host_samples_into_session_records(tmp.path(), &[], &mut records, 0);
    assert_eq!(records, before, "no machine_uid on any session record — nothing to join against");
}

#[test]
fn join_host_samples_windows_against_the_start_records_machine_not_just_the_first_seen() {
    let tmp = TempDir::new().unwrap();
    let day = "2026-01-01";
    let contents = format!(
        "{}\n{}\n",
        serde_json::json!({
            "ts": "2026-01-01T00:00:05Z", "action": "machine.telemetry",
            "machine_uid": "m-real", "payload": {"cpu": 42},
        }),
        serde_json::json!({
            "ts": "2026-01-01T00:00:05Z", "action": "machine.telemetry",
            "machine_uid": "m-other", "payload": {"cpu": 99},
        }),
    );
    fs::write(tmp.path().join(format!("{day}.jsonl")), contents).unwrap();

    let mut records = vec![
        serde_json::json!({
            "ts": "2026-01-01T00:00:00Z",
            "action": "operator.note",
            "session_id": "s-1",
            "machine_uid": "m-other",
        }),
        serde_json::json!({
            "ts": "2026-01-01T00:00:01Z",
            "action": "dispatch.start",
            "session_id": "s-1",
            "machine_uid": "m-real",
        }),
        serde_json::json!({
            "ts": "2026-01-01T00:00:10Z",
            "action": "dispatch.complete",
            "session_id": "s-1",
            "machine_uid": "m-real",
        }),
    ];
    join_host_samples_into_session_records(tmp.path(), &[], &mut records, 0);

    let telemetry: Vec<&serde_json::Value> =
        records.iter().filter(|r| r["action"] == "machine.telemetry").collect();
    assert_eq!(telemetry.len(), 1, "only the START record's own machine's sample joins: {records:#?}");
    assert_eq!(telemetry[0]["machine_uid"], "m-real");
}

/// Serial, budget pinned: every assertion is measured against `stale_after_ms()`. Why: #2698.
#[test]
#[serial_test::serial]
fn join_host_samples_grants_the_grace_window_when_the_run_is_still_recent_at_request_time() {
    let _budget = darkmux_types::test_isolation::InactivityBudget::seconds(600);
    // Why: #2413.
    let tmp = TempDir::new().unwrap();
    let day = "2026-01-01";
    let soon_after = serde_json::json!({
        "ts": "2026-01-01T00:00:40Z",
        "action": "machine.telemetry",
        "machine_uid": "m-1",
        "payload": {"cpu": 11},
    });
    let long_after = serde_json::json!({
        "ts": "2026-01-02T12:00:00Z",
        "action": "machine.telemetry",
        "machine_uid": "m-1",
        "payload": {"cpu": 22},
    });
    let contents = format!("{soon_after}\n{long_after}\n");
    fs::write(tmp.path().join(format!("{day}.jsonl")), contents).unwrap();

    let mut records = vec![
        serde_json::json!({
            "ts": "2026-01-01T00:00:00Z",
            "action": "dispatch.start",
            "session_id": "s-open",
            "machine_uid": "m-1",
        }),
        serde_json::json!({
            "ts": "2026-01-01T00:00:30Z",
            "action": "dispatch.turn.heartbeat",
            "session_id": "s-open",
            "machine_uid": "m-1",
        }),
    ];
    let last_own_ms = super::runs::parse_flow_ts("2026-01-01T00:00:30Z").unwrap() * 1000;
    let now_ms = last_own_ms + 5_000;
    join_host_samples_into_session_records(tmp.path(), &[], &mut records, now_ms);

    let telemetry: Vec<&serde_json::Value> =
        records.iter().filter(|r| r["action"] == "machine.telemetry").collect();
    assert_eq!(telemetry.len(), 1, "only the sample within the staleness allowance joins: {records:#?}");
    assert_eq!(telemetry[0]["payload"]["cpu"], serde_json::json!(11));
}

/// Why: #2698.
#[test]
#[serial_test::serial]
fn join_host_samples_hard_clamps_when_the_run_is_already_stale_at_request_time() {
    let _budget = darkmux_types::test_isolation::InactivityBudget::seconds(600);
    let tmp = TempDir::new().unwrap();
    let day = "2026-01-01";
    let soon_after = serde_json::json!({
        "ts": "2026-01-01T00:00:40Z",
        "action": "machine.telemetry",
        "machine_uid": "m-1",
        "payload": {"cpu": 11},
    });
    let contents = format!("{soon_after}\n");
    fs::write(tmp.path().join(format!("{day}.jsonl")), contents).unwrap();

    let mut records = vec![
        serde_json::json!({
            "ts": "2026-01-01T00:00:00Z",
            "action": "dispatch.start",
            "session_id": "s-open",
            "machine_uid": "m-1",
        }),
        serde_json::json!({
            "ts": "2026-01-01T00:00:30Z",
            "action": "dispatch.turn.heartbeat",
            "session_id": "s-open",
            "machine_uid": "m-1",
        }),
    ];
    let last_own_ms = super::runs::parse_flow_ts("2026-01-01T00:00:30Z").unwrap() * 1000;
    let now_ms = last_own_ms + 24 * 60 * 60 * 1000;
    join_host_samples_into_session_records(tmp.path(), &[], &mut records, now_ms);

    let telemetry: Vec<&serde_json::Value> =
        records.iter().filter(|r| r["action"] == "machine.telemetry").collect();
    assert!(
        telemetry.is_empty(),
        "a run already stale at request time must not absorb ANY later sample: {records:#?}"
    );
}

#[test]
fn join_host_samples_bounds_the_local_scan_to_the_runs_own_day_range() {
    let tmp = TempDir::new().unwrap();
    fs::write(
        tmp.path().join("2026-01-01.jsonl"),
        format!(
            "{}\n",
            serde_json::json!({
                "ts": "2026-01-01T12:00:00Z", "action": "machine.telemetry",
                "machine_uid": "m-1", "payload": {"cpu": 1},
            })
        ),
    )
    .unwrap();
    fs::write(
        tmp.path().join("2026-01-02.jsonl"),
        format!(
            "{}\n",
            serde_json::json!({
                "ts": "2026-01-02T00:00:05Z", "action": "machine.telemetry",
                "machine_uid": "m-1", "payload": {"cpu": 2},
            })
        ),
    )
    .unwrap();
    fs::write(
        tmp.path().join("2026-01-03.jsonl"),
        format!(
            "{}\n",
            serde_json::json!({
                "ts": "2026-01-03T12:00:00Z", "action": "machine.telemetry",
                "machine_uid": "m-1", "payload": {"cpu": 3},
            })
        ),
    )
    .unwrap();

    let mut records = vec![
        serde_json::json!({
            "ts": "2026-01-02T00:00:00Z", "action": "dispatch.start",
            "session_id": "s-1", "machine_uid": "m-1",
        }),
        serde_json::json!({
            "ts": "2026-01-02T00:00:10Z", "action": "dispatch.complete",
            "session_id": "s-1", "machine_uid": "m-1",
        }),
    ];
    let stats = join_host_samples_into_session_records(tmp.path(), &[], &mut records, 0);

    let telemetry: Vec<&serde_json::Value> =
        records.iter().filter(|r| r["action"] == "machine.telemetry").collect();
    assert_eq!(telemetry.len(), 1, "only the middle day's in-window sample joins: {records:#?}");
    assert_eq!(telemetry[0]["payload"]["cpu"], serde_json::json!(2));
    assert_eq!(stats.days_scanned, 1, "only the one day file the run's window falls in was opened");
}

#[test]
fn join_host_samples_scans_both_days_when_the_run_spans_midnight() {
    let tmp = TempDir::new().unwrap();
    fs::write(
        tmp.path().join("2026-01-01.jsonl"),
        format!(
            "{}\n",
            serde_json::json!({
                "ts": "2026-01-01T23:59:30Z", "action": "machine.telemetry",
                "machine_uid": "m-1", "payload": {"cpu": 1},
            })
        ),
    )
    .unwrap();
    fs::write(
        tmp.path().join("2026-01-02.jsonl"),
        format!(
            "{}\n",
            serde_json::json!({
                "ts": "2026-01-02T00:00:05Z", "action": "machine.telemetry",
                "machine_uid": "m-1", "payload": {"cpu": 2},
            })
        ),
    )
    .unwrap();

    let mut records = vec![
        serde_json::json!({
            "ts": "2026-01-01T23:59:00Z", "action": "dispatch.start",
            "session_id": "s-1", "machine_uid": "m-1",
        }),
        serde_json::json!({
            "ts": "2026-01-02T00:00:10Z", "action": "dispatch.complete",
            "session_id": "s-1", "machine_uid": "m-1",
        }),
    ];
    let stats = join_host_samples_into_session_records(tmp.path(), &[], &mut records, 0);

    let telemetry: Vec<&serde_json::Value> =
        records.iter().filter(|r| r["action"] == "machine.telemetry").collect();
    assert_eq!(telemetry.len(), 2, "a run spanning midnight joins samples from both days: {records:#?}");
    assert_eq!(stats.days_scanned, 2, "the run's window spans exactly the two overlapping day files");
}

/// Why: #2476.
#[test]
#[serial_test::serial]
fn reap_dispatch_children_on_shutdown_kills_a_real_registered_child() {
    // Its own process: it raises the process-wide interrupt flag. Why: #3100.
    darkmux_types::run_in_own_process!();
    darkmux_types::child_registry::reset_for_test();
    darkmux_types::interrupt::reset_for_test();

    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawning a real sleep child to register");
    let pid = child.id();
    darkmux_types::child_registry::register(pid);

    assert!(
        !darkmux_types::interrupt::is_set(),
        "must start unset for this test's own post-call assertion to mean anything"
    );

    reap_dispatch_children_on_shutdown();

    assert!(
        darkmux_types::interrupt::is_set(),
        "reap_dispatch_children_on_shutdown must mark_interrupted() so dispatch_internal.rs's \
         own post-wait kill_dispatch_sandbox check can fire — kill_all alone only kills the \
         `docker run` CLIENT pid, never the container itself"
    );

    let status = child.wait().expect("reaping the (now-signaled) sleep child");
    assert!(!status.success(), "a SIGKILLed child must not report success: {status:?}");

    darkmux_types::child_registry::reset_for_test();
    darkmux_types::interrupt::reset_for_test();
}

// Why: #2765.
mod serve_listen_addr {

    #[serial_test::serial]
    #[test]
    fn an_explicit_port_flag_beats_the_config_tier() {
        let k = "DARKMUX_SERVE_PORT";
        let prev = std::env::var(k).ok();
        unsafe { std::env::set_var(k, "8799") };
        let (port, _) = crate::resolve_listen_addr(Some(9000), None);
        assert_eq!(port, 9000, "the flag the operator typed wins over every tier below it");
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    /// With no flag the config tier is reachable: a clap default made every flag look explicit. Why: #2765.
    #[serial_test::serial]
    #[test]
    fn an_absent_port_flag_falls_through_to_the_configured_value() {
        let kp = "DARKMUX_SERVE_PORT";
        let kb = "DARKMUX_SERVE_BIND";
        let prev_p = std::env::var(kp).ok();
        let prev_b = std::env::var(kb).ok();
        unsafe {
            std::env::set_var(kp, "8799");
            std::env::set_var(kb, "0.0.0.0");
        }
        let (port, bind) = crate::resolve_listen_addr(None, None);
        assert_eq!(port, 8799);
        assert_eq!(bind, "0.0.0.0");
        assert_eq!(darkmux_types::config_access::serve_client_addr(), "127.0.0.1:8799");
        unsafe {
            match prev_p {
                Some(v) => std::env::set_var(kp, v),
                None => std::env::remove_var(kp),
            }
            match prev_b {
                Some(v) => std::env::set_var(kb, v),
                None => std::env::remove_var(kb),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn no_flag_and_no_config_still_lands_on_the_documented_built_in() {
        let kp = "DARKMUX_SERVE_PORT";
        let kb = "DARKMUX_SERVE_BIND";
        let prev_p = std::env::var(kp).ok();
        let prev_b = std::env::var(kb).ok();
        unsafe {
            std::env::remove_var(kp);
            std::env::remove_var(kb);
        }
        assert_eq!(crate::resolve_listen_addr(None, None), (8765, "127.0.0.1".to_string()));
        unsafe {
            match prev_p {
                Some(v) => std::env::set_var(kp, v),
                None => std::env::remove_var(kp),
            }
            match prev_b {
                Some(v) => std::env::set_var(kb, v),
                None => std::env::remove_var(kb),
            }
        }
    }

    /// Why: #2782.
    #[serial_test::serial]
    #[test]
    fn a_bind_failure_names_the_address_it_failed_on() {
        let squatter = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = squatter.local_addr().unwrap().port();
        let home = tempfile::tempdir().unwrap();
        let kh = "DARKMUX_HOME";
        let prev_h = std::env::var(kh).ok();
        unsafe { std::env::set_var(kh, home.path()) };
        let err = crate::run(
            port,
            "127.0.0.1".to_string(),
            home.path().join("flows"),
            None,
        )
        .expect_err("binding an already-bound port must fail");
        unsafe {
            match prev_h {
                Some(v) => std::env::set_var(kh, v),
                None => std::env::remove_var(kh),
            }
        }
        let chain = format!("{err:#}");
        assert!(
            chain.contains(&format!("127.0.0.1:{port}")),
            "names the address it failed on: {chain}"
        );
        assert!(
            chain.contains("serve address"),
            "points at the row that prints the resolved value: {chain}"
        );
        assert!(
            chain.contains("in use") || chain.contains("os error 48"),
            "keeps the underlying io::Error: {chain}"
        );
    }
}

mod fleet_cache_wall_clock {
    use super::*;
    use std::time::{Duration, SystemTime};

    #[test]
    fn wall_clock_cache_is_fresh_within_ttl() {
        let captured = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let now = captured + Duration::from_millis(500);
        assert!(wall_clock_cache_is_fresh(captured, now, Duration::from_secs(2)));
    }

    #[test]
    fn fleet_cache_is_stale_after_ttl_of_pure_awake_time() {
        let captured = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let now = captured + Duration::from_secs(3);
        assert!(!wall_clock_cache_is_fresh(captured, now, Duration::from_secs(2)));
    }

    /// `Instant` does not advance across a host sleep, so the cache is wall-clock. Why: #2479.
    #[test]
    fn fleet_cache_is_stale_after_a_simulated_multi_hour_sleep_gap() {
        let captured = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let now = captured + Duration::from_secs(4 * 3600);
        assert!(!wall_clock_cache_is_fresh(captured, now, Duration::from_secs(2)));
    }

    #[test]
    fn fleet_cache_backward_clock_jump_is_treated_as_not_fresh() {
        let captured = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let now = captured - Duration::from_secs(60);
        assert!(
            !wall_clock_cache_is_fresh(captured, now, Duration::from_secs(2)),
            "a clock that just stepped backward must not also be trusted to vouch for the cache"
        );
    }

    #[test]
    fn wall_clock_age_ms_reports_the_real_wall_clock_gap() {
        let captured = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let now = captured + Duration::from_secs(4 * 3600);
        assert_eq!(wall_clock_age_ms_at(captured, now), 4 * 3600 * 1000);
    }

    #[test]
    fn wall_clock_age_ms_fails_loud_not_falsely_fresh_on_backward_jump() {
        let captured = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let now = captured - Duration::from_secs(60);
        assert_eq!(
            wall_clock_age_ms_at(captured, now),
            u64::MAX,
            "a backward clock jump must report maximally stale, never 0 — reporting 0 would \
             silently UNDER-report how old the snapshot actually is, the same failure class \
             this audit exists to close"
        );
    }
    /// Serial: `history_uids`' one cache slot is process-global. Why: #2796, #2768.
    #[test]
    #[serial_test::serial]
    fn roster_uids_are_backfilled_from_flow_history_when_the_entry_declares_none() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("2026-06-10.jsonl"),
            concat!(
                r#"{"machine_id":"laptop","machine_uid":"UID-A","action":"x"}"#,
                "\n",
                r#"{"machine_id":"MacBook-Pro","machine_uid":"UID-A","action":"x"}"#,
                "\n",
                r#"{"machine_id":"m1-max-32gb-studio","machine_uid":"UID-B","action":"x"}"#,
                "\n",
                r#"{"machine_id":"no-uid-anywhere","action":"x"}"#,
                "\n",
            ),
        )
        .unwrap();

        let mut machines = vec![
            darkmux_fleet::MachineEntry {
                id: "laptop".into(),
                address: "127.0.0.1:8765".into(),
                description: None,
                added_unix_ms: 1,
                machine_uid: None,
                loopback_intended: false,
                node_id: None,
                current_name: None,
                extras: Default::default(),
            },
            darkmux_fleet::MachineEntry {
                id: "studio".into(),
                address: "studio:8765".into(),
                description: None,
                added_unix_ms: 2,
                machine_uid: Some("DECLARED-WINS".into()),
                loopback_intended: false,
                node_id: None,
                current_name: None,
                extras: Default::default(),
            },
            darkmux_fleet::MachineEntry {
                id: "no-uid-anywhere".into(),
                address: "nowhere:8765".into(),
                description: None,
                added_unix_ms: 3,
                machine_uid: None,
                loopback_intended: false,
                node_id: None,
                current_name: None,
                extras: Default::default(),
            },
        ];

        super::backfill_roster_machine_uids(&mut machines, tmp.path());

        assert_eq!(
            machines[0].machine_uid.as_deref(),
            Some("UID-A"),
            "an undeclared entry must take the uid its own name carried in history"
        );
        assert_eq!(
            machines[1].machine_uid.as_deref(),
            Some("DECLARED-WINS"),
            "a declared uid is the operator's and is never replaced by an inferred one"
        );
        assert_eq!(
            machines[2].machine_uid, None,
            "a name that never appeared with a uid stays unresolved rather than guessing"
        );
    }

    /// Serial: it replaces `history_uids`' one process-global cache slot.
    #[test]
    #[serial_test::serial]
    fn roster_backfill_reads_a_spaced_archive_like_its_dotted_twin() {
        let backfill = |action: &str| {
            let tmp = TempDir::new().unwrap();
            fs::write(
                tmp.path().join("2026-05-14.jsonl"),
                format!("{{\"action\":\"{action}\",\"machine_id\":\"laptop\",\"machine_uid\":\"00000000-0000-4000-8000-000000000001\"}}\n"),
            )
            .unwrap();
            let mut machines = vec![darkmux_fleet::MachineEntry {
                id: "laptop".into(),
                address: "laptop:8765".into(),
                description: None,
                added_unix_ms: 1,
                machine_uid: None,
                loopback_intended: false,
                node_id: None,
                current_name: None,
                extras: Default::default(),
            }];
            super::backfill_roster_machine_uids(&mut machines, tmp.path());
            machines[0].machine_uid.clone()
        };
        // flow-action-guard:allow-start — an old spelling is this test's input
        assert_eq!(backfill("dispatch start"), Some("00000000-0000-4000-8000-000000000001".to_string()));
        assert_eq!(backfill("dispatch start"), backfill("dispatch.start"));
        // flow-action-guard:allow-end
    }

    /// Serial with every test that reaches the daemon's one index slot.
    #[test]
    #[serial_test::serial]
    fn a_uid_pairing_written_after_a_read_is_seen_on_the_next() {
        let tmp = TempDir::new().unwrap();
        let day = tmp.path().join("2026-09-30.jsonl");
        let pair = |id: &str, uid: &str| format!("{{\"action\":\"dispatch.start\",\"machine_id\":\"{id}\",\"machine_uid\":\"{uid}\"}}\n");
        let entry = |id: &str| darkmux_fleet::MachineEntry {
            id: id.into(),
            address: format!("{id}:8765"),
            description: None,
            added_unix_ms: 1,
            machine_uid: None,
            loopback_intended: false,
            node_id: None,
            current_name: None,
            extras: Default::default(),
        };
        let uid_of = |id: &str| {
            let mut m = vec![entry(id)];
            let filled = super::backfill_roster_machine_uids(&mut m, tmp.path());
            (m[0].machine_uid.clone(), filled.contains(id))
        };
        fs::write(&day, pair("laptop", "UID-L")).unwrap();
        assert_eq!(uid_of("laptop"), (Some("UID-L".into()), true), "a filled uid says so");
        assert_eq!(uid_of("studio"), (None, false));
        let mut f = fs::OpenOptions::new().append(true).open(&day).unwrap();
        std::io::Write::write_all(&mut f, pair("studio", "UID-S").as_bytes()).unwrap();
        assert_eq!(uid_of("studio"), (Some("UID-S".into()), true), "the new pairing is read at once");
        fs::write(tmp.path().join("2026-10-01.jsonl"), pair("laptop", "UID-LATER")).unwrap();
        assert_eq!(uid_of("laptop").0.as_deref(), Some("UID-L"));
    }
}

/// Why: #3122.
mod flow_stream_ends_with_its_records {
    use super::super::records_then_live;
    use axum::response::sse::Event;
    use futures::stream::{self, StreamExt};

    #[tokio::test]
    async fn the_response_ends_when_the_record_source_ends_though_the_live_channel_is_open() {
        let records = stream::iter(vec![Ok(Event::default().data("a")), Ok(Event::default().data("stream.error"))]).boxed();
        let live = stream::pending().boxed();
        let all = tokio::time::timeout(std::time::Duration::from_secs(2), records_then_live(records, live).collect::<Vec<_>>())
            .await
            .expect("the response ends once its records do");
        assert_eq!(all.len(), 2, "every record is delivered before the end");
    }

    #[tokio::test]
    async fn the_redis_path_ends_when_the_hub_tail_ends_though_the_local_tail_is_open() {
        let hub = stream::iter(vec!["a".to_string(), "stream.error".to_string()]).boxed();
        let local = stream::pending().boxed();
        let all = tokio::time::timeout(std::time::Duration::from_secs(2), super::super::hub_then_local(hub, local).collect::<Vec<_>>())
            .await
            .expect("the lines end once the hub's do");
        assert_eq!(all, ["a", "stream.error"]);
        let local = stream::iter(vec!["beat".to_string()]).boxed();
        let first = tokio::time::timeout(std::time::Duration::from_secs(2), super::super::hub_then_local(stream::pending().boxed(), local).next()).await;
        assert_eq!(first.ok().flatten().as_deref(), Some("beat"), "a local line arrives while the hub tail is open");
    }

    #[tokio::test]
    async fn live_samples_still_flow_while_records_do() {
        let records = stream::pending().boxed();
        let live = stream::iter(vec![Ok(Event::default().event("live").data("s"))]).boxed();
        let first = tokio::time::timeout(std::time::Duration::from_secs(2), records_then_live(records, live).next()).await;
        assert!(matches!(first, Ok(Some(Ok(_)))), "a live sample arrives while the record source is open");
    }
}
