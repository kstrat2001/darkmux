//! (#2855) Each test pins a wrong number that was once published. Why: #2859.

use super::*;

fn bounds_json(overrides: serde_json::Value) -> serde_json::Value {
    let mut bounds = serde_json::json!({
        "max_tokens_per_call": {"value": null, "source": "built-in"},
        "inactivity_timeout_seconds": {"value": 600, "source": "built-in"},
        "max_turns": {"value": null, "source": "built-in"},
        "max_tokens": {"value": null, "source": "built-in"},
    });
    for (k, v) in overrides.as_object().expect("an object of knobs") {
        bounds[k] = v.clone();
    }
    bounds
}

fn line(v: serde_json::Value) -> String {
    format!("{v}\n")
}

fn completed(seq: u64, ct: Option<u64>, rt: u64) -> String {
    line(serde_json::json!({
        "type": "model.completed", "seq": seq,
        "usage": {"completion_tokens": ct, "reasoning_tokens": rt}
    }))
}

fn stream(seq: u64, t0: u64, t1: Option<u64>) -> String {
    let mut s = line(serde_json::json!({
        "type": "model.streaming.start", "seq": seq, "ts": t0
    }));
    if let Some(t1) = t1 {
        s.push_str(&line(serde_json::json!({
            "type": "model.streaming.end", "seq": seq, "ts": t1
        })));
    }
    s
}

fn run_fold(traj: &str, wall_ms: u64) -> darkmux_trajectory::TrajectoryFold {
    let start = line(serde_json::json!({"type": "dispatch.start", "ts": 1_000_000u64, "model": "test-model"}));
    let end = line(serde_json::json!({
        "type": "dispatch.complete", "ts": 1_000_000 + wall_ms, "result": "stop", "wall_ms": wall_ms
    }));
    darkmux_trajectory::TrajectoryFold::from_lines(&format!("{start}{traj}{end}"))
}

fn stats(traj: &str, wall_ms: u64) -> RunStats {
    derive_stats("t".into(), &run_fold(traj, wall_ms), FlowFacts::default(), None, None)
}


/// Why: #2859.
#[test]
fn usage_frames_accumulate_within_one_turn_and_are_not_assigned() {
    let traj = format!(
        "{}{}{}{}",
        stream(1, 0, Some(10_000)),
        completed(1, Some(237), 10),
        completed(1, Some(1_488), 20),
        completed(1, Some(1_881), 30),
    );
    let s = stats(&traj, 20_000);
    assert_eq!(s.completion_tokens, 3_606, "sum, not the last frame (1,881)");
    assert_eq!(s.reasoning_tokens, 60);
}


/// Why: #3017.
#[test]
fn calls_that_reported_no_usage_are_counted_so_the_totals_read_as_a_lower_bound() {
    let partly = format!(
        "{}{}{}{}",
        stream(1, 0, Some(10_000)),
        completed(1, Some(500), 0),
        stream(2, 10_000, Some(20_000)),
        completed(2, None, 0),
    );
    let s = stats(&partly, 20_000);
    assert_eq!(s.completion_tokens, 500, "the unreported call adds nothing");
    assert_eq!(s.calls_unreported, 1);
    assert!(s.unreconciled().contains(&"some model calls reported no usage; the token totals are a lower bound"));

    let whole = format!("{}{}", stream(1, 0, Some(10_000)), completed(1, Some(500), 0));
    let s = stats(&whole, 10_000);
    assert_eq!(s.calls_unreported, 0);
    assert!(!s.unreconciled().iter().any(|r| r.contains("lower bound")));
}


/// A call that reports no `ok` predates the field and succeeded.
#[test]
fn a_failed_tool_call_is_counted_apart_from_the_total() {
    let call = |seq: u64, name: &str, ok: Option<bool>| {
        let mut v = serde_json::json!({"type": "tool.completed", "seq": seq, "tool_name": name});
        if let Some(ok) = ok {
            v["ok"] = serde_json::json!(ok);
        }
        line(v)
    };
    let traj = format!("{}{}{}", call(1, "read", Some(true)), call(1, "bash", Some(false)), call(2, "read", None));
    let s = stats(&traj, 1_000);
    assert_eq!((s.tool_calls_total, s.tool_calls_failed), (3, 1));
    assert_eq!(s.tool_calls.get("read"), Some(&2));
    assert_eq!(s.tool_calls.get("bash"), Some(&1));
}


/// Why: #2855.
#[test]
fn a_null_usage_frame_is_an_unbilled_stream_not_a_zero() {
    // 80 s unbilled, then a 20 s billed stream of 2,000 tokens.
    let traj = format!(
        "{}{}{}{}",
        stream(1, 0, Some(80_000)),
        completed(1, None, 0),
        stream(2, 80_000, Some(100_000)),
        completed(2, Some(2_000), 0),
    );
    let s = stats(&traj, 120_000);

    assert_eq!(s.streams, 2);
    assert_eq!(s.streams_unbilled, 1);
    assert_eq!(s.gen_ms_all, 100_000);
    assert_eq!(s.gen_ms_billed, 20_000, "the unbilled stream's 80s are excluded");
    assert_eq!(s.unbilled_gen_ms, 80_000);
    assert_eq!(s.tok_per_s, Some(100.0), "2000 tokens over the 20s that produced them");
    assert_eq!(s.billed_gen_fraction, Some(0.2), "and the reader is told it is a 20% sample");
    assert!(!s.checks.all_streams_billed);
    assert!(s.unreconciled().iter().any(|r| r.contains("billed streams")));
}

/// Why: #2855.
#[test]
fn energy_per_token_uses_billed_seconds_not_all_generation() {
    let traj = format!(
        "{}{}{}{}",
        stream(1, 0, Some(80_000)),
        completed(1, None, 0),
        stream(2, 80_000, Some(100_000)),
        completed(2, Some(2_000), 0),
    );
    let flows = FlowFacts {
        samples: vec![Sample { gpu_pct: Some(95), w_gpu: Some(30.0), w_cpu: Some(5.0), w_total: 40.0, ..Default::default() }],
        ..Default::default()
    };
    let s = derive_stats("t".into(), &run_fold(&traj, 120_000), flows, None, None);
    // 40 W over 20 billed seconds for 2 thousand tokens; all 100 seconds would read 2,000.
    assert_eq!(s.pkg_j_per_1k_tokens, Some(400.0));
}

/// Why: #2855.
#[test]
fn two_streams_under_one_seq_are_timed_separately() {
    let traj = format!(
        "{}{}{}{}",
        stream(2, 0, Some(87_100)),
        completed(2, None, 0),
        stream(2, 90_000, Some(98_800)),
        completed(2, Some(500), 0),
    );
    let s = stats(&traj, 120_000);
    assert_eq!(s.streams, 2, "one seq, two streams");
    assert_eq!(s.gen_ms_all, 95_900, "87.1s + 8.8s, not one collapsed span");
    assert_eq!(s.gen_ms_billed, 8_800, "the retry is what was billed");
}

#[test]
fn an_unterminated_stream_is_reported_not_silently_zero() {
    let traj = format!("{}{}", stream(1, 0, Some(1_000)), stream(2, 2_000, None));
    let s = stats(&traj, 10_000);
    assert_eq!(s.streams, 2);
    assert_eq!(s.streams_unterminated, 1);
    assert!(!s.checks.streams_terminated);
    assert!(!s.checks.frames_match_streams, "no usage frames arrived for either");
}


/// Why: #2859.
#[test]
fn both_gates_are_counted_and_never_conflated() {
    let traj = format!(
        "{}{}{}{}",
        line(serde_json::json!({"type":"dispatch.gate.observation","seq":2,"tail_ratio":1.0,"degenerate":false})),
        line(serde_json::json!({"type":"dispatch.gate.observation","seq":2,"tail_ratio":0.19,"degenerate":true})),
        line(serde_json::json!({"type":"dispatch.gate.abort","seq":2})),
        line(serde_json::json!({"type":"dispatch.checkpoint","seq":4,"tail_ratio":0.42,
                                "verdict":"continue","would_conclude":false,"policy":"enforce"})),
    );
    let s = stats(&traj, 10_000);

    assert_eq!(s.gates.stream.observations, 2);
    assert_eq!(s.gates.stream.degenerate_turns, vec![2]);
    assert_eq!(s.gates.stream.aborts, 1);
    assert_eq!(s.gates.stream.min_tail_ratio, Some(0.19));

    assert_eq!(s.gates.checkpoint.observations, 1, "the checkpoint gate is its own count");
    assert!(s.gates.checkpoint.degenerate_turns.is_empty());
    assert_eq!(s.gates.checkpoint.min_tail_ratio, Some(0.42));
    assert_eq!(s.gates.checkpoint.policy.as_deref(), Some("enforce"));
}

/// Why: #2859.
#[test]
fn observe_separates_the_finding_from_the_action() {
    let traj = line(serde_json::json!({
        "type":"dispatch.checkpoint","seq":3,"tail_ratio":0.21,
        "verdict":"continue","would_conclude":true,"policy":"observe"
    }));
    let s = stats(&traj, 10_000);
    assert_eq!(s.gates.checkpoint.degenerate_turns, vec![3], "the finding is recorded");
    assert!(s.gates.checkpoint.concluded_turns.is_empty(), "and nothing was cut");
    assert!(s.checks.verdict_matches_ratio, "the ratio agrees with the finding");
    assert_eq!(s.gates.checkpoint.policy.as_deref(), Some("observe"));
}

/// Why: #2859.
#[test]
fn a_tail_ratio_is_not_rounded_into_the_threshold() {
    let traj = line(serde_json::json!({
        "type":"dispatch.checkpoint","seq":1,"tail_ratio":0.2499837,
        "verdict":"conclude","would_conclude":true
    }));
    let s = stats(&traj, 10_000);
    let r = s.gates.checkpoint.min_tail_ratio.unwrap();
    assert_eq!(r, 0.2499837, "carried as measured, not rounded");
    assert!(r < DEGENERATE_TAIL_RATIO);
    // At four decimals this number is the threshold.
    assert_eq!(format!("{r:.4}"), "0.2500");
    assert_eq!(format!("{:.*}", TAIL_RATIO_DISPLAY_DP, r), "0.249984");
    assert_eq!(s.gates.checkpoint.degenerate_turns_by_ratio, vec![1], "strictly below 0.25");
    assert!(s.checks.verdict_matches_ratio);
}

