//! What a turn stopped at the reasoning cap gets back, and why the closing
//! delimiter is the switch between thinking on and concluding: #1221.

/// Why the wrapper is rebuilt per family, and none for an unknown family: #1221.
pub const THINK_OPEN: &str = "<think>\n";
pub const THINK_CLOSE: &str = "\n</think>\n";

pub fn continue_thinking_prefill(reasoning: &str) -> String {
    format!("{THINK_OPEN}{reasoning}")
}

pub fn conclude_now_prefill(reasoning: &str) -> String {
    format!("{THINK_OPEN}{reasoning}{THINK_CLOSE}")
}

#[cfg(test)]
#[path = "budget_request_tests.rs"]
mod tests;
