//! Declared-vs-loaded context comparison (#544). Whether a resident is usable is the dispatch
//! preflight's rule (`darkmux_crew::dispatch_internal::decide_preflight`, contract 4).

/// 5% absorbs rounding (262000 vs a 262144 load) and still catches a swapped envelope. `0` is
/// unreported: not flagged.
pub fn ctx_diverges(declared: u64, loaded: u64) -> bool {
    if loaded == 0 {
        return false;
    }
    declared.abs_diff(loaded) * 20 > declared
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctx_tolerates_power_of_two_rounding() {
        assert!(!ctx_diverges(262000, 262144));
    }

    #[test]
    fn ctx_flags_real_envelope_swap() {
        assert!(ctx_diverges(262000, 101000));
    }

    #[test]
    fn ctx_unknown_load_does_not_flag() {
        assert!(!ctx_diverges(262000, 0));
    }
}
