//! (#3112) The ratchet that moves Docker behind the seam: outside `src/docker.rs`, a production line spelling the
//! `docker` program only where `docker-calls.allow` says. What it skips: this crate's `CLAUDE.md`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const LITERAL: &str = "\"docker\"";

const BACKEND: &str = "crates/darkmux-sandbox/src/docker.rs";

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn is_test_file(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    name == "tests.rs" || name.ends_with("_tests.rs")
}

fn production_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n != "tests") {
                production_files(&path, out);
            }
        } else if path.extension().is_some_and(|e| e == "rs") && !is_test_file(&path) {
            out.push(path);
        }
    }
}

/// An item runs to the next line ending in `;`, `}` or `{`, or is its own line when it ends in `,`; a block item
/// runs to the line at its own indent that is `}` followed only by `)`, `;` or `,`.
fn production_lines(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        if line.trim() != "#[cfg(test)]" {
            out.push(line);
            continue;
        }
        skip_test_item(&mut lines);
    }
    out
}

fn skip_test_item<'a>(lines: &mut impl Iterator<Item = &'a str>) {
    let mut indent = None;
    for line in lines.by_ref() {
        let trimmed = line.trim_end();
        if indent.is_none() && !trimmed.trim_start().starts_with("#[") {
            indent = Some(&line[..line.len() - line.trim_start().len()]);
            if trimmed.ends_with(',') {
                return;
            }
        }
        if trimmed.ends_with(';') || trimmed.ends_with('}') {
            return;
        }
        if trimmed.ends_with('{') {
            let indent = indent.unwrap_or_default();
            lines.by_ref().find(|l| closes_at(l, indent));
            return;
        }
    }
}

/// Not a raw string's `}"#;`.
fn closes_at(line: &str, indent: &str) -> bool {
    line.strip_prefix(indent)
        .and_then(|rest| rest.trim_end().strip_prefix('}'))
        .is_some_and(|tail| tail.chars().all(|c| matches!(c, ')' | ';' | ',')))
}

/// The root, each one under `crates/`, `plugins/` and `tools/`, and `runtime/` (outside the workspace).
fn packages(root: &Path) -> Vec<PathBuf> {
    let mut out = vec![root.to_path_buf(), root.join("runtime")];
    for group in ["crates", "plugins", "tools"] {
        let Ok(entries) = std::fs::read_dir(root.join(group)) else {
            continue;
        };
        out.extend(entries.flatten().map(|e| e.path()));
    }
    out
}

fn docker_calls(root: &Path) -> BTreeMap<String, usize> {
    let mut files = Vec::new();
    for package in packages(root) {
        production_files(&package.join("src"), &mut files);
        let build = package.join("build.rs");
        if build.is_file() {
            files.push(build);
        }
    }
    let mut calls = BTreeMap::new();
    for file in files {
        let rel = file.strip_prefix(root).unwrap_or(&file).to_string_lossy().replace('\\', "/");
        if rel == BACKEND {
            continue;
        }
        let text = std::fs::read_to_string(&file).unwrap_or_default();
        let n = count_in(&rel, &text);
        if n > 0 {
            calls.insert(rel, n);
        }
    }
    calls
}

/// The one file whose `config_enum!` rows may name a setting's value that spells the program.
const SETTINGS_FILE: &str = "crates/darkmux-types/src/config.rs";

/// A token row is exempt only inside a `config_enum!` invocation in [`SETTINGS_FILE`].
fn count_in(rel: &str, text: &str) -> usize {
    let mut in_enum = false;
    let mut n = 0;
    for line in production_lines(text) {
        in_enum |= rel == SETTINGS_FILE && opens_config_enum(line);
        let exempt = in_enum && !spells_the_program(line);
        n += usize::from(line.contains(LITERAL) && !exempt);
        in_enum &= !closes_config_enum(line);
    }
    n
}

fn opens_config_enum(line: &str) -> bool {
    line.trim_start().starts_with("crate::config_enum!(")
}

