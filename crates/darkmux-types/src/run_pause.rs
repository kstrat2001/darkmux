//! Time this process spent deliberately paused (a budget wait), which extends the run's wall-clock
//! bound. Process-wide and monotonic. Why: #2902.

use std::sync::atomic::{AtomicU64, Ordering};

static PAUSED_MS: AtomicU64 = AtomicU64::new(0);

/// Record `ms` of deliberate pause.
pub fn add(ms: u64) {
    PAUSED_MS.fetch_add(ms, Ordering::SeqCst);
}

/// Every millisecond of deliberate pause this process has recorded.
pub fn total_ms() -> u64 {
    PAUSED_MS.load(Ordering::SeqCst)
}

#[cfg(test)]
mod tests {
    #[test]
    fn add_accumulates() {
        let before = super::total_ms();
        super::add(250);
        super::add(750);
        assert!(super::total_ms() >= before + 1_000);
    }
}
