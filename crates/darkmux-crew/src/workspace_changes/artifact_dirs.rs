//! Run-artifact directory names shared by the clone, the content hash and the delta view, so they cannot drift.
//! Why: #609.

/// Excluded from both the clone and the content hash. `.darkmux-agent` is defensive: nothing writes it now (#1405).
pub const RUN_ARTIFACT_DIRS: &[&str] = &[
    ".darkmux-runtime",
    ".darkmux-agent",
    "coverage",
    ".coverage",
    "target",
    "__pycache__",
    ".git",
];

/// Kept by the clone (in-sandbox tests need deps), dropped by the hash. Why: #609.
pub const HASH_ONLY_EXCLUDES: &[&str] = &["node_modules"];
