//! The one definition of the `darkmux:` ownership boundary; `darkmux_profiles::ownership` builds on it.

/// What carries it is darkmux's to manage; anything else is user state. Why: #52.
pub const DARKMUX_NAMESPACE: &str = "darkmux:";

/// An explicit identifier passes through verbatim, the operator's opt-out. A key already prefixed is not
/// prefixed again: the double form would read as owned and match no resident.
pub fn namespaced_identifier(model_key: &str, explicit: Option<&str>) -> String {
    if let Some(explicit) = explicit {
        return explicit.to_string();
    }
    if model_key.starts_with(DARKMUX_NAMESPACE) {
        return model_key.to_string();
    }
    format!("{DARKMUX_NAMESPACE}{model_key}")
}

/// Strips one prefix. `lms ps` lists a load's `modelKey` without it, so a comparison against a prefixed key
/// always misses.
pub fn bare_model_key(value: &str) -> &str {
    value.strip_prefix(DARKMUX_NAMESPACE).unwrap_or(value)
}

/// The prefix is the ownership record: there is no ledger to go stale.
pub fn is_darkmux_owned(identifier: &str) -> bool {
    identifier.starts_with(DARKMUX_NAMESPACE)
}

/// The default identifier alone names darkmux's load; an explicit one also needs the exact key, since it can
/// outlive a changed `id`. One equal to its own key is LM Studio's default name, never ours. Why: #3652.
pub fn is_own_instance(resident_identifier: &str, resident_key: &str, wanted_key: &str, identifier: &str) -> bool {
    resident_identifier == identifier
        && resident_identifier != resident_key
        && (identifier == namespaced_identifier(wanted_key, None) || resident_key == bare_model_key(wanted_key))
}

/// `n_ctx` is a minimum, so a larger load is kept (#600). Compared in u64: truncation could wrap (#906).
pub fn ctx_sufficient(loaded_ctx: u64, wanted_n_ctx: u32) -> bool {
    loaded_ctx >= u64::from(wanted_n_ctx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_model_key_strips_only_a_leading_namespace() {
        assert_eq!(bare_model_key("darkmux:qwen3-4b"), "qwen3-4b");
        assert_eq!(bare_model_key("qwen3-4b"), "qwen3-4b");
        assert_eq!(bare_model_key("my-alias"), "my-alias");
        assert_eq!(bare_model_key("xdarkmux:qwen"), "xdarkmux:qwen");
        assert_eq!(bare_model_key(""), "");
        // One prefix only.
        assert_eq!(bare_model_key("darkmux:darkmux:q"), "darkmux:q");
        assert_eq!(bare_model_key(&namespaced_identifier("q", None)), "q");
    }

    // Mirrored by `darkmux_profiles::ownership`'s own tests.

    #[test]
    fn namespaced_identifier_wraps_bare_key() {
        assert_eq!(
            namespaced_identifier("qwen3.6-35b-a3b", None),
            "darkmux:qwen3.6-35b-a3b"
        );
    }

    #[test]
    fn namespaced_identifier_passes_through_explicit_alias() {
        assert_eq!(
            namespaced_identifier("qwen3.6-35b-a3b", Some("my-custom-alias")),
            "my-custom-alias"
        );
    }

    #[test]
    fn namespaced_identifier_never_double_prefixes() {
        // Operators store either form.
        assert_eq!(
            namespaced_identifier("darkmux:qwen3-4b-instruct-2507", None),
            "darkmux:qwen3-4b-instruct-2507"
        );
        assert_eq!(
            namespaced_identifier("qwen3-4b-instruct-2507", Some("darkmux:qwen3-4b-instruct-2507")),
            "darkmux:qwen3-4b-instruct-2507"
        );
    }

    #[test]
    fn is_darkmux_owned_detects_namespace() {
        assert!(is_darkmux_owned("darkmux:qwen3.6-35b-a3b"));
        assert!(is_darkmux_owned("darkmux:anything-after"));
        assert!(!is_darkmux_owned("qwen3.6-35b-a3b"));
        assert!(!is_darkmux_owned("user-loaded-model"));
        assert!(!is_darkmux_owned("my-custom-alias"));
        assert!(!is_darkmux_owned("dark:foo"));
        assert!(!is_darkmux_owned("predarkmux:foo"));
    }

    #[test]
    fn ctx_sufficient_treats_n_ctx_as_a_minimum() {
        // Why: #600.
        assert!(ctx_sufficient(200_000, 64_000));
        assert!(ctx_sufficient(64_000, 64_000));
        assert!(!ctx_sufficient(64_000, 200_000));
    }
}