/// `]);`, or a `], retired: [...]);` tail.
fn closes_config_enum(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("]);") || (t.starts_with("], retired:") && t.ends_with(");"))
}

/// A `config_enum!` row (`Variant = <the literal> => "<meaning>",`) declares a setting's value, not the program.
fn spells_the_program(line: &str) -> bool {
    if !line.contains(LITERAL) {
        return false;
    }
    let token_row = line.trim_start().split_once(&format!(" = {LITERAL} => \"")).is_some_and(|(variant, meaning)| {
        variant.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && !meaning.contains(LITERAL)
    });
    !token_row
}

fn allowed() -> BTreeMap<String, usize> {
    include_str!("../docker-calls.allow")
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .map(|l| {
            let (path, n) = l.rsplit_once(' ').expect("`<path> <count>`");
            (path.to_string(), n.parse().expect("count is a number"))
        })
        .collect()
}

fn ratchet_violations(found: &BTreeMap<String, usize>, allowed: &BTreeMap<String, usize>) -> Vec<String> {
    let mut out = Vec::new();
    for (path, &n) in found {
        let max = allowed.get(path).copied().unwrap_or(0);
        if n > max {
            out.push(format!(
                "{path}: {n} lines spell the `docker` program, {max} allowed. Build a \
                 `darkmux_sandbox::SandboxPolicy` and spawn what a `SandboxBackend` returns instead."
            ));
        }
    }
    for (path, &max) in allowed {
        let n = found.get(path).copied().unwrap_or(0);
        if n < max {
            out.push(format!(
                "{path}: {n} lines spell the `docker` program now, {max} listed. Lower its line in \
                 crates/darkmux-sandbox/docker-calls.allow (remove it at 0)."
            ));
        }
    }
    out
}

#[test]
fn docker_is_spelled_only_by_the_sandbox_backend() {
    let violations = ratchet_violations(&docker_calls(&workspace_root()), &allowed());
    assert!(violations.is_empty(), "\n{}", violations.join("\n"));
}

#[test]
fn the_ratchet_refuses_a_new_call_and_a_stale_count() {
    let allowed = BTreeMap::from([("src/a.rs".to_string(), 2)]);
    let grew = BTreeMap::from([("src/a.rs".to_string(), 3)]);
    let new_file = BTreeMap::from([("src/a.rs".to_string(), 2), ("src/b.rs".to_string(), 1)]);
    let shrank = BTreeMap::from([("src/a.rs".to_string(), 1)]);
    assert!(ratchet_violations(&allowed, &allowed).is_empty());
    assert_eq!(ratchet_violations(&grew, &allowed).len(), 1);
    assert!(ratchet_violations(&new_file, &allowed)[0].starts_with("src/b.rs"));
    assert!(ratchet_violations(&shrank, &allowed)[0].contains("Lower its line"));
}

#[test]
fn test_items_are_skipped_and_production_around_them_counts() {
    let text = [
        "a \"docker\"",
        "#[cfg(test)]",
        "mod tests;",
        "#[cfg(test)]",
        "#[path = \"x.rs\"]",
        "fn helper(",
        "    x: u8,",
        ") -> u8 {",
        "    \"docker\";",
        "    {",
        "    }",
        "}",
        "b \"docker\"",
        "    #[cfg(test)]",
        "    mod tests {",
        "        \"docker\"",
        "    }",
        "c \"docker\"",
        "#[cfg(test)]",
        "fn one_line() {}",
        "d \"docker\"",
        "#[cfg(test)]",
        "fn one_line_with_body() -> u8 { 1 }",
        "e \"docker\"",
        // Why: #3552.
        "#[cfg(test)]",
        "const R: std::ops::Range<u8> = std::ops::Range {",
        "    start: 0,",
        "    end: \"docker\".len() as u8,",
        "};",
        "f \"docker\"",
        "    #[cfg(test)]",
        "    static S: Wrap = Wrap(Inner {",
        "        x: \"docker\",",
        "    });",
        "g \"docker\"",
        // Why: #3552.
        "#[cfg(test)]",
        "mod fixtures {",
        "    const J: &str = r#\"{",
        "}\"#;",
        "    \"docker\"",
        "}",
        "h \"docker\"",
        // Why: #3552.
        "    #[cfg(test)]",
        "    0 => Command::new(\"true\"),",
        "    _ => Command::new(\"docker\"),",
    ]
    .join("\n");
    let counted: Vec<&str> = production_lines(&text).into_iter().filter(|l| l.contains(LITERAL)).collect();
    assert_eq!(
        counted,
        vec![
            "a \"docker\"",
            "b \"docker\"",
            "c \"docker\"",
            "d \"docker\"",
            "e \"docker\"",
            "f \"docker\"",
            "g \"docker\"",
            "h \"docker\"",
            "    _ => Command::new(\"docker\"),",
        ]
    );
}