#[test]
fn a_verdict_the_threshold_does_not_reproduce_is_surfaced() {
    let traj = line(serde_json::json!({
        "type":"dispatch.checkpoint","seq":1,"tail_ratio":0.1,
        "verdict":"continue","would_conclude":false
    }));
    let s = stats(&traj, 10_000);
    assert!(!s.checks.verdict_matches_ratio);
    assert!(s.unreconciled().iter().any(|r| r.contains("disagree")));
}

/// The character fallback can condemn a slice at any ratio and never clears one, so only a clean
/// verdict under the threshold shows another threshold: #3766.
#[test]
fn a_verdict_the_ratio_did_not_decide_is_not_a_mismatch() {
    let ruling = |ratio: Option<f64>, would: Option<bool>, policy: &str| {
        let verdict = if would == Some(true) && policy == "conclude" { "conclude" } else { "continue" };
        line(serde_json::json!({"type": "dispatch.checkpoint", "seq": 1, "tail_ratio": ratio, "verdict": verdict,
                                "would_conclude": would, "policy": policy}))
    };
    let rows = [
        ("the character fallback judged a slice with no ratio", vec![ruling(None, Some(true), "conclude")], true),
        ("the character fallback judged long repeated tokens", vec![ruling(Some(1.0), Some(true), "conclude")], true),
        ("the policy was off", vec![ruling(Some(0.12), None, "off")], true),
        ("a clean verdict under the threshold", vec![ruling(Some(0.12), Some(false), "conclude")], false),
        ("one turn, the fallback and then a mismatch", vec![ruling(None, Some(true), "warn"), ruling(Some(0.12), Some(false), "warn")], false),
        (
            "an old record with no policy and a low ratio",
            vec![line(serde_json::json!({"type": "dispatch.checkpoint", "seq": 1, "tail_ratio": 0.1, "verdict": "continue"}))],
            false,
        ),
    ];
    for (name, traj, matches) in rows {
        let s = stats(&traj.concat(), 10_000);
        assert_eq!(s.checks.verdict_matches_ratio, matches, "{name}");
        assert_eq!(s.unreconciled().iter().any(|r| r.contains("disagree")), !matches, "{name}");
    }
}

#[test]
fn a_checkpoint_without_a_ratio_does_not_count_as_healthy() {
    let traj = line(serde_json::json!({
        "type":"dispatch.checkpoint","seq":1,"verdict":"continue","would_conclude":false
    }));
    let s = stats(&traj, 10_000);
    assert_eq!(s.gates.checkpoint.observations, 1);
    assert_eq!(s.gates.checkpoint.min_tail_ratio, None, "no ratio, no claim");
}




/// Why: #2859.
#[test]
fn reasoning_and_content_chars_are_counted_as_separate_channels() {
    let traj = format!(
        "{}{}{}{}",
        stream(1, 0, Some(10_000)),
        line(serde_json::json!({"type":"model.reasoning","seq":1,"reasoning_chars":43_263})),
        line(serde_json::json!({"type":"model.partial","seq":1,"cumulative_chars":3_000})),
        line(serde_json::json!({"type":"model.partial","seq":1,"cumulative_chars":6_743})),
    );
    let s = stats(&traj, 20_000);
    assert_eq!(s.reasoning_chars, 43_263);
    assert_eq!(s.content_chars, 6_743, "cumulative within the turn, so the max");
    assert_eq!(s.reasoning_chars_per_s, Some(4326.3));
}

/// Why: #2848.
#[test]
fn active_time_excludes_rest() {
    let s = stats(&rest(120_000), 400_000);
    assert_eq!(s.active_ms, 280_000);
    assert!(s.checks.rest_within_wall);
}

/// Why: #2859.
#[test]
fn distinct_rest_delays_expose_the_thermal_ratchet() {
    let turns: String = (1..=4).map(|seq| completed(seq, Some(10), 0)).collect();
    let traj = format!(
        "{turns}{}{}{}",
        line(serde_json::json!({"type":"runtime.rest","ms":15_000,"reason":"thermal-duty-cycle","state":"fair"})),
        line(serde_json::json!({"type":"runtime.rest","ms":15_000,"reason":"thermal-duty-cycle","state":"fair"})),
        line(serde_json::json!({"type":"runtime.rest","ms":30_000,"reason":"thermal-duty-cycle","state":"serious"})),
    );
    let s = stats(&traj, 200_000);
    assert_eq!(s.rest_events, 3);
    assert_eq!(s.rest_delays_ms, vec![15_000, 30_000]);
    assert!(s.thermal_ratchet_fired);
    assert_eq!(s.rest_states, vec!["fair".to_string(), "serious".to_string()]);
    assert_eq!(s.rest_ms_per_turn, Some(15_000.0));
}

/// Why: #2870.
#[test]
fn a_repeated_identical_rest_delay_does_not_fire_the_ratchet() {
    let traj = format!(
        "{}{}",
        line(serde_json::json!({"type":"runtime.rest","ms":15_000,"reason":"thermal-duty-cycle","state":"fair"})),
        line(serde_json::json!({"type":"runtime.rest","ms":15_000,"reason":"thermal-duty-cycle","state":"fair"})),
    );
    let s = stats(&traj, 200_000);
    assert_eq!(s.rest_events, 2);
    assert_eq!(s.rest_delays_ms, vec![15_000], "one DISTINCT delay, paid twice");
    assert!(!s.thermal_ratchet_fired);
}

/// Why: #2870.
#[test]
fn a_decreasing_thermal_delay_does_not_fire_the_ratchet() {
    let traj = format!(
        "{}{}",
        line(serde_json::json!({"type":"runtime.rest","ms":30_000,"reason":"thermal-duty-cycle","state":"serious"})),
        line(serde_json::json!({"type":"runtime.rest","ms":15_000,"reason":"thermal-duty-cycle","state":"fair"})),
    );
    let s = stats(&traj, 200_000);
    assert_eq!(s.rest_delays_ms, vec![15_000, 30_000], "distinct values are still reported for display");
    assert!(!s.thermal_ratchet_fired, "a decrease is not the one-way ratchet");
}

/// Why: #2870.
#[test]
fn a_non_thermal_rest_with_a_different_delay_does_not_fire_the_ratchet() {
    let traj = format!(
        "{}{}",
        line(serde_json::json!({"type":"runtime.rest","ms":15_000,"reason":"thermal-duty-cycle","state":"fair"})),
        line(serde_json::json!({"type":"runtime.rest","ms":90_000,"reason":"paused","state":"operator-hold"})),
    );
    let s = stats(&traj, 200_000);
    assert_eq!(s.rest_delays_ms, vec![15_000, 90_000]);
    assert!(!s.thermal_ratchet_fired, "only one thermal-duty-cycle delay exists; nothing escalated");
}

#[test]
fn an_implausible_chars_per_token_turn_is_listed() {
    let traj = format!(
        "{}{}{}",
        stream(1, 0, Some(1_000)),
        completed(1, Some(500), 10),
        line(serde_json::json!({"type":"model.reasoning","seq":1,"reasoning_chars":9_000})),
    );
    let s = stats(&traj, 2_000);
    assert_eq!(s.suspect_turns.len(), 1);
    assert_eq!(s.suspect_turns[0].seq, 1);
    assert_eq!(s.suspect_turns[0].reasoning_chars_per_token, 900.0);
}


fn telem(ts: u64, gpu_pct: u64, w: f64) -> String {
    line(serde_json::json!({
        "action": "machine.telemetry",
        "payload": {
            "sampled_at_ms": ts, "sampler_cost_ms": 1, "gpu_pct": gpu_pct, "mem_pct": 62,
            "thermal": {"state": "nominal", "cpu_speed_limit_pct": 100},
            "power_mw": {"gpu": (w * 1000.0) as u64, "cpu": 5_000, "ane": 0, "total": (w * 1000.0) as u64 + 5_000}
        }
    }))
}

/// Why: #2859.
#[test]
fn power_is_averaged_over_busy_samples_only_with_a_duty_cycle() {
    let from = 1_000_000; // `metrics()`'s start
    let at = |off: u64, gpu: u64, w: f64| {
        line(serde_json::json!({
            "action": "machine.telemetry",
            "payload": {
                "sampled_at_ms": from + off, "sampler_cost_ms": 1, "interval_ms": 25_000, "gpu_pct": gpu, "mem_pct": 62,
                "thermal": {"state": "nominal", "cpu_speed_limit_pct": 100},
                "power_mw": {"gpu": (w * 1000.0) as u64, "cpu": 5_000, "ane": 0, "total": (w * 1000.0) as u64 + 5_000}
            }
        }))
    };
    let raw = format!("{}{}{}{}", at(25_000, 96, 40.0), at(50_000, 97, 44.0), at(75_000, 0, 0.0), at(100_000, 1, 0.04));
    let mut flows = FlowFacts::default();
    scan_flow_lines(raw.as_bytes(), from, from + 100_000, None, &mut flows);
    let s = derive_stats("t".into(), &run_fold("", 100_000), flows, None, None);

    assert_eq!(s.samples_busy, 2);
    assert_eq!(s.samples_idle, 2);
    assert_eq!(s.gpu_w_busy, Some(42.0), "a flat mean would read 21.0");
    assert_eq!(s.gpu_w_max, Some(44.0), "the highest GPU draw of any sample");
    assert_eq!(s.gpu_duty_pct, Some(50.0));
    assert!(s.checks.telemetry_covers_run);
    assert_eq!(s.busy_ms, Some(50_000));
    assert_eq!(s.pkg_w_busy, Some(47.0));
    assert_eq!(s.pkg_j_busy, Some(2_350.0), "47 W across 50 busy seconds");
    assert_eq!(s.thermal_states_busy.get("nominal"), Some(&2));
    assert_eq!(s.cpu_speed_limit_min, Some(100));
    assert_eq!(s.throttled_samples, 0);
    assert_eq!(s.mem_pct_busy_max, Some(62));
    assert!(s.checks.have_telemetry_samples);
}

/// (#3331) An Omarchy sample: a package total, with no rails, GPU utilization or thermal state.
fn omarchy_telem(ts: u64, pkg_mw: u64, nand_c: f64) -> String {
    line(serde_json::json!({
        "action": "machine.telemetry",
        "payload": {
            "sampled_at_ms": ts, "sampler_cost_ms": 1, "interval_ms": 25_000, "gpu_pct": null, "mem_pct": 70,
            "thermal": null,
            "power_mw": null, "package_power_mw": pkg_mw,
            "sensors": {"temps_c": {"NAND Flash Temperature": nand_c, "Battery Hotspot": 36.8}, "fan_rpm": 1558}
        }
    }))
}

