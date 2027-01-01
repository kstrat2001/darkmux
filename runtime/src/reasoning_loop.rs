//! Reasoning-side repetition across turns, the cycle detector's sibling: #461.
//! Why exact hashes and a permissive re-arm: #461, #476. Why `DefaultHasher`: #3894.

use std::collections::hash_map::DefaultHasher;
use std::collections::VecDeque;
use std::hash::{Hash, Hasher};

/// Matches the cycle detector's default: #418.
pub const DEFAULT_WINDOW_SIZE: usize = 10;

/// Matches the cycle detector's default: #418.
pub const DEFAULT_WARN_THRESHOLD: usize = 3;

/// Short notes repeat naturally, so they do not count: #461.
pub const DEFAULT_MIN_REASONING_LEN: usize = 80;

/// Warning and feedback only, no bail: #461.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReasoningLoopSignal {
    /// Edge-triggered until a different hash lands: #476.
    Suspected {
        count: usize,
        window_size: usize,
    },
}

pub struct ReasoningLoopDetector {
    window: VecDeque<u64>,
    window_size: usize,
    warn_threshold: usize,
    min_reasoning_len: usize,
    /// Suppresses recurrence until a different hash lands: #476.
    last_fired_hash: Option<u64>,
}

impl ReasoningLoopDetector {
    pub fn new() -> Self {
        Self::with_params(
            DEFAULT_WINDOW_SIZE,
            DEFAULT_WARN_THRESHOLD,
            DEFAULT_MIN_REASONING_LEN,
        )
    }

    pub fn with_params(
        window_size: usize,
        warn_threshold: usize,
        min_reasoning_len: usize,
    ) -> Self {
        Self {
            window: VecDeque::with_capacity(window_size),
            window_size,
            warn_threshold,
            min_reasoning_len,
            last_fired_hash: None,
        }
    }

    /// `Some` on a hash's first crossing of the threshold, `None` otherwise: #476.
    pub fn record(&mut self, reasoning: &str) -> Option<ReasoningLoopSignal> {
        let normalized = normalize(reasoning);
        if normalized.len() < self.min_reasoning_len {
            return None;
        }
        let hash = hash_text(&normalized);

        if self.window.len() >= self.window_size {
            self.window.pop_front();
        }
        self.window.push_back(hash);

        let count = self.window.iter().filter(|h| **h == hash).count();
        if count >= self.warn_threshold && Some(hash) != self.last_fired_hash {
            self.last_fired_hash = Some(hash);
            return Some(ReasoningLoopSignal::Suspected {
                count,
                window_size: self.window_size,
            });
        }

        // A different hash clears the suppression: #476.
        if Some(hash) != self.last_fired_hash {
            self.last_fired_hash = None;
        }

        None
    }
}

impl Default for ReasoningLoopDetector {
    fn default() -> Self {
        Self::new()
    }
}