/// Why: #3112.
#[test]
fn a_settings_token_row_is_not_a_program_spelling() {
    assert!(!spells_the_program("    Docker = \"docker\" => \"a Docker container\","));
    assert!(spells_the_program("    Docker = \"docker\","));
    assert!(spells_the_program("    let docker = \"docker\";"));
    assert!(spells_the_program("    Command::new(\"docker\")"));
    assert!(spells_the_program("    X = \"docker\" => Command::new(\"docker\"),"));
}

/// Why: #3112. The same row shape anywhere else cannot carry a real program spelling.
#[test]
fn the_token_row_exemption_holds_only_in_a_config_enum_in_the_settings_file() {
    let row = "    Docker = \"docker\" => \"a Docker container\",";
    let in_enum = format!("crate::config_enum!(SandboxKind, \"sandbox\", [\n{row}\n]);\n");
    assert_eq!(count_in(SETTINGS_FILE, &in_enum), 0);
    let smuggled = "macro_rules! m { ($x:ident) => {} }\n    Smuggled = \"docker\" => \"x\",\n";
    assert_eq!(count_in("crates/x/src/lib.rs", smuggled), 1);
    assert_eq!(count_in(SETTINGS_FILE, smuggled), 1, "outside a config_enum! it counts");
    assert_eq!(count_in("crates/x/src/lib.rs", &in_enum), 1, "another file's config_enum! counts");
    let after = format!("{in_enum}fn f() {{ Command::new(\"docker\"); }}\n");
    assert_eq!(count_in(SETTINGS_FILE, &after), 1, "the exemption ends with the invocation");
    let row_after = format!("{in_enum}{row}\n");
    assert_eq!(count_in(SETTINGS_FILE, &row_after), 1, "a token row after the invocation counts");
}

/// The walk finds a literal the way the ratchet counts it, so a pass is not an empty scan.
#[test]
fn the_scan_counts_production_files_and_skips_test_files() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().to_path_buf();
    let write = |rel: &str, body: &str| {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    };
    write("src/main.rs", "Command::new(\"docker\")\n");
    write("crates/x/src/lib.rs", "on_path(\"docker\")\n\"docker_on_path\"\n");
    write("crates/x/src/lib_tests.rs", "\"docker\"\n");
    write("crates/x/src/sub/tests.rs", "\"docker\"\n");
    write("crates/x/tests/proof.rs", "\"docker\"\n");
    write("crates/x/src/tests/helper.rs", "\"docker\"\n");
    write(BACKEND, "\"docker\"\n");
    write("crates/x/build.rs", "\"docker\"\n");
    write("runtime/src/main.rs", "\"docker\"\n");
    write("plugins/p/src/lib.rs", "\"docker\"\n");
    write("tools/t/src/main.rs", "\"docker\"\n");
    let found = docker_calls(&root);
    let one = |p: &str| (p.to_string(), 1);
    assert_eq!(
        found,
        BTreeMap::from([
            one("crates/x/build.rs"),
            one("crates/x/src/lib.rs"),
            one("plugins/p/src/lib.rs"),
            one("runtime/src/main.rs"),
            one("src/main.rs"),
            one("tools/t/src/main.rs"),
        ])
    );
}