/// Why: #3402.
#[test]
fn the_highest_gpu_draw_counts_samples_that_were_not_busy() {
    let from = 1_000_000;
    let at = |off: u64, gpu: u64, w: f64| {
        line(serde_json::json!({
            "action": "machine.telemetry",
            "payload": {
                "sampled_at_ms": from + off, "sampler_cost_ms": 1, "interval_ms": 25_000, "gpu_pct": gpu, "mem_pct": 62,
                "thermal": {"state": "nominal", "cpu_speed_limit_pct": 100},
                "power_mw": {"gpu": (w * 1000.0) as u64, "cpu": 5_000, "ane": 0, "total": (w * 1000.0) as u64 + 5_000}
            }
        }))
    };
    let raw = format!("{}{}", at(25_000, 12, 6.04), at(50_000, 0, 0.02));
    let mut flows = FlowFacts::default();
    scan_flow_lines(raw.as_bytes(), from, from + 50_000, None, &mut flows);
    let s = derive_stats("t".into(), &run_fold("", 50_000), flows, None, None);
    assert_eq!((s.samples_busy, s.gpu_w_busy), (0, None));
    assert_eq!(s.gpu_w_max, Some(6.0));
    assert!(!s.host_unmeasured.contains_key("gpu_w_max"), "{:?}", s.host_unmeasured);
}

/// Why: #3331.
#[test]
fn a_host_with_no_gpu_figure_is_busy_inside_its_model_streams() {
    let from = 1_000_000;
    let raw = format!(
        "{}{}{}{}",
        omarchy_telem(from + 25_000, 18_000, 51.0),
        omarchy_telem(from + 50_000, 20_000, 54.4),
        omarchy_telem(from + 75_000, 2_600, 50.0),
        omarchy_telem(from + 100_000, 2_600, 49.0),
    );
    let mut flows = FlowFacts::default();
    scan_flow_lines(raw.as_bytes(), from, from + 100_000, None, &mut flows);
    let traj = format!("{}{}", stream(1, from + 1_000, Some(from + 55_000)), completed(1, Some(1_000), 0));
    let s = derive_stats("t".into(), &run_fold(&traj, 100_000), flows, None, None);

    assert_eq!(s.busy_basis, Some(BusyBasis::ModelStreams));
    assert_eq!((s.samples_busy, s.samples_idle), (2, 2));
    assert_eq!(s.pkg_w_busy, Some(19.0));
    assert_eq!(s.busy_ms, Some(50_000));
    assert_eq!(s.pkg_j_busy, Some(950.0), "19 W across 50 busy seconds");
    assert_eq!(s.gpu_duty_pct, None, "a stream duty is not a GPU figure");
    assert_eq!((s.gpu_w_busy, s.cpu_w_busy), (None, None));
    assert_eq!(s.cpu_speed_limit_min, None);
    assert!(s.thermal_states_busy.is_empty());
    assert_eq!(s.board_temp_c_max_busy, Some(54.4));
    assert_eq!(s.fan_rpm_max_busy, Some(1558));
    assert_eq!(s.gpu_w_max, None);
    for field in ["gpu_duty_pct", "gpu_w_busy", "gpu_w_max", "cpu_w_busy", "thermal_states_busy", "cpu_speed_limit_min"] {
        assert!(s.host_unmeasured.get(field).is_some_and(|r| r.starts_with("no telemetry sample")), "{field}: {:?}", s.host_unmeasured);
    }
    assert!(!s.host_unmeasured.contains_key("board_temp_c_max_busy"));
    assert!(s.checks.have_telemetry_samples && s.checks.telemetry_covers_run);
}

/// Why: #3331.
#[test]
fn a_host_that_reads_everything_lists_nothing_unmeasured_but_board_sensors() {
    let from = 1_000_000;
    let raw = format!("{}{}", telem(from + 50_000, 96, 40.0), telem(from + 100_000, 0, 0.0));
    let mut flows = FlowFacts::default();
    scan_flow_lines(raw.as_bytes(), from, from + 100_000, None, &mut flows);
    let s = derive_stats("t".into(), &run_fold("", 100_000), flows, None, None);
    assert_eq!(s.busy_basis, Some(BusyBasis::GpuUtilization));
    assert_eq!(s.host_unmeasured.keys().collect::<Vec<_>>(), vec!["board_temp_c_max_busy"]);
}

#[test]
fn package_figures_with_no_busy_sample_say_so() {
    let from = 1_000_000;
    let raw = format!("{}{}", telem(from + 50_000, 0, 0.0), telem(from + 100_000, 1, 0.0));
    let mut flows = FlowFacts::default();
    scan_flow_lines(raw.as_bytes(), from, from + 100_000, None, &mut flows);
    let s = derive_stats("t".into(), &run_fold("", 100_000), flows, None, None);
    assert_eq!(s.pkg_w_busy, None);
    assert_eq!(s.host_unmeasured.get("pkg_w_busy").map(String::as_str), Some("no telemetry sample in the run window was busy"));
}

#[test]
fn telemetry_outside_the_run_window_is_ignored() {
    let raw = format!("{}{}{}", telem(50, 96, 40.0), telem(150, 96, 40.0), telem(250, 96, 40.0));
    let mut flows = FlowFacts::default();
    scan_flow_lines(raw.as_bytes(), 100, 200, None, &mut flows);
    assert_eq!(flows.samples.len(), 1);
}

#[test]
fn absent_telemetry_reads_as_absent_not_as_zero_watts() {
    let s = stats("", 1_000);
    assert_eq!(s.gpu_w_busy, None);
    assert_eq!(s.pkg_j_per_1k_tokens, None);
    assert!(!s.checks.have_telemetry_samples);
    assert!(s.unreconciled().iter().any(|r| r.contains("no host telemetry")));
}


/// Why: #2859.
#[test]
fn a_run_that_crossed_midnight_reads_both_days_files() {
    let run = tempfile::TempDir::new().unwrap();
    let flows = tempfile::TempDir::new().unwrap();
    std::fs::write(
        run.path().join("trajectory.jsonl"),
        format!(
            "{}{}{}{}{}",
            line(serde_json::json!({"type": "dispatch.start", "ts": 1_000, "model": "m"})),
            stream(1, 1_000, Some(4_000)),
            completed(1, Some(300), 0),
            rest(2_000),
            line(serde_json::json!({"type": "dispatch.complete", "ts": 11_000, "result": "stop", "wall_ms": 10_000})),
        ),
    )
    .unwrap();
    std::fs::write(
        run.path().join("lifecycle.json"),
        serde_json::json!({"session_id": "sid-1"}).to_string(),
    )
    .unwrap();
    std::fs::write(
        run.path().join("manifest.json"),
        serde_json::json!({
            "verify": {"passed": true, "details": "verify command exited 0"},
            "ok": true, "session_id": "sid-1",
            "model_hardware": [{"model": "m", "from": "managed", "hardware": "submitting-machine"}]
        })
        .to_string(),
    )
    .unwrap();

    // Yesterday's file holds the bounds, today's a busy sample.
    std::fs::write(
        flows.path().join("2026-09-21.jsonl"),
        line(serde_json::json!({
            "action": "dispatch.start", "session_id": "sid-1",
            "payload": {"bounds": bounds_json(serde_json::json!({"max_tokens_per_call": {"value": 32_000, "source": "built-in"}}))}
        })),
    )
    .unwrap();
    std::fs::write(flows.path().join("2026-09-22.jsonl"), telem(5_000, 96, 30.0)).unwrap();

    let s = compute_from_dir(run.path(), flows.path()).unwrap();
    assert_eq!(s.verify.as_deref(), Some("pass"));
    assert_eq!(s.ok, Some(true));
    assert_eq!(s.active_ms, 8_000);
    assert_eq!(s.tok_per_s, Some(100.0), "300 tokens over the 3s stream");
    assert_eq!(s.samples_busy, 1, "today's telemetry");
    assert_eq!(s.flow_records_in_window, 1, "yesterday's session record");
    assert!(s.bounds.contains_key("max_tokens_per_call"), "bounds from yesterday's file");
    assert!(s.unreconciled().is_empty(), "a clean run quotes cleanly: {:?}", s.unreconciled());
}

#[test]
fn a_knob_this_build_does_not_declare_survives_into_the_stats() {
    let run = tempfile::TempDir::new().unwrap();
    let flows = tempfile::TempDir::new().unwrap();
    std::fs::write(
        run.path().join("trajectory.jsonl"),
        format!(
            "{}{}",
            line(serde_json::json!({"type": "dispatch.start", "ts": 1_000, "model": "m"})),
            line(serde_json::json!({"type": "dispatch.complete", "ts": 11_000, "result": "stop", "wall_ms": 10_000})),
        ),
    )
    .unwrap();
    std::fs::write(run.path().join("lifecycle.json"), serde_json::json!({"session_id": "sid-1"}).to_string()).unwrap();
    std::fs::write(run.path().join("manifest.json"), serde_json::json!({"ok": true, "session_id": "sid-1"}).to_string()).unwrap();
    std::fs::write(
        flows.path().join("2026-09-21.jsonl"),
        line(serde_json::json!({
            "action": "dispatch.start", "session_id": "sid-1",
            "payload": {"bounds": bounds_json(serde_json::json!({
                "detection_degeneracy_policy": {"value": "enforce", "source": "env"},
                "tomorrows_knob": {"value": 7, "source": "config"},
            }))}
        })),
    )
    .unwrap();
    let s = compute_from_dir(run.path(), flows.path()).unwrap();
    let future = s.bounds.get("tomorrows_knob").expect("the unknown knob is kept");
    assert_eq!(future.value, Some(7_u64.into()));
    assert_eq!(future.source, darkmux_flow::payload::KnobSource::Config);
    assert_eq!(s.gates.checkpoint.policy.as_deref(), Some("enforce"), "the policy still reads through the typed knob");
}

