//! Gestalt host adapters, the I/O edge of the pure `darkmux-gestalt` core: [`LmsHost`], [`MacProbe`],
//! [`ArchFactsReader`] and [`GgufFactsReader`]. Why: #1274, #1276, #1286, #1820.

mod arch_facts;
mod gguf_facts;
// The memory ledger reuses `run_bounded` for its probes: #1286.
pub(crate) mod lms_host;
mod mac_probe;

pub use arch_facts::{ArchFactsRaw, ArchFactsReader};
pub use gguf_facts::GgufFactsReader;
pub(crate) use lms_host::catalog_facts;
pub use lms_host::{LmsHost, DEFAULT_LIST_BOUND};
pub use mac_probe::{MacProbe, UNIFIED_POOL};

use darkmux_gestalt::Deadline;

/// Resolved through `darkmux_types::config_access` (#661); a [`Deadline`] never reads a clock (#1276).
pub fn resolved_load_deadline() -> Deadline {
    Deadline::from_secs(darkmux_types::config_access::model_load_timeout_seconds())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[serial_test::serial]
    #[test]
    fn resolved_load_deadline_honors_env_then_default() {
        let k = "DARKMUX_MODEL_LOAD_TIMEOUT_SECONDS";
        let prev = std::env::var(k).ok();
        unsafe { std::env::remove_var(k) };
        // Empty config tier in test builds: #811.
        assert_eq!(resolved_load_deadline(), Deadline::from_secs(600));
        unsafe { std::env::set_var(k, "45") };
        assert_eq!(resolved_load_deadline(), Deadline::from_secs(45));
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }
}
