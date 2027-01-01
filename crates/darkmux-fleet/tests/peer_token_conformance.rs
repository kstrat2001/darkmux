//! A tripwire over source text, not a proof: code that builds the header name at run time passes it.
//! Reading the token is allowed only where it is compared, never sent. Why: #2916.

use std::path::{Path, PathBuf};

const TOKEN_READ_ALLOWED: &[&str] = &[
    "crates/darkmux-flow/src/lib.rs",
    "crates/darkmux-serve/src/lib.rs",
    "crates/darkmux-serve/src/fleet_listener.rs",
    "crates/darkmux-fleet/src/peer.rs",
];
/// The model listing sends only the password of the URL it was given. Why: #3793.
const HEADER_SET_ALLOWED: &[&str] = &["crates/darkmux-fleet/src/peer.rs", "crates/darkmux-profiles/src/engine/openai_compat.rs"];

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            if p.file_name().is_some_and(|n| n == "tests" || n == "target" || n == "node_modules") {
                continue;
            }
            rust_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// Everything before the first `#[cfg(test)]` module, so an earlier test-only helper hides nothing.
fn production_part(src: &str) -> &str {
    let mut from = 0;
    while let Some(i) = src[from..].find("#[cfg(test)]") {
        let at = from + i;
        let rest = src[at + "#[cfg(test)]".len()..].trim_start();
        if rest.starts_with("mod ") || rest.starts_with("pub mod ") || rest.starts_with("pub(crate) mod ") {
            return &src[..at];
        }
        from = at + 1;
    }
    src
}

/// As `(reads the token, attaches a header)`.
fn findings(prod: &str) -> (bool, bool) {
    let lower = prod.to_ascii_lowercase();
    let reads = prod.contains("serve_token()")
        || prod.contains("var(\"DARKMUX_SERVE_TOKEN\")")
        || prod.contains("var_os(\"DARKMUX_SERVE_TOKEN\")")
        || prod.contains("secret(\"darkmux-serve-token\")")
        || prod.contains(".arg(\"darkmux-serve-token\")");
    let sets = lower.contains(".set(\"authorization\"")
        || lower.contains(".header(\"authorization\"")
        || lower.contains("bearer_auth");
    (reads, sets)
}

#[test]
fn the_fleet_token_is_attached_only_by_the_peer_helper() {
    let root = workspace_root();
    let mut files = Vec::new();
    rust_files(&root.join("src"), &mut files);
    rust_files(&root.join("runtime"), &mut files);
    rust_files(&root.join("plugins"), &mut files);
    for c in std::fs::read_dir(root.join("crates")).unwrap().flatten() {
        rust_files(&c.path().join("src"), &mut files);
    }
    assert!(files.len() > 50, "the scan found too few files ({}); its roots moved", files.len());
    let mut offenders = Vec::new();
    for f in files {
        let rel = f.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/");
        let name = f.file_name().unwrap().to_string_lossy().to_string();
        if name.ends_with("_tests.rs") || name == "tests.rs" || rel.contains("/testing/") {
            continue;
        }
        let src = std::fs::read_to_string(&f).unwrap();
        let (reads, sets) = findings(production_part(&src));
        if reads && !TOKEN_READ_ALLOWED.contains(&rel.as_str()) {
            offenders.push(format!("{rel}: reads the fleet token"));
        }
        if sets && !HEADER_SET_ALLOWED.contains(&rel.as_str()) {
            offenders.push(format!("{rel}: attaches an Authorization header"));
        }
    }
    assert!(
        offenders.is_empty(),
        "the fleet token must leave this machine only through darkmux_fleet::peer:\n  {}",
        offenders.join("\n  ")
    );
}

#[test]
fn the_tripwire_sees_each_pattern() {
    for (src, reads, sets) in [
        ("let t = darkmux_flow::serve_token();", true, false),
        ("std::env::var(\"DARKMUX_SERVE_TOKEN\")", true, false),
        ("read_secret(\"darkmux-serve-token\")", true, false),
        ("req.set(\"AUTHORIZATION\", x)", false, true),
        ("req.header(\"authorization\", x)", false, true),
        ("client.get(u).bearer_auth(t)", false, true),
        ("println!(\"set DARKMUX_SERVE_TOKEN\")", false, false),
    ] {
        assert_eq!(findings(src), (reads, sets), "{src}");
    }
    let src = "#[cfg(test)]\nfn helper() {}\nfn prod() { serve_token(); }\n#[cfg(test)]\nmod tests { fn t() { serve_token(); } }";
    let prod = production_part(src);
    assert!(prod.contains("fn prod()") && !prod.contains("mod tests"), "{prod}");
}
