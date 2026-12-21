//! Per-detector policy, declared here because this crate is independent of the
//! workspace: #2846.

/// Matches the host's `DetectionPolicy` token for token: #2947.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectionPolicy {
    Off,
    /// Why a record-only setting, leaving cadence, cap and prompt budget untouched: #2846.
    Record,
    /// Never acts in the container; the host surfaces each finding as a warning: #2947.
    Warn,
    /// Closes the thought so the model answers, escalating if it keeps repeating.
    Conclude,
}

impl DetectionPolicy {
    pub fn measures(self) -> bool {
        !matches!(self, DetectionPolicy::Off)
    }
    pub fn acts(self) -> bool {
        matches!(self, DetectionPolicy::Conclude)
    }
    pub fn as_str(self) -> &'static str {
        match self {
            DetectionPolicy::Off => "off",
            DetectionPolicy::Record => "record",
            DetectionPolicy::Warn => "warn",
            DetectionPolicy::Conclude => "conclude",
        }
    }
    /// The retired `enforce`/`observe` are not tokens: #2947.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "off" => Some(DetectionPolicy::Off),
            "record" => Some(DetectionPolicy::Record),
            "warn" => Some(DetectionPolicy::Warn),
            "conclude" => Some(DetectionPolicy::Conclude),
            _ => None,
        }
    }
}

/// Why no silent fallback, and an unrecognized token reads as `conclude` with a
/// stderr line: #2947. Read per call so a test's `set_var` takes effect.
pub fn degeneracy_policy() -> DetectionPolicy {
    match std::env::var("DARKMUX_RUNTIME_DETECTION_DEGENERACY_POLICY") {
        Err(_) => DetectionPolicy::Conclude,
        Ok(raw) => DetectionPolicy::parse(&raw).unwrap_or_else(|| {
            eprintln!(
                "darkmux-runtime: DARKMUX_RUNTIME_DETECTION_DEGENERACY_POLICY=`{raw}` is not a \
                 policy this runtime knows (off, record, warn, conclude); running as `conclude`. The host \
                 refuses such a value at preflight, so this runtime and its host are \
                 mismatched versions (#2947)."
            );
            DetectionPolicy::Conclude
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policies_split_measuring_from_acting() {
        assert!(DetectionPolicy::Conclude.measures() && DetectionPolicy::Conclude.acts());
        assert!(DetectionPolicy::Record.measures() && !DetectionPolicy::Record.acts());
        assert!(DetectionPolicy::Warn.measures() && !DetectionPolicy::Warn.acts());
        assert!(!DetectionPolicy::Off.measures() && !DetectionPolicy::Off.acts());
    }

    #[test]
    fn the_runtime_parses_exactly_the_host_vocabulary() {
        for p in [DetectionPolicy::Off, DetectionPolicy::Record, DetectionPolicy::Warn, DetectionPolicy::Conclude] {
            assert_eq!(DetectionPolicy::parse(p.as_str()), Some(p));
        }
        assert_eq!(DetectionPolicy::parse("enforce"), None);
        assert_eq!(DetectionPolicy::parse("observe"), None);
    }
}
