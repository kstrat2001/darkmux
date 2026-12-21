//! Profile addresses (`profile@machine`), split at the last `@`; a profile name never contains `@`.
//! One parser for every consumer (contract 1). Why: #2916.

/// The longest machine name (matches the fleet wire's identifier cap).
pub const MAX_MACHINE_NAME_LEN: usize = 64;

/// A parsed profile reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileAddress {
    /// The profile name, as the owning machine knows it.
    pub profile: String,
    /// The owning machine, when the reference names one.
    pub machine: Option<String>,
}

impl ProfileAddress {
    /// No `@`: a plain name, returned unvalidated. With `@`, both parts must be well-formed.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let Some((profile, machine)) = raw.rsplit_once('@') else {
            return Ok(Self { profile: raw.to_string(), machine: None });
        };
        if profile.is_empty() {
            return Err(format!(
                "profile address `{raw}` names no profile: write `<profile>@<machine>`, e.g. `host@studio`"
            ));
        }
        if profile.contains('@') {
            return Err(format!(
                "profile address `{raw}` has more than one `@`: a profile name never contains `@`, so \
                 write exactly `<profile>@<machine>`"
            ));
        }
        if let Some(problem) = machine_name_problem(machine) {
            return Err(format!("profile address `{raw}`: {problem}"));
        }
        Ok(Self { profile: profile.to_string(), machine: Some(machine.to_string()) })
    }

    /// True when `raw` is written as an address (contains `@`), whether or
    /// not it is well-formed.
    pub fn is_address(raw: &str) -> bool {
        raw.contains('@')
    }
}

impl std::fmt::Display for ProfileAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.machine {
            Some(m) => write!(f, "{}@{m}", self.profile),
            None => f.write_str(&self.profile),
        }
    }
}

/// `[A-Za-z0-9_-]`, 1..=`MAX_MACHINE_NAME_LEN`, not starting with `-` (it is handed to commands as an argument).
pub fn machine_name_problem(value: &str) -> Option<String> {
    if value.is_empty() {
        return Some("names no machine: write `<profile>@<machine>`, e.g. `host@studio`".into());
    }
    if value.len() > MAX_MACHINE_NAME_LEN {
        return Some(format!("the machine name is longer than {MAX_MACHINE_NAME_LEN} characters"));
    }
    if value.starts_with('-') {
        return Some(format!("the machine name `{value}` starts with `-`, which reads as a flag"));
    }
    if let Some(c) = value.chars().find(|c| !(c.is_ascii_alphanumeric() || *c == '-' || *c == '_')) {
        return Some(format!(
            "the machine name `{value}` contains {c:?}; a machine name (its `machine_id`) is letters, \
             digits, `-` and `_`"
        ));
    }
    None
}

/// A local-only path must never read `host@studio` as an undefined local name that falls to `default_profile`.
pub fn local_only_refusal(profile: &str, path: &str) -> Option<String> {
    if !ProfileAddress::is_address(profile) {
        return None;
    }
    Some(format!(
        "profile `{profile}` is an address (`<profile>@<machine>`), and {path} runs only on this \
         machine; it never runs an addressed profile here. Name a profile on this machine, or send \
         the work with `darkmux dispatch <role> --profile {profile}`"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_machine_name_cannot_start_with_a_dash() {
        for bad in ["-x", "--all", "-"] {
            assert!(machine_name_problem(bad).is_some(), "{bad}");
        }
        assert!(machine_name_problem("a-b_c").is_none());
    }

    fn ok(raw: &str) -> ProfileAddress {
        ProfileAddress::parse(raw).unwrap_or_else(|e| panic!("{raw}: {e}"))
    }

    #[test]
    fn a_plain_name_is_a_local_reference() {
        assert_eq!(ok("host"), ProfileAddress { profile: "host".into(), machine: None });
        // Plain names are the local registry's to judge, not the parser's.
        assert_eq!(ok("My.Profile").profile, "My.Profile");
    }

    #[test]
    fn an_address_splits_into_profile_and_machine() {
        let a = ok("host@studio");
        assert_eq!(a.profile, "host");
        assert_eq!(a.machine.as_deref(), Some("studio"));
        assert_eq!(a.to_string(), "host@studio");
        // Capitals are allowed: a hostname-derived machine_id has them.
        assert_eq!(ok("coder@MacBook-Pro").machine.as_deref(), Some("MacBook-Pro"));
        assert_eq!(ok("a_b@m_1").profile, "a_b");
    }

    #[test]
    fn a_malformed_address_is_refused_with_the_shape_named() {
        for (raw, needle) in [
            ("@studio", "names no profile"),
            ("host@", "names no machine"),
            ("a@b@c", "more than one `@`"),
            ("host@stu dio", "contains ' '"),
            ("host@studio.tail", "contains '.'"),
            ("host@stu/dio", "contains '/'"),
        ] {
            let err = ProfileAddress::parse(raw).expect_err(raw);
            assert!(err.contains(needle), "{raw}: {err}");
            assert!(err.contains(raw), "names the raw value: {err}");
        }
        let long = format!("host@{}", "m".repeat(MAX_MACHINE_NAME_LEN + 1));
        assert!(ProfileAddress::parse(&long).unwrap_err().contains("longer than"));
        let edge = format!("host@{}", "m".repeat(MAX_MACHINE_NAME_LEN));
        assert!(ProfileAddress::parse(&edge).is_ok());
    }

    #[test]
    fn a_local_only_path_refuses_an_address_and_passes_a_plain_name() {
        assert_eq!(local_only_refusal("host", "the lab"), None);
        let msg = local_only_refusal("host@studio", "the lab").unwrap();
        assert!(msg.contains("host@studio") && msg.contains("the lab") && msg.contains("only on this machine"), "{msg}");
        // A malformed address is still an address: never read as a local name.
        assert!(local_only_refusal("@", "x").is_some());
    }
}