/// Why: #3236.
#[test]
fn the_runs_workspace_changes_come_from_its_terminal_record() {
    let stats_of = |terminal: serde_json::Value| {
        let run = tempfile::TempDir::new().unwrap();
        let flows = tempfile::TempDir::new().unwrap();
        std::fs::write(
            run.path().join("trajectory.jsonl"),
            format!(
                "{}{}",
                line(serde_json::json!({"type": "dispatch.start", "ts": 1_000, "model": "m"})),
                line(serde_json::json!({"type": "dispatch.complete", "ts": 11_000, "result": "stop", "wall_ms": 10_000})),
            ),
        )
        .unwrap();
        std::fs::write(run.path().join("lifecycle.json"), serde_json::json!({"session_id": "sid-1"}).to_string()).unwrap();
        std::fs::write(run.path().join("manifest.json"), serde_json::json!({"ok": true, "session_id": "sid-1"}).to_string()).unwrap();
        std::fs::write(flows.path().join("2026-09-21.jsonl"), line(terminal)).unwrap();
        compute_from_dir(run.path(), flows.path()).unwrap()
    };
    let s = stats_of(serde_json::json!({
        "action": "dispatch.complete", "session_id": "sid-1",
        "payload": {"total_turns": 2, "workspace_changes": {
            "method": "snapshot", "files_changed": 0, "not_measured": null,
            "lines_added": 0, "lines_removed": 0, "excluded": ["node_modules"]
        }}
    }));
    let w = s.workspace_changes.expect("read from dispatch.complete");
    assert_eq!(w.files_changed, Some(0), "measured, and nothing changed");
    assert_eq!(w.excluded, vec!["node_modules".to_string()]);

    let killed = stats_of(serde_json::json!({
        "action": "dispatch.error", "session_id": "sid-1",
        "payload": {"total_turns": 1, "workspace_changes": {"method": "git", "files_changed": 3, "lines_added": null}}
    }));
    assert_eq!(killed.workspace_changes.and_then(|w| w.files_changed), Some(3), "a stopped run's record counts too");

    let older = stats_of(serde_json::json!({"action": "dispatch.complete", "session_id": "sid-1", "payload": {"total_turns": 2}}));
    assert_eq!(older.workspace_changes, None);
    let other = stats_of(serde_json::json!({
        "action": "dispatch.complete", "session_id": "someone-else",
        "payload": {"total_turns": 2, "workspace_changes": {"method": "git", "files_changed": 9}}
    }));
    assert_eq!(other.workspace_changes, None, "another session's record is not this run's");
    let start = stats_of(serde_json::json!({
        "action": "dispatch.start", "session_id": "sid-1",
        "payload": {"workspace_changes": {"method": "git", "files_changed": 9}}
    }));
    assert_eq!(start.workspace_changes, None, "only a terminal record describes the run's changes");
    assert_eq!(super::RUN_STATS_SCHEMA_VERSION, "2.6.0");
}


/// Why: #2992.
#[test]
fn a_run_without_a_trajectory_is_an_error_not_a_page_of_zeros() {
    let run = tempfile::TempDir::new().unwrap();
    let flows = tempfile::TempDir::new().unwrap();
    std::fs::write(run.path().join("metrics.json"), r#"{"wall_ms":1000,"turns":3}"#).unwrap();
    let err = compute_from_dir(run.path(), flows.path()).unwrap_err();
    assert!(err.to_string().contains("no trajectory events"), "got: {err}");
}

/// Why: #3035.
#[test]
fn stats_refuses_a_trajectory_from_a_newer_darkmux() {
    let run = tempfile::TempDir::new().unwrap();
    let flows = tempfile::TempDir::new().unwrap();
    std::fs::write(
        run.path().join(darkmux_trajectory::TRAJECTORY_FILE),
        "{\"type\":\"trajectory.header\",\"schema_version\":\"99.0\"}\n{\"type\":\"dispatch.start\",\"ts\":1}\n",
    )
    .unwrap();
    let err = compute_from_dir(run.path(), flows.path()).unwrap_err().to_string();
    assert!(err.contains("written by a newer darkmux (trajectory `99.0`") && err.contains("Upgrade darkmux."), "{err}");
}

#[test]
fn a_missing_flow_directory_is_not_an_error() {
    let run = tempfile::TempDir::new().unwrap();
    std::fs::write(
        run.path().join("trajectory.jsonl"),
        line(serde_json::json!({"type": "dispatch.complete", "result": "stop", "wall_ms": 1_000})),
    )
    .unwrap();
    let s = compute_from_dir(run.path(), Path::new("/nonexistent-flows")).unwrap();
    assert!(!s.checks.have_telemetry_samples);
    assert_eq!(s.wall_ms, 1_000);
}


const MIN: u64 = 60_000;

fn flow_file(dir: &Path, name: &str, body: &str, mtime_ms: u64) {
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    let f = std::fs::File::options().write(true).open(&path).unwrap();
    f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_millis(mtime_ms))
        .unwrap();
}

fn run_at(start: u64, wall: u64) -> tempfile::TempDir {
    let run = tempfile::TempDir::new().unwrap();
    std::fs::write(
        run.path().join("trajectory.jsonl"),
        format!(
            "{}{}",
            line(serde_json::json!({"type": "dispatch.start", "ts": start})),
            line(serde_json::json!({"type": "dispatch.complete", "ts": start + wall, "result": "stop", "wall_ms": wall})),
        ),
    )
    .unwrap();
    run
}

fn filler(n: usize, ts: u64) -> String {
    (0..n).map(|i| telem(ts + i as u64, 0, 0.0)).collect()
}

/// Why: #2859.
#[test]
fn a_flow_file_last_written_before_the_run_is_never_opened() {
    let start = 1_000 * MIN;
    let run = run_at(start, 10 * MIN);
    let flows = tempfile::TempDir::new().unwrap();
    flow_file(flows.path(), "2026-09-20.jsonl", &filler(500, 10 * MIN), 20 * MIN);
    flow_file(flows.path(), "2026-09-21.jsonl", &filler(500, 500 * MIN), 600 * MIN);
    flow_file(flows.path(), "2026-09-22.jsonl", &telem(start + MIN, 96, 40.0), start + 20 * MIN);

    let s = compute_from_dir(run.path(), flows.path()).unwrap();
    assert_eq!(s.flow_scan.files_total, 3);
    assert_eq!(s.flow_scan.files_skipped, 2, "both older files skipped unopened");
    assert_eq!(s.flow_scan.files_read, 1);
    assert_eq!(s.flow_scan.lines_scanned, 1);
    assert_eq!(s.samples_busy, 1, "and the run's own sample is still found");
}

/// Why: #2859.
#[test]
fn the_scan_stops_once_the_file_clock_passes_the_window() {
    let start = 1_000 * MIN;
    let run = run_at(start, 10 * MIN);
    let flows = tempfile::TempDir::new().unwrap();
    let body = format!(
        "{}{}{}",
        telem(start + MIN, 96, 40.0),
        telem(start + 60 * MIN, 0, 0.0), // an hour past: the clock has passed
        filler(5_000, start + 61 * MIN),
    );
    flow_file(flows.path(), "2026-09-22.jsonl", &body, start + 24 * 60 * MIN);

    let s = compute_from_dir(run.path(), flows.path()).unwrap();
    assert_eq!(s.flow_scan.files_stopped_early, 1);
    assert_eq!(s.flow_scan.lines_scanned, 2, "the 5,000 lines after the stop were not read");
    assert_eq!(s.samples_busy, 1);
}

/// Why: #2859.
#[test]
fn the_cost_of_a_stats_call_does_not_grow_with_the_archive() {
    let start = 100_000 * MIN;
    let lines_for = |old_files: usize| {
        let run = run_at(start, 10 * MIN);
        let flows = tempfile::TempDir::new().unwrap();
        for i in 0..old_files {
            let t = (i as u64 + 1) * 60 * MIN;
            flow_file(flows.path(), &format!("old-{i:04}.jsonl"), &filler(200, t), t + MIN);
        }
        flow_file(
            flows.path(),
            "current.jsonl",
            &format!("{}{}", telem(start + MIN, 96, 40.0), filler(200, start + 90 * MIN)),
            start + 120 * MIN,
        );
        compute_from_dir(run.path(), flows.path()).unwrap().flow_scan.lines_scanned
    };
    assert_eq!(lines_for(10), lines_for(200));
    assert_eq!(lines_for(200), 2);
}