/// Case and whitespace drift must not break the match: #461.
fn normalize(s: &str) -> String {
    let lower = s.to_lowercase();
    let mut out = String::with_capacity(lower.len());
    let mut last_was_ws = true;
    for c in lower.chars() {
        if c.is_whitespace() {
            if !last_was_ws {
                out.push(' ');
                last_was_ws = true;
            }
        } else {
            out.push(c);
            last_was_ws = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn hash_text(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn long_reasoning(seed: &str) -> String {
        format!(
            "{} - reasoning about the auth flow before making the edit, \
             want to make sure I understand the existing pattern first",
            seed
        )
    }

    #[test]
    fn empty_reasoning_does_not_record() {
        let mut d = ReasoningLoopDetector::new();
        for _ in 0..5 {
            assert_eq!(d.record(""), None);
        }
    }

    #[test]
    fn whitespace_only_reasoning_does_not_record() {
        let mut d = ReasoningLoopDetector::new();
        for _ in 0..5 {
            assert_eq!(d.record("   \n\t   "), None);
        }
    }

    #[test]
    fn too_short_reasoning_does_not_record() {
        let mut d = ReasoningLoopDetector::new();
        for _ in 0..5 {
            assert_eq!(d.record("Now let me check this."), None);
        }
    }

    #[test]
    fn three_identical_reasonings_fires_suspected() {
        let mut d = ReasoningLoopDetector::new();
        let r = long_reasoning("turn one");
        assert_eq!(d.record(&r), None, "1st call: count=1, no signal");
        assert_eq!(d.record(&r), None, "2nd call: count=2, still no signal");
        let sig = d.record(&r);
        match sig {
            Some(ReasoningLoopSignal::Suspected { count, window_size }) => {
                assert_eq!(count, 3, "3rd call crosses threshold");
                assert_eq!(window_size, DEFAULT_WINDOW_SIZE);
            }
            None => panic!("expected Suspected on 3rd identical reasoning"),
        }
    }

    #[test]
    fn whitespace_drift_collapses_to_same_hash() {
        let mut d = ReasoningLoopDetector::new();
        let base = "Reasoning about the auth flow before making the edit. The pattern is X — \
                    same line of thought as before, want to make sure the existing approach holds.";
        let upper = "REASONING ABOUT THE AUTH FLOW BEFORE MAKING THE EDIT. THE PATTERN IS X — \
                     SAME LINE OF THOUGHT AS BEFORE, WANT TO MAKE SURE THE EXISTING APPROACH HOLDS.";
        let weird_ws = "reasoning  about the auth  flow   before making the edit.\n\nThe pattern \
                        is X — same line of thought  as before, want to   make sure the existing \
                        approach holds.";
        d.record(base);
        d.record(upper);
        let sig = d.record(weird_ws);
        assert!(
            matches!(sig, Some(ReasoningLoopSignal::Suspected { count: 3, .. })),
            "case + whitespace normalization should collapse the three reasonings to identical \
             hashes: {sig:?}"
        );
    }

    #[test]
    fn three_distinct_reasonings_do_not_fire() {
        let mut d = ReasoningLoopDetector::new();
        for seed in &["alpha", "beta", "gamma"] {
            let r = long_reasoning(seed);
            assert_eq!(d.record(&r), None);
        }
    }

    #[test]
    fn edge_triggered_suppresses_continued_recurrence() {
        let mut d = ReasoningLoopDetector::new();
        let r = long_reasoning("stuck");
        d.record(&r);
        d.record(&r);
        let fired = d.record(&r);
        assert!(fired.is_some(), "first crossing fires");
        assert_eq!(d.record(&r), None, "edge-trigger should suppress");
        assert_eq!(d.record(&r), None, "edge-trigger should still suppress");
    }

    #[test]
    fn different_pattern_after_firing_can_re_arm_detector() {
        let mut d = ReasoningLoopDetector::new();
        let stuck = long_reasoning("stuck");
        d.record(&stuck);
        d.record(&stuck);
        d.record(&stuck); // fires
        let different = long_reasoning("different");
        d.record(&different); // count=1 for new pattern, clears suppression
        d.record(&different); // count=2
        let resig = d.record(&different);
        assert!(
            matches!(resig, Some(ReasoningLoopSignal::Suspected { count: 3, .. })),
            "new pattern hitting threshold should fire after suppression clears: {resig:?}"
        );
    }

    #[test]
    fn sliding_window_drops_oldest_entries() {
        let mut d = ReasoningLoopDetector::with_params(3, 3, DEFAULT_MIN_REASONING_LEN);
        let a = long_reasoning("a");
        let b = long_reasoning("b");
        d.record(&a); // window: [a]
        d.record(&b); // window: [a, b]
        d.record(&b); // window: [a, b, b]
        d.record(&b); // window: [b, b, b]  ← `a` dropped; threshold crossed for b
        let mut d = ReasoningLoopDetector::with_params(3, 3, DEFAULT_MIN_REASONING_LEN);
        d.record(&a);
        d.record(&b);
        d.record(&b);
        let sig = d.record(&b);
        assert!(
            matches!(sig, Some(ReasoningLoopSignal::Suspected { count: 3, .. })),
            "fourth recording (3rd b in window) should fire: {sig:?}"
        );
    }

    #[test]
    fn returning_pattern_after_full_window_rotation_re_fires() {
        // Pins the permissive re-arm on purpose; the strict alternative is #476.
        let mut d = ReasoningLoopDetector::new();
        let stuck = long_reasoning("stuck");
        d.record(&stuck);
        d.record(&stuck);
        let first_fire = d.record(&stuck);
        assert!(first_fire.is_some(), "first crossing fires");

        let divergent = long_reasoning("brief sidebar");
        d.record(&divergent);

        let refire = d.record(&stuck);
        assert!(
            refire.is_some(),
            "returning stuck pattern re-fires after a single divergence; \
             see #476 for the tighter alternative: {refire:?}"
        );
        assert_eq!(
            d.record(&stuck),
            None,
            "suppression re-engages immediately after the re-fire"
        );
    }

    #[test]
    fn min_reasoning_len_is_per_normalized_form() {
        let mut d = ReasoningLoopDetector::with_params(10, 3, 50);
        let s = format!("{:>40}{:<40}", "  ", "short note.");
        for _ in 0..5 {
            assert_eq!(d.record(&s), None);
        }
    }
}


use darkmux_trajectory::DEGENERATE_TAIL_RATIO;

/// Distinct-window ratio over the tail of one slice; `None` (too short) means clean.
/// Why the tail, and why it sees repetition, not lack of progress: #1221, #2228.
pub fn tail_repetition_ratio(slice: &str, window: usize, tail: usize) -> Option<f32> {
    let toks: Vec<&str> = slice.split_whitespace().collect();
    let start = toks.len().saturating_sub(tail);
    let t = &toks[start..];
    if t.len() < window.saturating_mul(3) {
        return None;
    }
    let windows: Vec<String> = t.windows(window).map(|w| w.join(" ")).collect();
    let distinct: std::collections::HashSet<&String> = windows.iter().collect();
    Some(distinct.len() as f32 / windows.len() as f32)
}

/// Derived from the interval, so the verbatim floor stays under the threshold at any
/// interval: #3894.
pub const TAIL_SAMPLE_INTERVALS: usize = 8;

/// The window the separation was measured at: #1221.
pub const TAIL_WINDOW_TOKENS: usize = 12;

pub fn tail_sample_tokens(checkpoint_interval: u32) -> usize {
    (checkpoint_interval as usize).saturating_mul(TAIL_SAMPLE_INTERVALS)
}

// Why a char-level fallback for whitespace-free tails, and its measured separation: #2245.

/// The density past which whitespace tokens stop resolving content; load-bearing on
/// markup-shaped units: #2245.
pub const TOKENIZER_BLIND_CHARS_PER_TOKEN: f32 = 32.0;

/// Lower than the token metric's, because legitimate whitespace-free content clusters
/// lower: #2245.
pub const DEGENERATE_CHAR_RATIO: f32 = 0.09;

/// Why 24: #2245.
pub const TAIL_WINDOW_CHARS: usize = 24;

/// Chars per token when sizing the char tail; 12 overestimates the worst measured
/// class, the safe direction: #2245.
pub const TAIL_CHARS_PER_TOKEN: usize = 12;

pub fn tail_sample_chars(checkpoint_interval: u32) -> usize {
    tail_sample_tokens(checkpoint_interval).saturating_mul(TAIL_CHARS_PER_TOKEN)
}

fn tail_chars(slice: &str, tail: usize) -> Vec<char> {
    let mut v: Vec<char> = slice.chars().rev().take(tail).collect();
    v.reverse();
    v
}

/// Whether the token metric has anything to work with: #2245.
fn chars_per_whitespace_token(tail: &[char]) -> f32 {
    let mut tokens = 0usize;
    let mut in_tok = false;
    for c in tail {
        if c.is_whitespace() {
            in_tok = false;
        } else {
            if !in_tok {
                tokens += 1;
            }
            in_tok = true;
        }
    }
    if tokens == 0 {
        // All whitespace has nothing to judge, so it is not blind: #2245.
        return 0.0;
    }
    tail.len() as f32 / tokens as f32
}

/// The token ratio's shape at char granularity, over chars, never bytes; `None` means
/// clean: #2245.
pub fn tail_char_repetition_ratio(slice: &str, window: usize, tail: usize) -> Option<f32> {
    let t = tail_chars(slice, tail);
    if t.len() < window.saturating_mul(3) {
        return None;
    }
    let windows: std::collections::HashSet<&[char]> = t.windows(window).collect();
    Some(windows.len() as f32 / (t.len() - window + 1) as f32)
}

/// Measured over the same tail the fallback judges: #2245.
pub fn tokenization_is_blind(slice: &str, checkpoint_interval: u32) -> bool {
    let t = tail_chars(slice, tail_sample_chars(checkpoint_interval));
    chars_per_whitespace_token(&t) >= TOKENIZER_BLIND_CHARS_PER_TOKEN
}

/// The token metric first, unchanged; then the char fallback where it is blind, which
/// can only turn clean into degenerate. What it misses: #2245.
pub fn slice_is_degenerate(slice: &str, checkpoint_interval: u32) -> bool {
    if let Some(r) =
        tail_repetition_ratio(slice, TAIL_WINDOW_TOKENS, tail_sample_tokens(checkpoint_interval))
    {
        if f64::from(r) < DEGENERATE_TAIL_RATIO {
            return true;
        }
    }
    if !tokenization_is_blind(slice, checkpoint_interval) {
        return false;
    }
    match tail_char_repetition_ratio(
        slice,
        TAIL_WINDOW_CHARS,
        tail_sample_chars(checkpoint_interval),
    ) {
        None => false,
        Some(r) => r < DEGENERATE_CHAR_RATIO,
    }
}

/// The token ratio and the verdict, so the ratio is recorded on every observation;
/// `slice_is_degenerate` still decides: #2844.
pub fn measure_and_judge(slice: &str, checkpoint_interval: u32) -> (Option<f32>, bool) {
    let ratio = tail_repetition_ratio(
        slice,
        TAIL_WINDOW_TOKENS,
        tail_sample_tokens(checkpoint_interval),
    );
    (ratio, slice_is_degenerate(slice, checkpoint_interval))
}

#[cfg(test)]
mod degeneracy_tests {
    use super::*;

    #[test]
    fn an_exact_loop_is_degenerate() {
        let looping = "I should check the guard. ".repeat(200);
        assert!(slice_is_degenerate(&looping, 1000));
    }

    #[test]
    fn a_two_phrase_cycle_is_degenerate() {
        let looping = "Check the guard. Verify the path. ".repeat(120);
        assert!(slice_is_degenerate(&looping, 1000));
    }

    #[test]
    fn ordinary_varied_reasoning_is_clean() {
        let productive: String = (0..300)
            .map(|i| format!("Step {i}: inspect symbol_{i} in module_{i} and note its guard. "))
            .collect();
        assert!(!slice_is_degenerate(&productive, 1000));
    }

    #[test]
    fn a_slice_too_short_to_judge_is_treated_as_clean() {
        assert_eq!(tail_repetition_ratio("only a few words here", 12, 400), None);
        assert!(!slice_is_degenerate("only a few words here", 1000));
    }

    #[test]
    fn the_threshold_sits_far_from_both_measured_clusters() {
        let looping = "same phrase again and again ".repeat(150);
        let productive: String = (0..300)
            .map(|i| format!("Distinct observation number {i} about a different symbol. "))
            .collect();
        let lr = tail_repetition_ratio(&looping, TAIL_WINDOW_TOKENS, tail_sample_tokens(1000)).unwrap();
        let pr = tail_repetition_ratio(&productive, TAIL_WINDOW_TOKENS, tail_sample_tokens(1000)).unwrap();
        assert!(f64::from(lr) < DEGENERATE_TAIL_RATIO, "loop {lr} must be below {DEGENERATE_TAIL_RATIO}");
        assert!(pr > 0.9, "productive {pr} must be near 1.0");
    }
}

#[cfg(test)]
mod checkpoint_gate_sensitivity {
    use super::*;

    #[test]
    fn verbatim_looping_fires_at_every_interval() {
        for interval in [250u32, 500, 1000, 2000, 4000] {
            let slice: String = (0..interval).map(|j| format!("v{j} ")).collect();
            let looping = slice.repeat(20);
            let r = tail_repetition_ratio(
                &looping,
                TAIL_WINDOW_TOKENS,
                tail_sample_tokens(interval),
            )
            .expect("a 20x repeat is long enough to judge");
            assert!(
                f64::from(r) < DEGENERATE_TAIL_RATIO,
                "verbatim looping at interval={interval} scored {r:.4}, which is NOT \
                 below the {DEGENERATE_TAIL_RATIO} threshold — the gate cannot fire on \
                 the exact failure it exists to catch"
            );
            assert!(
                slice_is_degenerate(&looping, interval),
                "interval={interval}: the gate must call verbatim looping degenerate"
            );
        }
    }

    #[test]
    fn novel_reasoning_never_fires_however_long() {
        for interval in [250u32, 1000, 4000] {
            let novel: String = (0..interval * 10).map(|j| format!("w{j} ")).collect();
            assert!(
                !slice_is_degenerate(&novel, interval),
                "interval={interval}: novel reasoning must never be called degenerate"
            );
        }
    }
}

#[cfg(test)]
mod degeneracy_charlevel_tests {
    use super::*;


    /// SplitMix64.
    fn prng(seed: u64) -> impl FnMut() -> u64 {
        let mut s = seed;
        move || {
            s = s.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = s;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }
    }

    fn prng_bytes(n: usize, seed: u64) -> Vec<u8> {
        let mut next = prng(seed);
        (0..n).map(|_| (next() & 0xFF) as u8).collect()
    }

    fn base64(bytes: &[u8]) -> String {
        const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for c in bytes.chunks(3) {
            let b = [c[0], *c.get(1).unwrap_or(&0), *c.get(2).unwrap_or(&0)];
            let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
            out.push(A[(n >> 18) as usize & 63] as char);
            out.push(A[(n >> 12) as usize & 63] as char);
            out.push(if c.len() > 1 { A[(n >> 6) as usize & 63] as char } else { '=' });
            out.push(if c.len() > 2 { A[n as usize & 63] as char } else { '=' });
        }
        out
    }

    fn hex_digests(count: usize, seed: u64) -> String {
        let mut next = prng(seed);
        let mut out = String::new();
        for _ in 0..count {
            for _ in 0..8 {
                out.push_str(&format!("{:016x}", next()));
            }
        }
        out
    }

    fn minified_json(records: usize, seed: u64) -> String {
        let mut next = prng(seed);
        let kinds = ["file", "symbol", "module", "guard", "route", "record"];
        let verbs = ["added", "removed", "renamed", "moved", "inlined", "split"];
        let mut out = String::from("{\"findings\":[");
        for i in 0..records {
            if i > 0 {
                out.push(',');
            }
            let k = kinds[(next() % kinds.len() as u64) as usize];
            let v = verbs[(next() % verbs.len() as u64) as usize];
            out.push_str(&format!(
                "{{\"id\":{i},\"kind\":\"{k}\",\"action\":\"{v}\",\"path\":\"crates/dm-{}/src/{}_{}.rs\",\"line\":{},\"score\":{}}}",
                next() % 97,
                k,
                next() % 9973,
                next() % 4001,
                next() % 1000
            ));
        }
        out.push_str("]}");
        out
    }

    fn url_list(count: usize) -> String {
        let mut next = prng(0x51_u64);
        let mut out = String::new();
        for i in 0..count {
            out.push_str(&format!(
                "https://github.com/kstrat2001/darkmux/issues/{}#issuecomment-{}\n",
                i,
                next() % 1_000_000_000
            ));
        }
        out
    }

    /// The binding false-positive constraint: #2245.
    fn long_prefix_url_list(count: usize) -> String {
        let mut out = String::new();
        for i in 0..count {
            out.push_str(&format!(
                "https://raw.githubusercontent.com/kstrat2001/darkmux/main/crates/darkmux-crew/src/step_kinds/patterns/{i}.rs\n"
            ));
        }
        out
    }

    fn near_identical_json(count: usize) -> String {
        let mut out = String::from("[");
        for i in 0..count {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&format!(
                "{{\"kind\":\"finding\",\"severity\":\"low\",\"confirmed\":true,\"index\":{i}}}"
            ));
        }
        out.push(']');
        out
    }

    /// Whitespace-free by the language's convention, so it must stay clean: #2245.
    const CJK_PROSE: &str = concat!(
        "秋天的清晨，山谷里升起薄薄的雾气，远处的松林在微光中显出深浅不一的轮廓。溪水沿着石缝流下，声音清脆，像是有人在低声数着日子。牧羊人赶着羊群走过木桥，脚步声惊起一只灰色的水鸟，它掠过水面，向着更高的坡地飞去。",
        "城市另一端的工厂正在换班，机器的轰鸣与广播里的通知混在一起。年轻的工程师站在控制台前，盯着屏幕上跳动的曲线，思考着昨夜那次异常究竟来自传感器的漂移，还是散热系统的设计缺陷。他打开笔记本，把几个可能的原因逐条写下，准备等会儿和同事讨论。",
        "南方的古镇里，老人们仍旧保留着用陶罐煨汤的习惯。他们说，火候要慢，材料要新鲜，急躁的人做不出好味道。集市上卖鱼的摊贩把最肥的一条留给熟客，旁边的孩子踮着脚，望着糖画师傅手里流动的金黄色糖丝，久久不肯离开。",
        "图书馆的顶层很安静，只有翻书的声音。一个学生把三本关于气候变迁的著作摊在桌上，试图理解海洋环流与季风之间的关系。窗外的梧桐落下第一片黄叶，他抬头看了一眼，又低下头继续写笔记，铅笔在纸上留下细细的痕迹。",
        "夜里下起小雨，屋檐滴水，邻居家的猫躲在花盆后面。远处传来火车的汽笛，长长的一声，像是把整条街的睡意都拉长了。第二天醒来，路面湿润，空气里有泥土和桂花混合的气味，孩子们踩着水洼跑向学校，笑声散在巷子的尽头。",
        "他决定在冬天之前去一趟北方，看看结冰的湖面和被雪覆盖的草原。行李很简单：一件厚外套、两本旧书、一台已经用了很多年的相机。列车穿过隧道时，车厢里忽然安静下来，只剩下轮轨规律的节奏，像是某种古老的计时器。",
        "海边的小镇上，造船的师傅正在给一艘木船上漆。他的手掌粗糙，动作却很轻，仿佛在对待一件易碎的乐器。海风带来咸味，也带来远处渔船归航的消息。傍晚时分，霞光把整片海面染成温暖的橙红，几只海鸥落在桅杆上，久久没有飞走。",
    );


    /// So a ratio over the threshold does not make a repeating verdict wrong: #3766.
    #[test]
    fn long_repeated_tokens_are_degenerate_at_a_token_ratio_of_one() {
        let looping: String = (0..60).map(|i| format!("{i}{} ", "ab".repeat(400))).collect();
        assert_eq!(measure_and_judge(&looping, 1000), (Some(1.0), true));
    }

    #[test]
    fn a_whitespace_free_single_char_run_is_degenerate() {
        let looping = "-".repeat(5000);
        assert!(
            slice_is_degenerate(&looping, 1000),
            "a 5000-char run of a single repeated character must be degenerate"
        );
    }

    #[test]
    fn a_whitespace_free_short_cycle_is_degenerate() {
        let looping = "abc".repeat(2000);
        assert!(
            slice_is_degenerate(&looping, 1000),
            "a whitespace-free 3-char cycle must be degenerate"
        );
    }

    #[test]
    fn a_no_space_cjk_run_is_degenerate() {
        let looping = "。".repeat(3000);
        assert!(
            slice_is_degenerate(&looping, 1000),
            "a whitespace-free CJK single-character run must be degenerate"
        );
    }

    #[test]
    fn a_long_whitespace_free_unit_repeated_is_degenerate() {
        let unit = base64(&prng_bytes(300, 7));
        let looping = unit.repeat(20);
        assert!(
            slice_is_degenerate(&looping, 1000),
            "a whitespace-free unit repeated 20x must be degenerate"
        );
    }

    #[test]
    fn a_blob_with_a_few_stray_spaces_is_still_judged() {
        let mut s = String::new();
        for i in 0..150 {
            s.push_str(&"-".repeat(400));
            s.push_str(&format!(" [{i}] "));
        }
        let token_ratio =
            tail_repetition_ratio(&s, TAIL_WINDOW_TOKENS, tail_sample_tokens(1000)).unwrap();
        assert!(
            token_ratio > 0.9,
            "precondition: the token metric must score this CLEAN ({token_ratio:.4}) — \
             otherwise this test is not exercising the density trigger, and a `None`-only \
             trigger would have been enough"
        );
        assert!(
            tokenization_is_blind(&s, 1000),
            "precondition: the density trigger must call this blind"
        );
        assert!(
            slice_is_degenerate(&s, 1000),
            "a dash run broken up by 150 distinct index tokens is still degenerate"
        );
    }


    #[test]
    fn base64_of_random_bytes_is_clean() {
        let blob = base64(&prng_bytes(6000, 11));
        assert!(
            !slice_is_degenerate(&blob, 1000),
            "an 8000-char base64 payload is legitimate whitespace-free output"
        );
    }

    #[test]
    fn minified_json_is_clean() {
        let doc = minified_json(120, 23);
        assert!(doc.len() > 4000, "precondition: long enough to judge");
        assert!(
            !slice_is_degenerate(&doc, 1000),
            "minified JSON is legitimate whitespace-free output"
        );
    }

    #[test]
    fn concatenated_hex_digests_are_clean() {
        let digests = hex_digests(80, 37);
        assert!(
            !slice_is_degenerate(&digests, 1000),
            "a 5120-char run of hex digests is legitimate whitespace-free output"
        );
    }

    #[test]
    fn real_cjk_prose_is_clean() {
        assert!(
            !slice_is_degenerate(CJK_PROSE, 1000),
            "genuine CJK prose is whitespace-free BY THE LANGUAGE and must stay CLEAN"
        );
    }

    #[test]
    fn a_url_list_is_clean() {
        let urls = url_list(120);
        assert!(
            !slice_is_degenerate(&urls, 1000),
            "a list of distinct URLs sharing a long prefix must stay CLEAN"
        );
    }

    #[test]
    fn a_long_prefix_url_list_is_clean() {
        let urls = long_prefix_url_list(1200);
        let r = tail_char_repetition_ratio(&urls, TAIL_WINDOW_CHARS, tail_sample_chars(1000))
            .expect("long enough to judge");
        assert!(
            r > DEGENERATE_CHAR_RATIO,
            "the worst legitimate corpus scored {r:.4}, at or below the \
             {DEGENERATE_CHAR_RATIO} threshold — the gate would escalate a real dispatch"
        );
        assert!(!slice_is_degenerate(&urls, 1000));
    }

    #[test]
    fn near_identical_json_records_are_clean() {
        let doc = near_identical_json(1400);
        assert!(!slice_is_degenerate(&doc, 1000));
    }

    /// Why: #2245.
    #[test]
    fn the_density_trigger_never_has_to_overrule_the_char_metric() {
        for run in [30usize, 60, 120, 200, 250, 400] {
            let mut v = String::new();
            for i in 0..(120000 / (run + 12)) {
                v.push_str(&format!("| {} | row {i} |\n", "-".repeat(run)));
            }
            let ch = tail_char_repetition_ratio(&v, TAIL_WINDOW_CHARS, tail_sample_chars(1000))
                .expect("long enough to judge");
            if !tokenization_is_blind(&v, 1000) {
                assert!(
                    ch > DEGENERATE_CHAR_RATIO,
                    "run={run}: the trigger called this sighted while the char metric \
                     scored {ch:.4}, below the {DEGENERATE_CHAR_RATIO} threshold — the two \
                     guards now disagree, so the trigger has become load-bearing on its \
                     own and its value needs re-deriving"
                );
            }
        }
    }

    /// Fails if the density guard goes: the raw char ratio is under the threshold too: #2245.
    #[test]
    fn the_density_trigger_is_load_bearing_on_whitespace_carrying_units() {
        for invariant in [240usize, 260, 300] {
            let mut prefix = String::new();
            while prefix.len() < invariant {
                prefix.push_str("<td class=\"cell pad wide\"> ");
            }
            prefix.truncate(invariant);
            let mut v = String::new();
            for i in 0..(140_000 / (invariant + 16)) {
                v.push_str(&format!("<tr>{prefix}<td>{i}</td></tr>\n"));
            }

            assert!(
                !tokenization_is_blind(&v, 1000),
                "invariant={invariant}: this corpus must be SIGHTED — if the trigger \
                 ever starts calling markup blind, the guard stops protecting it and \
                 this test is no longer testing anything"
            );

            let ch = tail_char_repetition_ratio(&v, TAIL_WINDOW_CHARS, tail_sample_chars(1000))
                .expect("long enough to judge");
            assert!(
                ch < DEGENERATE_CHAR_RATIO,
                "invariant={invariant}: scored {ch:.4}, at or above the \
                 {DEGENERATE_CHAR_RATIO} threshold — the char metric no longer \
                 condemns this shape, so the guard is no longer what saves it and \
                 this test has gone vacuous"
            );

            assert!(
                !slice_is_degenerate(&v, 1000),
                "invariant={invariant}: legitimate markup (char ratio {ch:.4}) was \
                 called DEGENERATE — the density trigger is what keeps this clean, \
                 and removing it escalates a working model's answer"
            );
        }
    }

    #[test]
    fn the_density_trigger_splits_prose_from_blobs() {
        let prose: String = (0..900)
            .map(|i| format!("Step {i}: inspect symbol_{i} in module_{i} and note its guard. "))
            .collect();
        let code: String = (0..400)
            .map(|i| {
                format!("    fn check_{i}(&self) -> bool {{\n        self.slot_{i}.is_some()\n    }}\n")
            })
            .collect();
        for (name, s) in [("prose", &prose), ("source-shaped", &code)] {
            assert!(
                !tokenization_is_blind(s, 1000),
                "{name} must stay on the unchanged token path"
            );
        }
        for (name, s) in [
            ("dash run", "-".repeat(5000)),
            ("base64", base64(&prng_bytes(6000, 11))),
            ("minified JSON", minified_json(120, 23)),
            ("CJK prose", CJK_PROSE.to_string()),
        ] {
            assert!(
                tokenization_is_blind(&s, 1000),
                "{name} is whitespace-free and must reach the fallback"
            );
        }
    }

    #[test]
    fn ordinary_english_prose_takes_the_unchanged_token_path() {
        let productive: String = (0..300)
            .map(|i| format!("Step {i}: inspect symbol_{i} in module_{i} and note its guard. "))
            .collect();
        assert!(!slice_is_degenerate(&productive, 1000));
    }

    /// Why: #2245.
    #[test]
    fn the_char_threshold_sits_between_both_measured_clusters() {
        let tail = tail_sample_chars(1000);
        let r = |s: &str| {
            tail_char_repetition_ratio(s, TAIL_WINDOW_CHARS, tail).expect("long enough to judge")
        };
        let unit = base64(&prng_bytes(300, 7));
        let mut stray = String::new();
        for i in 0..150 {
            stray.push_str(&"-".repeat(400));
            stray.push_str(&format!(" [{i}] "));
        }
        let degenerate = [
            ("single-char run", r(&"-".repeat(64000))),
            ("short cycle", r(&"abc".repeat(2000))),
            ("no-space CJK run", r(&"。".repeat(3000))),
            ("400-char b64 unit x20", r(&unit.repeat(20))),
            ("400-char dash run + index", r(&stray)),
        ];
        let clean = [
            ("105-char-prefix URL list", r(&long_prefix_url_list(1200))),
            ("near-identical JSON", r(&near_identical_json(1400))),
            ("minified JSON", r(&minified_json(1500, 107))),
            ("URL list", r(&url_list(1000))),
            ("base64 of random bytes", r(&base64(&prng_bytes(48000, 101)))),
            ("hex digests", r(&hex_digests(1000, 103))),
            ("real CJK prose", r(CJK_PROSE)),
        ];
        let worst_degenerate = degenerate.iter().map(|(_, v)| *v).fold(0.0f32, f32::max);
        let worst_clean = clean.iter().map(|(_, v)| *v).fold(f32::MAX, f32::min);
        for (name, v) in &degenerate {
            assert!(
                *v < DEGENERATE_CHAR_RATIO,
                "{name} scored {v:.4}, NOT below the {DEGENERATE_CHAR_RATIO} threshold — \
                 the gate cannot fire on a shape it exists to catch"
            );
        }
        for (name, v) in &clean {
            assert!(
                *v > DEGENERATE_CHAR_RATIO,
                "{name} scored {v:.4}, at or below the {DEGENERATE_CHAR_RATIO} threshold — \
                 the gate would escalate legitimate whitespace-free output"
            );
        }
        assert!(
            DEGENERATE_CHAR_RATIO / worst_degenerate > 1.5,
            "degenerate-side margin collapsed: worst degenerate {worst_degenerate:.4}"
        );
        assert!(
            worst_clean / DEGENERATE_CHAR_RATIO > 2.0,
            "clean-side margin collapsed: worst clean {worst_clean:.4}"
        );
    }

    /// The conceded gap, pinned as a decision: #2245.
    #[test]
    fn the_conceded_overlap_stays_clean_on_both_sides() {
        let mut stray = String::new();
        for i in 0..500 {
            stray.push_str(&"-".repeat(120));
            stray.push_str(&format!(" [{i}] "));
        }
        let urls = long_prefix_url_list(1200);
        let tail = tail_sample_chars(1000);
        let deg = tail_char_repetition_ratio(&stray, TAIL_WINDOW_CHARS, tail).unwrap();
        let leg = tail_char_repetition_ratio(&urls, TAIL_WINDOW_CHARS, tail).unwrap();
        assert!(
            deg < leg,
            "the conceded pair must stay ordered as measured: degenerate-shaped \
             {deg:.4} below legitimate {leg:.4}"
        );
        assert!(
            leg / deg < 1.5,
            "these two are supposed to be INSEPARABLE ({deg:.4} vs {leg:.4}); if they \
             have pulled apart, the concession can be revisited"
        );
        assert!(!slice_is_degenerate(&stray, 1000));
        assert!(!slice_is_degenerate(&urls, 1000));
    }
}
