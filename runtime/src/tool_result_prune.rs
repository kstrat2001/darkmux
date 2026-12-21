//! Tool-result head/tail elision for the hard bounds: #2792; why no soft trim: #3202.
//! The design converges with xai-org/grok-build's `PruningConfig`; no code copied.

use crate::lmstudio::Message;

/// The marker's own prefix doubles as the guard against re-eliding: #1391.
pub const TOOL_RESULT_TRIM_MARKER_SENTINEL: &str = "[darkmux-runtime: elided";

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ToolTrimStats {
    pub results_trimmed: usize,
    pub bytes_reclaimed: usize,
}

fn floor_char_boundary(s: &str, mut i: usize) -> usize {
    if i >= s.len() {
        return s.len();
    }
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn ceil_char_boundary(s: &str, mut i: usize) -> usize {
    if i >= s.len() {
        return s.len();
    }
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// Model-facing (contract 6): literal counts, a directive, the `[darkmux-runtime: ...]`
/// prefix: #1391.
fn elision_marker(elided_bytes: usize, head_bytes: usize, tail_bytes: usize) -> String {
    format!(
        "\n[darkmux-runtime: elided {elided_bytes} bytes from the middle of this tool result; \
         kept the first {head_bytes} and last {tail_bytes} bytes. Re-run the tool to retrieve \
         the omitted section if you need it.]\n"
    )
}

/// `None` only when the floor would not shrink an elided body, or the body is too
/// small to gain: #2792.
pub fn trim_body_to(body: &str, floor_bytes: usize) -> Option<String> {
    // An elided body is elided again when the floor is below its size: #2808.
    if body.contains(TOOL_RESULT_TRIM_MARKER_SENTINEL) && floor_bytes >= body.len() {
        return None;
    }
    // Split the floor between head and tail, leaving room for the marker.
    let side = floor_bytes.saturating_sub(200) / 2;
    if side == 0 {
        return None;
    }
    let head_end = floor_char_boundary(body, side);
    let tail_start = ceil_char_boundary(body, body.len().saturating_sub(side));
    if head_end >= tail_start {
        return None;
    }
    let elided = tail_start - head_end;
    let head = &body[..head_end];
    let tail = &body[tail_start..];
    let marker = elision_marker(elided, head_end, body.len() - tail_start);
    let out = format!("{head}{marker}{tail}");
    if out.len() >= body.len() {
        return None;
    }
    Some(out)
}

/// (#3202) Which tool-result bodies [`hard_trim_to_fit`] cuts first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrimOrder {
    /// Fewest bodies touched; for a compaction excerpt, which no later request extends.
    LargestFirst,
    /// A result already sent is rewritten only as a last resort; for the conversation.
    NewestFirst,
}

/// The last resort before a request that would not fit, and the only thing that
/// elides a tool result in the conversation: #2792, #3202.
pub fn hard_trim_to_fit(
    messages: &mut [Message],
    target_bytes: usize,
    min_body_bytes: usize,
    order: TrimOrder,
) -> ToolTrimStats {
    let mut stats = ToolTrimStats::default();
    let mut current: usize = messages
        .iter()
        .map(|m| {
            m.content.as_ref().map(|s| s.len()).unwrap_or(0)
                + m.tool_calls
                    .as_ref()
                    .map(|tcs| {
                        tcs.iter()
                            .map(|tc| tc.function.name.len() + tc.function.arguments.len())
                            .sum::<usize>()
                    })
                    .unwrap_or(0)
        })
        .sum();
    if current <= target_bytes {
        return stats;
    }

    let mut candidates: Vec<(usize, usize)> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role == "tool")
        .filter_map(|(i, m)| m.content.as_ref().map(|b| (i, b.len())))
        .collect();
    match order {
        TrimOrder::LargestFirst => candidates.sort_by_key(|&(_, len)| std::cmp::Reverse(len)),
        // Newest first keeps every earlier request a prefix of this one: #3202.
        TrimOrder::NewestFirst => candidates.reverse(),
    }

    for (idx, _) in candidates {
        if current <= target_bytes {
            break;
        }
        // Always `Some`: `candidates` holds only bodies that are present.
        let Some(body) = messages[idx].content.as_deref() else {
            continue;
        };
        // Why not the soft trim's 4,000-byte floor: #3894.
        if body.len() <= min_body_bytes {
            continue;
        }
        // Take only what is needed; why this ships with the excerpt bound: #2808.
        let overshoot = current.saturating_sub(target_bytes);
        let allowed = body.len().saturating_sub(overshoot).max(min_body_bytes);
        let Some(trimmed) = trim_body_to(body, allowed) else {
            continue; // already trimmed
        };
        let reclaimed = body.len().saturating_sub(trimmed.len());
        messages[idx].content = Some(trimmed);
        stats.results_trimmed += 1;
        stats.bytes_reclaimed += reclaimed;
        current = current.saturating_sub(reclaimed);
    }
    stats
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_elided_body_keeps_its_head_and_tail_around_the_marker() {
        let body = format!("HEAD_{}_TAIL", "m".repeat(9_000));
        let trimmed = trim_body_to(&body, 3_200).expect("a large body elides");
        assert!(trimmed.starts_with("HEAD_"));
        assert!(trimmed.ends_with("_TAIL"));
        assert!(trimmed.len() < body.len());
        // The model-facing note, unchanged (contract 6).
        assert!(trimmed.contains(&elision_marker(body.len() - 3_000, 1_500, 1_500)), "{trimmed}");
        assert!(trimmed.contains("bytes from the middle of this tool result; kept the first 1500 and last 1500 bytes. Re-run the tool to retrieve the omitted section if you need it.]"));
        assert!(trimmed.contains(TOOL_RESULT_TRIM_MARKER_SENTINEL));
    }

    #[test]
    fn eliding_again_at_the_same_floor_is_a_no_op() {
        let once = trim_body_to(&"q".repeat(7_000), 3_200).expect("first elision applies");
        assert!(trim_body_to(&once, once.len()).is_none(), "no gain, no churn");
    }

    #[test]
    fn utf8_multibyte_head_and_tail_do_not_panic_and_land_on_boundaries() {
        // 4-byte emoji everywhere, so the raw cut indices land MID-codepoint
        // and must be clamped to char boundaries.
        let body = "🎉".repeat(3000); // 12000 bytes
        let trimmed = trim_body_to(&body, 3_200).expect("trims");
        let head_region = trimmed.split(TOOL_RESULT_TRIM_MARKER_SENTINEL).next().unwrap();
        assert!(head_region.chars().all(|c| c == '🎉' || c == '\n'), "head must contain only whole codepoints");
        assert!(head_region.len() <= 1_500 + 1);
    }
}