#[test]
fn the_window_slack_keeps_session_records_but_not_outside_telemetry() {
    let start = 1_000 * MIN;
    let run = run_at(start, 10 * MIN);
    std::fs::write(run.path().join("lifecycle.json"), r#"{"session_id":"sid-9"}"#).unwrap();
    let flows = tempfile::TempDir::new().unwrap();
    let body = format!(
        "{}{}{}",
        telem(start - 2 * MIN, 96, 40.0), // before the run: not a run sample
        line(serde_json::json!({
            "action": "dispatch.start", "session_id": "sid-9",
            "payload": {"bounds": bounds_json(serde_json::json!({"max_turns": {"value": null, "source": "built-in"}}))}
        })),
        telem(start + MIN, 96, 40.0),
    );
    // Before the run's start; the slack keeps it.
    flow_file(flows.path(), "d.jsonl", &body, start + 2 * MIN);
    let s = compute_from_dir(run.path(), flows.path()).unwrap();
    assert_eq!(s.flow_records_in_window, 1);
    assert!(s.bounds.contains_key("max_turns"));
    assert_eq!(s.samples_busy, 1, "the pre-run sample is not averaged into the run");
}


#[test]
fn every_abort_counts_not_every_aborted_turn() {
    let abort = |seq: u64| line(serde_json::json!({"type": "dispatch.gate.abort", "seq": seq}));
    let traj = format!("{}{}{}", abort(2), abort(6), abort(6));
    let s = stats(&traj, 10_000);
    assert_eq!(s.gates.stream.aborts, 3);
    assert_eq!(s.turns_with_stream_abort, vec![2, 6]);
}

fn rest(ms: u64) -> String {
    line(serde_json::json!({"type": "runtime.rest", "ms": ms, "reason": "thermal-duty-cycle", "state": "fair"}))
}



#[test]
fn a_short_abort_then_a_long_retry_keeps_the_retry_billed() {
    let traj = format!(
        "{}{}{}{}{}{}{}",
        stream(2, 0, Some(5_000)),
        completed(2, None, 0),
        stream(2, 5_000, Some(65_000)),
        completed(2, Some(6_000), 0),
        line(serde_json::json!({"type": "dispatch.gate.abort", "seq": 2})),
        stream(3, 70_000, Some(80_000)),
        completed(3, Some(1_000), 0),
    );
    let s = stats(&traj, 100_000);
    assert_eq!(s.streams_unbilled, 1);
    assert_eq!(s.gen_ms_billed, 70_000);
    assert_eq!(s.tok_per_s, Some(100.0));
}

#[test]
fn a_null_frame_is_not_paired_by_index_when_counts_differ() {
    let traj = format!(
        "{}{}{}{}",
        stream(1, 0, Some(10_000)),
        completed(1, None, 0),
        stream(2, 10_000, Some(20_000)),
        stream(3, 20_000, Some(30_000)),
    );
    let s = stats(&traj, 40_000);
    assert!(!s.checks.frames_match_streams);
    assert_eq!(s.streams_unbilled, 0, "index pairing is off when the counts differ");
}

fn telem_at(ts: u64, gpu_pct: u64, interval_ms: u64) -> String {
    line(serde_json::json!({
        "action": "machine.telemetry",
        "payload": {
            "sampled_at_ms": ts, "sampler_cost_ms": 1, "gpu_pct": gpu_pct, "interval_ms": interval_ms,
            "power_mw": {"gpu": 30_000, "cpu": 5_000, "ane": 0, "total": 35_000}
        }
    }))
}

/// Why: #2859.
#[test]
fn sparse_telemetry_withholds_busy_time_and_energy() {
    let from = 1_000_000; // `metrics()`'s start
    let raw = format!("{}{}", telem_at(from + 595_000, 96, 5_000), telem_at(from + 600_000, 96, 5_000));
    let mut flows = FlowFacts::default();
    scan_flow_lines(raw.as_bytes(), from, from + 600_000, None, &mut flows);
    let s = derive_stats("t".into(), &run_fold("", 600_000), flows, None, None);
    assert!(!s.checks.telemetry_covers_run);
    assert!(s.telemetry_max_gap_ms.unwrap() >= 590_000);
    assert_eq!(s.busy_ms, None);
    assert_eq!(s.pkg_j_busy, None);
    assert!(s.unreconciled().iter().any(|r| r.contains("telemetry")));
}

#[test]
fn duty_is_weighted_by_time_not_by_sample_count() {
    let from = 1_000_000; // `metrics()`'s start
    let mut raw = String::new();
    for i in 1..=6 {
        raw.push_str(&telem_at(from + i * 5_000, 96, 5_000)); // 30 s busy
    }
    raw.push_str(&telem_at(from + 60_000, 0, 30_000)); // 30 s idle, one sample
    let mut flows = FlowFacts::default();
    scan_flow_lines(raw.as_bytes(), from, from + 60_000, None, &mut flows);
    let s = derive_stats("t".into(), &run_fold("", 60_000), flows, None, None);
    assert_eq!(s.gpu_duty_pct, Some(50.0), "by count it would read 85.7%");
    assert!(s.checks.telemetry_covers_run);
}

/// `cumulative_chars` restarts with every stream.
#[test]
fn content_chars_sum_across_streams_on_one_seq() {
    let partial = |n: u64| line(serde_json::json!({"type": "model.partial", "seq": 1, "cumulative_chars": n}));
    let traj = format!(
        "{}{}{}{}",
        stream(1, 0, Some(1_000)),
        partial(3_000),
        stream(1, 1_000, Some(2_000)),
        partial(2_000),
    );
    let s = stats(&traj, 5_000);
    assert_eq!(s.content_chars, 5_000);
}

#[test]
fn an_undecodable_flow_file_is_still_read() {
    let start = 1_000 * MIN;
    let run = run_at(start, 10 * MIN);
    let flows = tempfile::TempDir::new().unwrap();
    let mut body = b"{\"action\":\"x\",\"payload\":{\"note\":\"\xff\xfe\"}}\n".to_vec();
    body.extend_from_slice(telem(start + MIN, 96, 40.0).as_bytes());
    let path = flows.path().join("d.jsonl");
    std::fs::write(&path, &body).unwrap();
    let s = compute_from_dir(run.path(), flows.path()).unwrap();
    assert_eq!(s.flow_scan.files_read, 1);
    assert_eq!(s.samples_busy, 1);
    assert_eq!(
        s.flow_scan.files_total,
        s.flow_scan.files_read + s.flow_scan.files_skipped + s.flow_scan.files_unreadable
    );
}

#[test]
fn a_session_record_just_after_the_run_is_kept() {
    let start = 1_000 * MIN;
    let run = run_at(start, 10 * MIN);
    std::fs::write(run.path().join("lifecycle.json"), r#"{"session_id":"sid-3"}"#).unwrap();
    let flows = tempfile::TempDir::new().unwrap();
    let body = format!(
        "{}{}",
        telem(start + 11 * MIN, 0, 0.0),
        line(serde_json::json!({"action": "dispatch.complete", "session_id": "sid-3", "payload": {}})),
    );
    flow_file(flows.path(), "d.jsonl", &body, start + 12 * MIN);
    let s = compute_from_dir(run.path(), flows.path()).unwrap();
    assert_eq!(s.flow_records_in_window, 1);
}

#[test]
fn a_file_last_written_just_before_the_run_is_still_opened() {
    let start = 1_000 * MIN;
    let run = run_at(start, 10 * MIN);
    std::fs::write(run.path().join("lifecycle.json"), r#"{"session_id":"sid-4"}"#).unwrap();
    let flows = tempfile::TempDir::new().unwrap();
    let body = line(serde_json::json!({
        "action": "dispatch.start", "session_id": "sid-4",
        "payload": {"bounds": bounds_json(serde_json::json!({"max_turns": {"value": null, "source": "built-in"}}))}
    }));
    flow_file(flows.path(), "d.jsonl", &body, start - 2 * MIN);
    let s = compute_from_dir(run.path(), flows.path()).unwrap();
    assert!(s.bounds.contains_key("max_turns"));
}

#[test]
fn suspect_turns_and_missing_flow_records_are_caveats() {
    let traj = format!(
        "{}{}{}",
        stream(1, 0, Some(1_000)),
        completed(1, Some(500), 10),
        line(serde_json::json!({"type": "model.reasoning", "seq": 1, "reasoning_chars": 9_000})),
    );
    let s = stats(&traj, 2_000);
    let u = s.unreconciled();
    assert!(u.iter().any(|r| r.contains("chars per token")), "{u:?}");
    assert!(u.iter().any(|r| r.contains("flow records")), "{u:?}");
}

/// Records from before `would_conclude` existed carry only the verdict.
#[test]
fn an_older_checkpoint_without_would_conclude_still_counts_its_conclusion() {
    let traj = line(serde_json::json!({"type": "dispatch.checkpoint", "seq": 1, "tail_ratio": 0.1, "verdict": "conclude"}));
    let s = stats(&traj, 1_000);
    assert_eq!(s.gates.checkpoint.degenerate_turns, vec![1]);
}

#[test]
fn rest_longer_than_wall_fails_its_check() {
    let s = stats(&rest(5_000), 1_000);
    assert!(!s.checks.rest_within_wall);
}

#[test]
fn a_duplicate_end_does_not_re_time_a_closed_stream() {
    let traj = format!(
        "{}{}",
        stream(1, 0, Some(1_000)),
        line(serde_json::json!({"type": "model.streaming.end", "seq": 1, "ts": 9_000})),
    );
    let s = stats(&traj, 10_000);
    assert_eq!(s.gen_ms_all, 1_000);
}

#[test]
fn a_ratio_exactly_at_the_threshold_is_not_degenerate() {
    let traj = line(serde_json::json!({
        "type": "dispatch.checkpoint", "seq": 1, "tail_ratio": DEGENERATE_TAIL_RATIO,
        "verdict": "continue", "would_conclude": false
    }));
    let s = stats(&traj, 1_000);
    assert!(s.gates.checkpoint.degenerate_turns_by_ratio.is_empty());
    assert!(s.checks.verdict_matches_ratio);
}

#[test]
fn a_run_that_does_not_exist_says_so() {
    let err = compute_from_dir(Path::new("/nonexistent/run-xyz"), Path::new("/nonexistent")).unwrap_err();
    assert!(err.to_string().contains("no run directory"), "got: {err}");
}

#[test]
fn without_a_pairing_the_longest_span_on_an_aborted_seq_is_the_unbilled_one() {
    let traj = format!(
        "{}{}{}{}{}{}",
        stream(2, 0, Some(50_000)), // the aborted stream: no usage frame at all
        line(serde_json::json!({"type": "dispatch.gate.abort", "seq": 2})),
        stream(2, 50_000, Some(55_000)),
        completed(2, Some(500), 0),
        stream(3, 60_000, Some(70_000)),
        completed(3, Some(1_000), 0),
    );
    let s = stats(&traj, 80_000);
    assert!(!s.checks.frames_match_streams, "three streams, two frames");
    assert_eq!(s.streams_unbilled, 1);
    assert_eq!(s.gen_ms_billed, 15_000, "the 5 s retry and the 10 s turn");
}

fn with_policy_bound(value: &str) -> FlowFacts {
    let mut f = FlowFacts::default();
    f.bounds.insert(
        "detection_degeneracy_policy".into(),
        darkmux_flow::payload::Knob {
            value: Some(value.into()),
            source: darkmux_flow::payload::KnobSource::Env,
            configured_value: None,
        },
    );
    f
}

#[test]
fn the_policy_is_read_from_the_bounds_when_no_checkpoint_recorded_it() {
    let s = derive_stats("t".into(), &run_fold("", 1_000), with_policy_bound("off"), None, None);
    assert_eq!(s.gates.checkpoint.policy.as_deref(), Some("off"));
    assert_eq!(s.checks.policy_consistent, None, "one source, nothing to compare");
}

#[test]
fn a_policy_the_runtime_did_not_run_is_flagged() {
    let traj = line(serde_json::json!({
        "type": "dispatch.checkpoint", "seq": 1, "tail_ratio": 0.9,
        "verdict": "continue", "would_conclude": false, "policy": "observe"
    }));
    let s = derive_stats("t".into(), &run_fold(&traj, 1_000), with_policy_bound("enforce"), None, None);
    assert_eq!(s.gates.checkpoint.policy.as_deref(), Some("observe"), "what ran wins");
    assert_eq!(s.checks.policy_consistent, Some(false));
    assert!(s.unreconciled().iter().any(|r| r.contains("policy")));
}


fn coverage_of(raw: &str, wall: u64) -> RunStats {
    let from = 1_000_000; // `metrics()`'s start
    let mut flows = FlowFacts::default();
    scan_flow_lines(raw.as_bytes(), from, from + wall, None, &mut flows);
    derive_stats("t".into(), &run_fold("", wall), flows, None, None)
}

fn old_telem(off: u64, gpu: u64) -> String {
    // Telemetry from before 2026-09-05 has no `interval_ms`.
    line(serde_json::json!({
        "action": "machine.telemetry",
        "payload": {"sampled_at_ms": 1_000_000 + off, "sampler_cost_ms": 1, "gpu_pct": gpu,
                    "power_mw": {"gpu": 30_000, "cpu": 5_000, "ane": 0, "total": 35_000}}
    }))
}

fn new_telem(off: u64, gpu: u64, interval: u64) -> String {
    telem_at(1_000_000 + off, gpu, interval)
}

#[test]
fn old_telemetry_without_an_interval_still_shows_its_gaps() {
    let s = coverage_of(&format!("{}{}", old_telem(590_000, 96), old_telem(595_000, 96)), 600_000);
    assert!(!s.checks.telemetry_covers_run);
    assert_eq!(s.busy_ms, None);
}

#[test]
fn an_unstamped_first_sample_does_not_claim_the_unobserved_start() {
    let mut raw = old_telem(300_000, 0);
    for i in 1..=60 {
        raw.push_str(&new_telem(300_000 + i * 5_000, 96, 5_000));
    }
    let s = coverage_of(&raw, 600_000);
    assert!(!s.checks.telemetry_covers_run);
}

#[test]
fn a_sampler_that_stops_partway_fails_coverage() {
    let raw: String = (1..=60).map(|i| new_telem(i * 5_000, 96, 5_000)).collect();
    let s = coverage_of(&raw, 600_000); // samples end at 300 s
    assert!(!s.checks.telemetry_covers_run);
    assert!(s.telemetry_max_gap_ms.unwrap() >= 300_000);
}

#[test]
fn a_gap_of_three_intervals_fails_coverage() {
    let raw = format!(
        "{}{}{}{}",
        new_telem(5_000, 96, 5_000),
        new_telem(10_000, 96, 5_000),
        new_telem(30_000, 96, 5_000), // stands for 25-30 s: 10-25 s uncovered
        new_telem(35_000, 96, 5_000),
    );
    let s = coverage_of(&raw, 35_000);
    assert_eq!(s.telemetry_max_gap_ms, Some(15_000));
    assert!(!s.checks.telemetry_covers_run);
}

/// The first idle sample carries the whole idle interval, but only the time since the previous sample is new.
#[test]
fn an_interval_overlapping_the_previous_sample_is_not_counted_twice() {
    let mut raw: String = (1..=10).map(|i| new_telem(i * 5_000, 96, 5_000)).collect();
    raw.push_str(&new_telem(55_000, 0, 51_000));
    let s = coverage_of(&raw, 55_000);
    assert_eq!(s.gpu_duty_pct, Some(90.9), "50 s busy of 55 s; double-counting reads 49.5");
}

#[test]
fn a_flow_file_that_cannot_be_read_to_the_end_is_counted() {
    let start = 1_000 * MIN;
    let run = run_at(start, 10 * MIN);
    let flows = tempfile::TempDir::new().unwrap();
    std::fs::create_dir(flows.path().join("2026-01-02.jsonl")).unwrap();
    flow_file(flows.path(), "d.jsonl", &telem(start + MIN, 96, 40.0), start + 20 * MIN);
    let s = compute_from_dir(run.path(), flows.path()).unwrap();
    assert_eq!(s.flow_scan.files_read_errors, 1);
    assert!(s.unreconciled().iter().any(|r| r.contains("could not be read to the end")));
}

#[cfg(unix)]
#[test]
fn a_flow_file_that_cannot_be_opened_is_counted() {
    use std::os::unix::fs::PermissionsExt;
    let start = 1_000 * MIN;
    let run = run_at(start, 10 * MIN);
    let flows = tempfile::TempDir::new().unwrap();
    flow_file(flows.path(), "locked.jsonl", &telem(start + MIN, 96, 40.0), start + 20 * MIN);
    let locked = flows.path().join("locked.jsonl");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let s = compute_from_dir(run.path(), flows.path()).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(s.flow_scan.files_unreadable, 1);
    assert_eq!(s.flow_scan.files_total, s.flow_scan.files_read + s.flow_scan.files_skipped + s.flow_scan.files_unreadable);
}

/// Why: #2833.
#[test]
fn a_pre_gate_run_on_a_baselined_fixture_is_flagged_ungated() {
    let run = tempfile::TempDir::new().unwrap();
    let flows = tempfile::TempDir::new().unwrap();
    let fixture = tempfile::TempDir::new().unwrap();
    std::fs::write(
        fixture.path().join(".fixture.json"),
        serde_json::json!({"name": "demo", "baseline": {"test_count": 14}}).to_string(),
    )
    .unwrap();
    std::fs::write(
        run.path().join("trajectory.jsonl"),
        line(serde_json::json!({"type": "dispatch.complete", "result": "stop", "wall_ms": 1_000})),
    )
    .unwrap();
    std::fs::write(
        run.path().join("manifest.json"),
        serde_json::json!({
            "schema_version": 5,
            "verify": {"passed": true, "details": "verify command exited 0"},
            "fixture": {"source_path": fixture.path().display().to_string()},
        })
        .to_string(),
    )
    .unwrap();
    let s = compute_from_dir(run.path(), flows.path()).unwrap();
    assert!(s.verify_ungated, "a pre-gate run on a baselined fixture must be flagged");
}

/// Why: #2833.
#[test]
fn a_gated_run_on_the_same_fixture_is_not_flagged_ungated() {
    let run = tempfile::TempDir::new().unwrap();
    let flows = tempfile::TempDir::new().unwrap();
    let fixture = tempfile::TempDir::new().unwrap();
    std::fs::write(
        fixture.path().join(".fixture.json"),
        serde_json::json!({"name": "demo", "baseline": {"test_count": 14}}).to_string(),
    )
    .unwrap();
    std::fs::write(
        run.path().join("trajectory.jsonl"),
        line(serde_json::json!({"type": "dispatch.complete", "result": "stop", "wall_ms": 1_000})),
    )
    .unwrap();
    std::fs::write(
        run.path().join("manifest.json"),
        serde_json::json!({
            "schema_version": 6,
            "verify": {"passed": true, "details": "8 test(s) added"},
            "fixture": {"source_path": fixture.path().display().to_string()},
        })
        .to_string(),
    )
    .unwrap();
    let s = compute_from_dir(run.path(), flows.path()).unwrap();
    assert!(!s.verify_ungated);
}

/// Why: #2833.
#[test]
fn a_pre_gate_run_on_an_unbaselined_fixture_is_not_flagged_ungated() {
    let run = tempfile::TempDir::new().unwrap();
    let flows = tempfile::TempDir::new().unwrap();
    let fixture = tempfile::TempDir::new().unwrap();
    std::fs::write(
        fixture.path().join(".fixture.json"),
        serde_json::json!({"name": "demo"}).to_string(),
    )
    .unwrap();
    std::fs::write(
        run.path().join("trajectory.jsonl"),
        line(serde_json::json!({"type": "dispatch.complete", "result": "stop", "wall_ms": 1_000})),
    )
    .unwrap();
    std::fs::write(
        run.path().join("manifest.json"),
        serde_json::json!({
            "schema_version": 5,
            "verify": {"passed": true, "details": "verify command exited 0"},
            "fixture": {"source_path": fixture.path().display().to_string()},
        })
        .to_string(),
    )
    .unwrap();
    let s = compute_from_dir(run.path(), flows.path()).unwrap();
    assert!(!s.verify_ungated);
}


/// Why: #3014.
#[test]
fn an_interrupted_run_reports_what_completed_and_says_it_was_interrupted() {
    let run = tempfile::TempDir::new().unwrap();
    let flows = tempfile::TempDir::new().unwrap();
    std::fs::write(
        run.path().join("trajectory.jsonl"),
        format!(
            "{}{}{}",
            line(serde_json::json!({"type": "dispatch.start", "ts": 1_000_000u64, "model": "test-model"})),
            line(serde_json::json!({"type": "model.completed", "seq": 1, "ts": 1_004_000u64,
                "usage": {"prompt_tokens": 100, "completion_tokens": 40, "total_tokens": 140}})),
            line(serde_json::json!({"type": "dispatch.complete", "ts": 1_005_000u64,
                "result": darkmux_trajectory::RESULT_INTERRUPTED, "wall_ms": 5_000})),
        ),
    )
    .unwrap();
    let s = compute_from_dir(run.path(), flows.path()).unwrap();
    assert_eq!(s.result.as_deref(), Some("interrupted"));
    assert_eq!(s.turns, 1, "what completed is reported");
    assert!(
        s.unreconciled().iter().any(|r| r.contains("interrupted")),
        "the caveat prints with the figures: {:?}",
        s.unreconciled()
    );
    assert!(crate::lab::stats_set::flags(&s).contains(&"INTERRUPTED"), "and the table flags it");
}

#[test]
fn a_run_that_ended_on_its_own_is_not_flagged_interrupted() {
    let s = compute_from_dir(run_at(1_000_000, 5_000).path(), tempfile::TempDir::new().unwrap().path()).unwrap();
    assert!(!s.unreconciled().iter().any(|r| r.contains("interrupted")));
    assert!(!crate::lab::stats_set::flags(&s).contains(&"INTERRUPTED"));
}


fn output(seq: u64, ts: u64, g: u64) -> String {
    line(serde_json::json!({
        "type": "model.partial", "seq": seq, "ts": ts,
        "cumulative_chars": 0, "delta_chars": 0, "generated_chars": g
    }))
}

fn streamed(seq: u64, t0: u64, first: u64, t1: u64) -> String {
    format!("{}{}{}{}", stream(seq, t0, None), output(seq, first, 4), output(seq, first + 1, 40), stream_end(seq, t1))
}

fn stream_end(seq: u64, t1: u64) -> String {
    line(serde_json::json!({"type": "model.streaming.end", "seq": seq, "ts": t1}))
}

fn prompt(seq: u64, prompt_tokens: u64, ct: u64) -> String {
    line(serde_json::json!({
        "type": "model.completed", "seq": seq,
        "usage": {"prompt_tokens": prompt_tokens, "completion_tokens": ct}
    }))
}

/// Why: #3352.
#[test]
fn decode_speed_leaves_out_the_wait_for_the_first_token() {
    // Two billed streams of 1,000 tokens, 10 s and 8 s long, waiting 8 s and 2 s: decode runs over 2 + 6 = 8 s.
    let traj = format!(
        "{}{}{}{}",
        streamed(1, 0, 8_000, 10_000),
        prompt(1, 6_000, 1_000),
        streamed(2, 20_000, 22_000, 28_000),
        prompt(2, 48_000, 1_000),
    );
    let s = stats(&traj, 60_000);
    assert_eq!(s.tok_per_s, Some(111.1), "over the whole 18s, as before");
    assert_eq!(s.decode_tok_per_s, Some(250.0), "2,000 tokens over the 8s after the first token");
    assert_eq!(s.prefill_ms_billed, Some(10_000));
    assert_eq!(s.first_token_ms_median, Some(5_000), "the median of 8s and 2s");
    assert_eq!(s.first_token_ms_max, Some(8_000));
    assert_eq!(s.context_peak_tokens, Some(48_000));
}

#[test]
fn decode_speed_uses_the_billed_streams_only() {
    let traj = format!(
        "{}{}{}{}",
        streamed(1, 0, 70_000, 80_000),
        completed(1, None, 0),
        streamed(2, 80_000, 90_000, 100_000),
        completed(2, Some(2_000), 0),
    );
    let s = stats(&traj, 120_000);
    assert_eq!(s.prefill_ms_billed, Some(10_000));
    assert_eq!(s.decode_tok_per_s, Some(200.0), "2,000 tokens over the billed stream's last 10s");
    assert_eq!(s.first_token_ms_median, Some(10_000), "the unbilled stream's wait is not a measured one");
}

/// After the only chunk the stream is just teardown; dividing by it read 200,000 tok/s. Why: #3953.
#[test]
fn a_reply_in_one_chunk_is_left_out_of_decode_speed() {
    let traj = format!(
        "{}{}{}{}{}{}",
        stream(1, 0, None),
        output(1, 1_000, 900),
        stream_end(1, 1_001),
        prompt(1, 6_000, 200),
        streamed(2, 10_000, 12_000, 20_000),
        prompt(2, 7_000, 800),
    );
    let s = stats(&traj, 30_000);
    assert_eq!(s.decode_tok_per_s, Some(100.0), "800 tokens over stream 2's 8s, not 1,000 over 8.001s");
    assert_eq!(s.prefill_ms_billed, Some(2_000), "the same streams decode uses");
    assert_eq!(s.first_token_ms_median, Some(1_500), "both waits are measurements");
    let alone = stats(&format!("{}{}{}{}", stream(1, 0, None), output(1, 1_000, 900), stream_end(1, 1_001), prompt(1, 6_000, 200)), 5_000);
    assert_eq!(alone.decode_tok_per_s, None, "no stream to measure decode on");
    assert_eq!(alone.prefill_ms_billed, None, "null exactly when decode is");
    assert_eq!(alone.first_token_ms_max, Some(1_000));
}

/// Why: #3352.
#[test]
fn with_no_first_output_mark_decode_and_first_token_are_null_not_guessed() {
    let traj = format!("{}{}", stream(1, 0, Some(10_000)), prompt(1, 6_000, 1_000));
    let s = stats(&traj, 20_000);
    assert_eq!(s.tok_per_s, Some(100.0));
    assert_eq!(s.decode_tok_per_s, None);
    assert_eq!(s.prefill_ms_billed, None);
    assert_eq!(s.first_token_ms_median, None);
    assert_eq!(s.first_token_ms_max, None);
    assert_eq!(s.context_peak_tokens, Some(6_000));
    let mixed = format!(
        "{}{}{}{}",
        streamed(1, 0, 2_000, 10_000),
        prompt(1, 6_000, 1_000),
        stream(2, 20_000, Some(30_000)),
        prompt(2, 7_000, 1_000),
    );
    let m = stats(&mixed, 40_000);
    assert_eq!(m.decode_tok_per_s, None, "one stream unmarked: its split is unknown, so the run's is");
    assert_eq!(m.prefill_ms_billed, None);
    assert_eq!(m.first_token_ms_median, Some(2_000), "the marked stream's wait is still a measurement");
}


/// Bills 800 tokens over 8 s while this machine's GPU reads busy throughout.
fn busy_run(model: &str, snapshot: Option<serde_json::Value>) -> RunStats {
    let start = 1_000 * MIN;
    let run = tempfile::TempDir::new().unwrap();
    let traj = format!(
        "{}{}{}{}",
        line(serde_json::json!({"type": "dispatch.start", "ts": start, "model": model})),
        stream(1, start + 1_000, Some(start + 9_000)),
        completed(1, Some(800), 0),
        line(serde_json::json!({"type": "dispatch.complete", "ts": start + 10_000, "result": "stop", "wall_ms": 10_000})),
    );
    std::fs::write(run.path().join("trajectory.jsonl"), traj).unwrap();
    if let Some(snap) = snapshot {
        let manifest = serde_json::json!({"schema_version": 7, "ok": true, "model_hardware": snap});
        std::fs::write(run.path().join("manifest.json"), manifest.to_string()).unwrap();
    }
    let flows = tempfile::TempDir::new().unwrap();
    let body = format!("{}{}", telem(start + 2_000, 96, 40.0), telem(start + 6_000, 97, 44.0));
    flow_file(flows.path(), "d.jsonl", &body, start + MIN);
    compute_from_dir(run.path(), flows.path()).unwrap()
}

fn attributed(s: &RunStats) -> Vec<(&'static str, bool)> {
    vec![
        ("gpu_w_busy", s.gpu_w_busy.is_some()),
        ("gpu_w_max", s.gpu_w_max.is_some()),
        ("cpu_w_busy", s.cpu_w_busy.is_some()),
        ("pkg_w_busy", s.pkg_w_busy.is_some()),
        ("gpu_duty_pct", s.gpu_duty_pct.is_some()),
        ("pkg_j_per_1k_tokens", s.pkg_j_per_1k_tokens.is_some()),
        ("thermal_states_busy", !s.thermal_states_busy.is_empty()),
        ("cpu_speed_limit_min", s.cpu_speed_limit_min.is_some()),
        ("mem_pct_busy_max", s.mem_pct_busy_max.is_some()),
    ]
}

fn served(from: &str, hardware: Option<&str>) -> serde_json::Value {
    let mut entry = serde_json::json!({"model": "m", "from": from, "endpoint": "e"});
    if let Some(h) = hardware {
        entry["hardware"] = h.into();
    }
    if from == "provider" {
        entry["provider"] = "Anthropic API".into();
    }
    serde_json::json!([entry])
}

/// Why: #3644.
#[test]
fn a_hosted_run_reports_no_host_figures_as_its_own() {
    let s = busy_run("m", Some(served("provider", Some("unknown"))));
    assert_eq!(s.hardware, Some(darkmux_types::Hardware::Unknown));
    for (field, present) in attributed(&s) {
        assert!(!present, "{field} is this machine's, not the hosted run's");
        let why = s.host_unmeasured.get(field).unwrap_or_else(|| panic!("{field} says why it is absent"));
        assert!(why.contains("another machine served"), "{field}: {why}");
    }
    assert_eq!((s.busy_ms, s.pkg_j_busy, s.throttled_samples), (None, None, 0));
    let mine = s.this_machine.as_ref().expect("this machine's own readings are kept");
    assert_eq!((mine.gpu_w_busy, mine.gpu_w_max, mine.gpu_duty_pct), (Some(42.0), Some(44.0), Some(100.0)));
    assert_eq!(mine.pkg_w_busy, Some(47.0));
    assert_eq!(mine.thermal_states_busy.get("nominal"), Some(&2));
    assert_eq!(s.tok_per_s, Some(100.0), "the run's own work is still measured");
}

/// Why: #3644.
#[test]
fn a_remote_peer_run_reports_no_host_figures_as_its_own() {
    let s = busy_run("m", Some(served("endpoint", Some("unknown"))));
    assert_eq!(s.hardware, Some(darkmux_types::Hardware::Unknown));
    assert!(attributed(&s).iter().all(|(_, present)| !present), "{:?}", attributed(&s));
    assert!(s.this_machine.is_some());
}

#[test]
fn a_local_run_keeps_its_host_figures() {
    for snap in [served("managed", Some("submitting-machine")), served("endpoint", Some("submitting-machine"))] {
        let s = busy_run("darkmux:m", Some(snap));
        assert_eq!(s.hardware, Some(darkmux_types::Hardware::SubmittingMachine));
        assert!(attributed(&s).iter().all(|(_, present)| *present), "{:?}", attributed(&s));
        assert_eq!(s.pkg_j_per_1k_tokens, Some(470.0), "47 W over 8 s for 800 tokens");
        assert!(s.this_machine.is_none());
        assert!(!s.unreconciled().iter().any(|c| c.contains("which machine")), "{:?}", s.unreconciled());
    }
}

/// Why: #3644.
#[test]
fn a_run_with_unrecorded_hardware_withholds_its_host_figures() {
    for s in [busy_run("m", None), busy_run("m", Some(served("endpoint", None)))] {
        assert_eq!(s.hardware, None);
        for (field, present) in attributed(&s) {
            assert!(!present, "{field} cannot be attributed to a run with no hardware");
            let why = s.host_unmeasured.get(field).unwrap_or_else(|| panic!("{field} says why it is absent"));
            assert_eq!(why, "this run recorded no hardware, so this machine's readings can't be attributed to it");
        }
        assert_eq!(s.this_machine.as_ref().and_then(|m| m.pkg_w_busy), Some(47.0), "this machine's readings are kept apart");
        assert_eq!(s.compactor_calls_here, Some(0), "no compaction: no model work on this machine");
        assert!(!s.unreconciled().iter().any(|c| c.contains("which machine")), "{:?}", s.unreconciled());
    }
}

/// Why: #3644.
#[test]
fn the_runs_model_is_found_in_the_snapshot() {
    use darkmux_types::Hardware::{SubmittingMachine, Unknown};
    let entry = |model: &str, identifier: Option<&str>, hardware: &str| {
        let mut e = serde_json::json!({"model": model, "from": "endpoint", "hardware": hardware});
        if let Some(i) = identifier {
            e["identifier"] = i.into();
        }
        serde_json::from_value::<crate::lab::manifest::ModelHardware>(e).unwrap()
    };
    let mixed = [entry("a", None, "unknown"), entry("b", Some("b-id"), "submitting-machine")];
    assert_eq!(served_hardware(Some(&mixed), Some("darkmux:a")), Some(Unknown));
    assert_eq!(served_hardware(Some(&mixed), Some("b-id")), Some(SubmittingMachine));
    assert_eq!(served_hardware(Some(&mixed), Some("c")), None, "the entries disagree, so nothing is decided");
    let agree = [entry("a", None, "unknown"), entry("b", None, "unknown")];
    assert_eq!(served_hardware(Some(&agree), Some("flint")), Some(Unknown), "every entry says the same");
    assert_eq!(served_hardware(Some(&[]), Some("a")), None);
    assert_eq!(served_hardware(None, Some("a")), None);
}

#[test]
fn a_hosted_run_without_telemetry_keeps_nothing_apart() {
    let mut s = stats("", 10_000);
    attribute_host(&mut s, Some(darkmux_types::Hardware::Unknown));
    assert_eq!(s.hardware, Some(darkmux_types::Hardware::Unknown));
    assert_eq!(s.this_machine, None);
    assert!(s.host_unmeasured.is_empty(), "{:?}", s.host_unmeasured);
}

#[test]
fn unrecorded_hardware_without_telemetry_withholds_nothing() {
    let mut s = stats("", 10_000);
    attribute_host(&mut s, None);
    assert_eq!((s.hardware, s.this_machine.as_ref()), (None, None));
    assert!(s.host_unmeasured.is_empty(), "{:?}", s.host_unmeasured);
}

/// Why: #3644.
#[test]
fn the_wire_name_tells_a_managed_model_from_a_peers_of_the_same_name() {
    use darkmux_types::Hardware::{SubmittingMachine, Unknown};
    let both = serde_json::json!([
        {"model": "qwen3", "from": "managed", "hardware": "submitting-machine"},
        {"model": "qwen3", "from": "endpoint", "hardware": "unknown", "endpoint": "peer"},
    ]);
    let peer = busy_run("qwen3", Some(both.clone()));
    assert_eq!(peer.hardware, Some(Unknown));
    assert_eq!((peer.pkg_w_busy, peer.pkg_j_per_1k_tokens), (None, None), "the peer's run keeps none of this machine's draw");
    let here = busy_run("darkmux:qwen3", Some(both));
    assert_eq!(here.hardware, Some(SubmittingMachine));
    assert_eq!((here.pkg_w_busy, here.pkg_j_per_1k_tokens), (Some(47.0), Some(470.0)));
}

/// Why: #3644.
#[test]
fn a_name_several_entries_match_decides_nothing() {
    let entry = |hardware: &str, endpoint: &str| {
        serde_json::from_value::<crate::lab::manifest::ModelHardware>(
            serde_json::json!({"model": "qwen3", "from": "endpoint", "hardware": hardware, "endpoint": endpoint}),
        )
        .unwrap()
    };
    let two = [entry("unknown", "peer"), entry("submitting-machine", "splash")];
    assert_eq!(served_hardware(Some(&two), Some("qwen3")), None);
    assert_eq!(served_hardware(Some(&two), Some("darkmux:qwen3")), None, "no managed entry, and the fallback is ambiguous");
    let one = [entry("unknown", "peer")];
    assert_eq!(
        served_hardware(Some(&one), Some("darkmux:qwen3")),
        Some(darkmux_types::Hardware::Unknown),
        "the stripped name, when exactly one entry matches it"
    );
}

fn snapshot_of(registry: serde_json::Value) -> serde_json::Value {
    let mut reg: darkmux_types::ProfileRegistry = serde_json::from_value(registry).unwrap();
    reg.materialize_endpoints();
    serde_json::to_value(crate::lab::manifest::model_hardware_of(&reg.profiles["p"])).unwrap()
}

/// Why: #3644.
#[test]
fn entries_that_agree_decide_even_when_several_match() {
    use darkmux_types::Hardware::{SubmittingMachine, Unknown};
    let providers = snapshot_of(serde_json::json!({
        "profiles": {"p": {"models": [{"id": "qwen3", "n_ctx": 32768},
            {"id": "claude-opus-4", "endpoint": "anthropic"}, {"id": "claude-opus-4", "endpoint": "router"}]}},
        "endpoints": {"anthropic": {"url": "https://api.anthropic.com/v1"}, "router": {"url": "https://openrouter.ai/api/v1"}}}));
    let hosted = busy_run("claude-opus-4", Some(providers));
    assert_eq!(hosted.hardware, Some(Unknown));
    assert_eq!((hosted.pkg_w_busy, hosted.pkg_j_per_1k_tokens), (None, None));
    let peers = snapshot_of(serde_json::json!({
        "profiles": {"p": {"models": [{"id": "qwen3", "n_ctx": 32768},
            {"id": "qwen3.8", "endpoint": "lms"}, {"id": "qwen3.8", "endpoint": "splash"}]}},
        "endpoints": {"lms": {"url": "http://studio.local:1234/v1", "hardware": "unknown"},
            "splash": {"url": "http://studio.local:8080/v1", "hardware": "unknown"}}}));
    let peer = busy_run("qwen3.8", Some(peers));
    assert_eq!(peer.hardware, Some(Unknown));
    assert_eq!(peer.pkg_w_busy, None);
    let twice = serde_json::json!([
        {"model": "qwen3", "from": "managed", "hardware": "submitting-machine"},
        {"model": "qwen3", "from": "managed", "hardware": "submitting-machine"},
    ]);
    let here = busy_run("darkmux:qwen3", Some(twice));
    assert_eq!(here.hardware, Some(SubmittingMachine));
    assert_eq!(here.pkg_w_busy, Some(47.0));
}

/// Why: #3644.
#[test]
fn a_hosted_runs_compactor_calls_on_this_machine_are_counted() {
    let call = |model: &str| line(serde_json::json!({"type": "compaction.call", "generation": 1, "ts": 5, "requested_model": model}));
    let snap: Vec<crate::lab::manifest::ModelHardware> = serde_json::from_value(serde_json::json!([
        {"model": "claude-opus-4", "from": "provider", "hardware": "unknown", "provider": "Anthropic API"},
        {"model": "qwen3-4b", "from": "managed", "hardware": "submitting-machine"},
    ]))
    .unwrap();
    let traj = |calls: &[&str]| calls.iter().map(|m| call(m)).collect::<String>();
    assert_eq!(compactor_calls_here(&traj(&[]), Some(&snap)), Some(0));
    assert_eq!(compactor_calls_here(&traj(&["darkmux:qwen3-4b", "darkmux:qwen3-4b"]), Some(&snap)), Some(2));
    assert_eq!(compactor_calls_here(&traj(&["claude-opus-4"]), Some(&snap)), Some(0), "a compactor also served elsewhere");
    assert_eq!(compactor_calls_here(&traj(&["default-compactor"]), Some(&snap)), None, "a model the record does not place");
    assert_eq!(compactor_calls_here(&traj(&["darkmux:qwen3-4b"]), None), None);
    assert_eq!(compactor_calls_here(&traj(&[]), None), Some(0), "no compaction, no local model work");
}

/// Why: #3644.
#[test]
fn compactor_calls_here_is_read_only_for_a_run_served_elsewhere() {
    let hosted = busy_run("m", Some(served("provider", Some("unknown"))));
    assert_eq!(hosted.compactor_calls_here, Some(0));
    let local = busy_run("darkmux:m", Some(served("managed", Some("submitting-machine"))));
    assert_eq!(local.compactor_calls_here, None);
    assert_eq!(busy_run("m", None).compactor_calls_here, Some(0), "read for a run with no hardware too");
}

/// Why: #3644.
#[test]
fn a_compaction_that_got_no_reply_still_counts_as_work_here() {
    let start = |model: Option<&str>| {
        let mut e = serde_json::json!({"type": "compaction.start", "generation": 1, "ts": 5});
        if let Some(m) = model {
            e["requested_model"] = m.into();
        }
        line(e)
    };
    let call = line(serde_json::json!({"type": "compaction.call", "generation": 1, "ts": 6, "requested_model": "darkmux:qwen3-4b"}));
    let snap: Vec<crate::lab::manifest::ModelHardware> = serde_json::from_value(serde_json::json!([
        {"model": "claude-opus-4", "from": "provider", "hardware": "unknown", "provider": "Anthropic API"},
        {"model": "qwen3-4b", "from": "managed", "hardware": "submitting-machine"},
    ]))
    .unwrap();
    let timed_out = start(Some("darkmux:qwen3-4b"));
    assert_eq!(compactor_calls_here(&timed_out, Some(&snap)), Some(1), "a start with no reply drew here");
    let answered = format!("{}{call}", start(Some("darkmux:qwen3-4b")));
    assert_eq!(compactor_calls_here(&answered, Some(&snap)), Some(1), "a start and its reply are one compaction");
    assert_eq!(compactor_calls_here(&start(None), Some(&snap)), None, "a start naming no model cannot be placed");
    assert_eq!(compactor_calls_here(&call, Some(&snap)), Some(1), "a trajectory with replies and no starts");
}

/// Why: #3953.
#[test]
fn a_flint_run_is_its_managed_entry_beside_a_hosted_seat() {
    let snap = snapshot_of(serde_json::json!({
        "profiles": {"p": {"models": [{"id": "flint-int4", "n_ctx": 262144, "endpoint": "fl"},
            {"id": "claude-opus-4", "endpoint": "anthropic"}]}},
        "endpoints": {"fl": {"managed": "flint", "port": 8092}, "anthropic": {"url": "https://api.anthropic.com/v1"}}}));
    let snapshot: Vec<crate::lab::manifest::ModelHardware> = serde_json::from_value(snap.clone()).unwrap();
    assert_eq!(served_hardware(Some(&snapshot), Some("flint")), Some(darkmux_types::Hardware::SubmittingMachine));
    let by = crate::lab::submit::served_by("r1", "flint", Some(&snapshot), &[], None).unwrap();
    assert_eq!(by.hardware, darkmux_types::Hardware::SubmittingMachine, "run stats and lab submit agree");
    let s = busy_run("flint", Some(snap));
    assert_eq!((s.hardware, s.pkg_w_busy), (Some(darkmux_types::Hardware::SubmittingMachine), Some(47.0)));
}
