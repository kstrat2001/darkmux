//! Every non-`Option` `skip_serializing_if` field in the swept crates carries `#[serde(default)]`,
//! or its type is write-only. Why: #2578, #2540; what it does not sweep: #3906.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// The code half of a line: everything before its first `//` outside a double-quoted string.
/// Raw strings and block comments are not modeled. Why: #2578.
fn code_only(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_string = false;
    let mut escaped = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            return &line[..i];
        }
        i += 1;
    }
    line
}

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Every crate's `src/` under `crates/`, read from the directory, plus the root `src/`; not `runtime/` (#3906).
fn sweep_roots() -> Vec<PathBuf> {
    let crates_dir = manifest_dir()
        .parent()
        .expect("darkmux-types manifest dir has a parent (crates/)")
        .to_path_buf();
    assert_eq!(
        crates_dir.file_name().and_then(|n| n.to_str()),
        Some("crates"),
        "expected the parent of darkmux-types's manifest dir to be named `crates`, got {}",
        crates_dir.display()
    );

    let mut roots = Vec::new();
    let entries = std::fs::read_dir(&crates_dir)
        .unwrap_or_else(|e| panic!("reading {}: {e}", crates_dir.display()));
    let mut crate_count = 0usize;
    for entry in entries {
        let path = entry
            .unwrap_or_else(|e| panic!("reading an entry in {}: {e}", crates_dir.display()))
            .path();
        if path.is_dir() {
            let src = path.join("src");
            if src.is_dir() {
                roots.push(src);
                crate_count += 1;
            }
        }
    }
    assert!(
        crate_count >= 10,
        "crate discovery under {} found only {crate_count} crates with a src/ tree — expected \
         at least 10 (one per current workspace member). Either the workspace shrank a lot, or \
         this discovery is broken and every assertion below is sweeping far less than it claims.",
        crates_dir.display()
    );

    let top_level_src = crates_dir
        .parent()
        .expect("crates/ has a parent (the repo root)")
        .join("src");
    assert!(
        top_level_src.is_dir(),
        "expected {} to exist (the top-level CLI src/ tree)",
        top_level_src.display()
    );
    roots.push(top_level_src);

    roots
}

/// Panics on a missing root, so a moved sweep root never passes vacuously.
fn rust_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    assert!(root.is_dir(), "conformance sweep root does not exist: {}", root.display());
    while let Some(dir) = stack.pop() {
        let entries =
            std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("reading {}: {e}", dir.display()));
        for entry in entries {
            let path = entry
                .unwrap_or_else(|e| panic!("reading an entry in {}: {e}", dir.display()))
                .path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                out.push(path);
            }
        }
    }
    out
}

/// The whole attribute starting at `lines[start]`, bounded on quote-aware `[`/`]` depth across lines, its
/// last line, and any same-line code after its `]`. Panics on an unclosed block rather than skip the file.
fn attr_block(lines: &[&str], start: usize, file_label: &str) -> (String, usize, Option<String>) {
    let mut depth: i32 = 0;
    let mut entered = false;
    let mut out = String::new();
    let mut end = start;
    let mut closed = false;
    let mut trailing: Option<String> = None;
    // Carried across lines: a string can continue over a `\`-newline.
    let mut in_string = false;
    let mut escaped = false;
    for (offset, line) in lines[start..].iter().enumerate() {
        let code = code_only(line);
        end = start + offset;
        let mut close_byte: Option<usize> = None;
        for (bi, ch) in code.char_indices() {
            if in_string {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    in_string = false;
                }
                continue;
            }
            match ch {
                '"' => in_string = true,
                '[' => {
                    depth += 1;
                    entered = true;
                }
                ']' => {
                    depth -= 1;
                    if entered && depth <= 0 && close_byte.is_none() {
                        close_byte = Some(bi + ch.len_utf8());
                    }
                }
                _ => {}
            }
        }
        match close_byte {
            Some(cb) => {
                out.push_str(&code[..cb]);
                out.push('\n');
                let rest = code[cb..].trim();
                if !rest.is_empty() {
                    trailing = Some(rest.to_string());
                }
                closed = true;
                break;
            }
            None => {
                out.push_str(code);
                out.push('\n');
            }
        }
    }
    assert!(
        closed,
        "{file_label}:{}: an attribute block starting here never closed before the end of the \
         scanned range. This scan reads source TEXT, not tokens, and its bracket-depth counter \
         is quote-aware only for ORDINARY double-quoted strings — a RAW string literal \
         (`r#\"...\"#`) or a `/* */` block comment carrying attribute-shaped text can still \
         desync it (the module doc's \"Known limits\" names this as a still-open gap), and so \
         can any other construct this simple text scan doesn't model. This message deliberately \
         does not assert a single specific cause — inspect the source starting at this line for \
         an unbalanced `[`/`]`, a raw string, or a block comment. Left unguarded, this would \
         silently consume every remaining line of the file as part of one never-closing block, \
         and every attribute after it would go unscanned with the assertion staying green — \
         exactly the silent-miss direction this scan promises never happens.",
        start + 1,
    );
    (out, end, trailing)
}

fn all_attr_blocks(lines: &[&str], file_label: &str) -> Vec<(usize, usize, String, Option<String>)> {
    let mut blocks = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if code_only(lines[i]).trim_start().starts_with("#[") {
            let (text, end, trailing) = attr_block(lines, i, file_label);
            blocks.push((i, end, text, trailing));
            i = end + 1;
        } else {
            i += 1;
        }
    }
    blocks
}

/// `struct` or `enum` as a whole word of the line's code.
fn is_type_decl_line(line: &str) -> bool {
    code_only(line)
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .any(|tok| tok == "struct" || tok == "enum")
}

/// The nearest preceding `struct` or `enum` line: the field's container.
fn nearest_container_decl(lines: &[&str], field_idx: usize) -> Option<usize> {
    let mut i = field_idx;
    while i > 0 {
        i -= 1;
        if is_type_decl_line(lines[i]) {
            return Some(i);
        }
    }
    None
}

/// Whether the contiguous attribute blocks directly above `decl_idx` (or on its own line) hold a
/// derive, and whether it names `Deserialize`. Why: #2578.
fn container_derives(
    lines: &[&str],
    blocks: &[(usize, usize, String, Option<String>)],
    decl_idx: usize,
) -> (bool, bool) {
    let mut found = false;
    let mut has_deserialize = false;
    let consider = |text: &str, found: &mut bool, has_deserialize: &mut bool| {
        if text.contains("derive(") {
            *found = true;
            if text.contains("Deserialize") {
                *has_deserialize = true;
            }
        }
    };

    let mut boundary = decl_idx;

    if let Some((b_start, _, b_text, _)) = blocks.iter().find(|(start, _, _, _)| *start == decl_idx) {
        consider(b_text, &mut found, &mut has_deserialize);
        boundary = *b_start;
    }

    let mut candidate = blocks.iter().rposition(|(_, end, _, _)| *end < boundary);
    while let Some(i) = candidate {
        let (b_start, b_end, b_text, _) = &blocks[i];
        let all_blank_between = (*b_end + 1..boundary).all(|li| code_only(lines[li]).trim().is_empty());
        if !all_blank_between {
            break;
        }
        consider(b_text, &mut found, &mut has_deserialize);
        boundary = *b_start;
        candidate = if i == 0 { None } else { Some(i - 1) };
    }

    (found, has_deserialize)
}

fn type_name_from_decl(line: &str) -> Option<String> {
    let tokens: Vec<&str> =
        code_only(line).split(|c: char| !c.is_alphanumeric() && c != '_').filter(|t| !t.is_empty()).collect();
    for (i, tok) in tokens.iter().enumerate() {
        if *tok == "struct" || *tok == "enum" {
            return tokens.get(i + 1).map(|s| s.to_string());
        }
    }
    None
}

/// Token check (not a parser) for an `impl ... Deserialize ... for <Type>` header.
fn impl_deserialize_for_type(header_lines: &[&str]) -> Option<String> {
    let tokens: Vec<&str> = header_lines
        .iter()
        .flat_map(|l| code_only(l).split(|c: char| !c.is_alphanumeric() && c != '_'))
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.first() != Some(&"impl") {
        return None;
    }
    if !tokens.contains(&"Deserialize") {
        return None;
    }
    let for_idx = tokens.iter().position(|t| *t == "for")?;
    tokens.get(for_idx + 1).map(|s| s.to_string())
}

/// Every type a hand-written `impl Deserialize` names in `lines`; the scan collects these crate-wide.
fn collect_hand_deserialize_impls(lines: &[&str], out: &mut HashSet<String>) {
    for i in 0..lines.len() {
        if !lines[i].contains("impl") {
            continue;
        }
        if let Some(name) = impl_deserialize_for_type(&lines[i..=i]) {
            out.insert(name);
            continue;
        }
        if i + 1 < lines.len() {
            if let Some(name) = impl_deserialize_for_type(&lines[i..=i + 1]) {
                out.insert(name);
            }
        }
    }
}

/// Whether `lines` hand-implements `Deserialize` for `type_name` (one file; the sweep uses the crate set).
fn file_hand_impls_deserialize_for(lines: &[&str], type_name: &str) -> bool {
    let mut found = HashSet::new();
    collect_hand_deserialize_impls(lines, &mut found);
    found.contains(type_name)
}

/// The text with string contents removed (quotes kept, escapes honored), so a value spelled `default`
/// is not the keyword.
fn strip_quoted_content(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_string = false;
    let mut escaped = false;
    for ch in text.chars() {
        if in_string {
            if escaped {
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
                continue;
            }
            if ch == '"' {
                in_string = false;
                out.push(ch);
                continue;
            }
            continue;
        }
        if ch == '"' {
            in_string = true;
            out.push(ch);
            continue;
        }
        out.push(ch);
    }
    out
}

fn has_keyword_outside_strings(text: &str, keyword: &str) -> bool {
    strip_quoted_content(text)
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .any(|tok| tok == keyword)
}

/// A bare `Option<...>`, path-qualified or not; `Option`'s own generic argument may hold `::`.
fn is_option_type(field_type: &str) -> bool {
    let trimmed = field_type.trim_start();
    let prefix_end = trimmed.find('<').unwrap_or(trimmed.len());
    let prefix = trimmed[..prefix_end].trim_end();
    let last_segment = prefix.rsplit("::").next().unwrap_or(prefix);
    last_segment == "Option" && trimmed[prefix_end..].starts_with('<')
}

struct Finding {
    file: PathBuf,
    line: usize, // 1-based, the FIELD's own line
    field_text: String,
}

/// `skip_serializing_if` fields in `lines` with no safe exemption; backs both the sweep and the self-tests.
fn scan_lines(lines: &[&str], file_label: &str, crate_hand_impls: &HashSet<String>) -> Vec<(usize, String)> {
    let mut findings = Vec::new();
    let blocks = all_attr_blocks(lines, file_label);
    for (idx, (start, end, text, trailing)) in blocks.iter().enumerate() {
        let (start, end) = (*start, *end);
        if !text.contains("skip_serializing_if") {
            continue;
        }

        // The field: the same-line code after the block's `]`, else the next code line.
        let mut combined = text.clone();
        let mut same_line_field: Option<String> = trailing.as_ref().filter(|t| t.contains(':')).cloned();
        let mut j = end;
        if same_line_field.is_none() {
            let mut jj = end + 1;
            loop {
                if jj >= lines.len() {
                    j = jj;
                    break;
                }
                let trimmed = code_only(lines[jj]).trim();
                if trimmed.is_empty() {
                    jj += 1;
                    continue;
                }
                if trimmed.starts_with("#[") {
                    let (sib_text, sib_end, sib_trailing) = attr_block(lines, jj, file_label);
                    combined.push_str(&sib_text);
                    if let Some(t) = sib_trailing.filter(|t| t.contains(':')) {
                        same_line_field = Some(t);
                        j = sib_end;
                        break;
                    }
                    jj = sib_end + 1;
                    continue;
                }
                j = jj;
                break;
            }
        }
        if same_line_field.is_none() && j >= lines.len() {
            continue; // malformed / attribute at EOF with no field after it — nothing to check
        }

        // Directly adjacent preceding attribute blocks merge in, bounded by the first non-attribute line.
        let mut boundary = start;
        let mut prev_idx = idx;
        while prev_idx > 0 {
            let (prev_start, prev_end, prev_text, prev_trailing) = &blocks[prev_idx - 1];
            let prev_has_own_field = prev_trailing.as_ref().is_some_and(|t| t.contains(':'));
            if prev_has_own_field {
                break;
            }
            let all_blank_between = (*prev_end + 1..boundary).all(|li| code_only(lines[li]).trim().is_empty());
            if !all_blank_between {
                break;
            }
            combined.push_str(prev_text);
            boundary = *prev_start;
            prev_idx -= 1;
        }

        let field_line: String = match &same_line_field {
            Some(t) => t.clone(),
            None => code_only(lines[j]).to_string(),
        };
        let Some(colon) = field_line.find(':') else {
            continue; // not actually a field declaration — this attribute wasn't on a field
        };
        let field_type = field_line[colon + 1..].trim().trim_end_matches(',').to_string();

        // Keywords are matched as whole tokens outside strings: `skip_serializing_if = "is_default"` is no `default`.
        let has_default = has_keyword_outside_strings(&combined, "default");
        if has_default {
            continue; // exemption route 1
        }

        let has_deserialize_with = has_keyword_outside_strings(&combined, "deserialize_with");
        let is_option = is_option_type(&field_type);
        if is_option && !has_deserialize_with {
            continue; // exemption route 2
        }

        let exempt_serialize_only = match nearest_container_decl(lines, start) {
            Some(decl_idx) => {
                let (found, has_deserialize) = container_derives(lines, &blocks, decl_idx);
                let hand_impls_deserialize = type_name_from_decl(lines[decl_idx])
                    .map(|name| {
                        file_hand_impls_deserialize_for(lines, &name) || crate_hand_impls.contains(&name)
                    })
                    .unwrap_or(false);
                found && !has_deserialize && !hand_impls_deserialize
            }
            None => false, // no container found — can't prove the exemption, so don't grant it
        };
        if exempt_serialize_only {
            continue; // exemption route 3
        }

        findings.push((j + 1, lines[j].trim().to_string()));
    }
    findings
}

/// The main assertion: nothing in the swept crates carries an unguarded
/// `skip_serializing_if`.
#[test]
fn every_skip_serializing_if_field_is_default_option_or_write_only() {
    let mut findings: Vec<Finding> = Vec::new();
    for root in sweep_roots() {
        // Each file is read once and scanned twice (crate-wide hand impls, then fields). Why: #2578.
        let files: Vec<(PathBuf, String)> = rust_files(&root)
            .into_iter()
            .map(|file| {
                let src = std::fs::read_to_string(&file)
                    .unwrap_or_else(|e| panic!("reading {}: {e}", file.display()));
                (file, src)
            })
            .collect();

        let mut crate_hand_impls = HashSet::new();
        for (_, src) in &files {
            let lines: Vec<&str> = src.lines().collect();
            collect_hand_deserialize_impls(&lines, &mut crate_hand_impls);
        }

        for (file, src) in &files {
            let lines: Vec<&str> = src.lines().collect();
            let label = file.display().to_string();
            for (line, field_text) in scan_lines(&lines, &label, &crate_hand_impls) {
                findings.push(Finding { file: file.clone(), line, field_text });
            }
        }
    }

    assert!(
        findings.is_empty(),
        "found {} `skip_serializing_if` field(s) with no `default`, not a bare `Option`, and \
         on a type that DOES derive `Deserialize` (#2578 — the exact shape that stopped a real \
         on-disk document from deserializing while every in-memory-only test stayed green):\n{}\n\n\
         Fix: add `default` to the field's `#[serde(...)]` attribute (alongside \
         `skip_serializing_if`) — or, if the omission is genuinely intentional (a newly-required \
         field), confirm every writer of this type's JSON always includes it and document why.",
        findings.len(),
        findings
            .iter()
            .map(|f| format!("  {}:{}: {}", f.file.display(), f.line, f.field_text))
            .collect::<Vec<_>>()
            .join("\n"),
    );
}

/// Negative control: the scan must see a realistic number of skip fields, or the assertion above is vacuous.
#[test]
fn the_scan_actually_finds_a_realistic_number_of_skip_fields() {
    let mut total = 0usize;
    for root in sweep_roots() {
        for file in rust_files(&root) {
            let src = std::fs::read_to_string(&file).unwrap();
            let lines: Vec<&str> = src.lines().collect();
            let label = file.display().to_string();
            total += all_attr_blocks(&lines, &label)
                .iter()
                .filter(|(_, _, t, _)| t.contains("skip_serializing_if"))
                .count();
        }
    }
    assert!(
        total >= 200,
        "the conformance scan found only {total} `skip_serializing_if` occurrence(s) across the \
         swept crates — expected at least 200. Either the sweep roots are wrong, the attribute- \
         block scan no longer matches this codebase's style, or a huge amount of code was \
         deleted — in any case, `every_skip_serializing_if_field_is_default_option_or_write_only` \
         above is not actually testing what it claims to."
    );
}

#[test]
fn a_planted_violation_is_caught() {
    let src = r#"
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Scratch {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<String>,
}
"#;
    let lines: Vec<&str> = src.lines().collect();
    let findings = scan_lines(&lines, "<test>", &HashSet::new());
    assert_eq!(
        findings.len(),
        1,
        "planting `Scratch::items` — skip_serializing_if, no default, non-Option, on a type \
         that derives Deserialize — must be caught exactly once; the scan found {findings:?} \
         instead"
    );
    assert!(findings[0].1.contains("items"), "the finding should point at the `items` field, got: {findings:?}");
}

/// Twin of the above: the SAME planted field, with `default` restored,
/// must NOT be flagged — proves the assertion isn't just always red.
#[test]
fn the_same_field_with_default_restored_is_not_flagged() {
    let src = r#"
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Scratch {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<String>,
}
"#;
    let lines: Vec<&str> = src.lines().collect();
    assert!(
        scan_lines(&lines, "<test>", &HashSet::new()).is_empty(),
        "restoring `default` on the planted field must clear the finding — the scan is not \
         actually keying off `default`'s presence"
    );
}

/// Exemption route 2: a bare `Option` field needs no `default` at all.
#[test]
fn a_bare_option_field_is_not_flagged() {
    let src = r#"
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Scratch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maybe: Option<String>,
}
"#;
    let lines: Vec<&str> = src.lines().collect();
    assert!(scan_lines(&lines, "<test>", &HashSet::new()).is_empty(), "a bare Option field with no deserialize_with must be exempt (route 2)");
}

/// `deserialize_with` disables serde's implicit `Option` default, so the field needs `default`.
#[test]
fn an_option_field_with_deserialize_with_is_flagged() {
    let src = r#"
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Scratch {
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "parse_it")]
    pub maybe: Option<String>,
}
"#;
    let lines: Vec<&str> = src.lines().collect();
    assert_eq!(
        scan_lines(&lines, "<test>", &HashSet::new()).len(),
        1,
        "an Option field with deserialize_with must NOT get the bare-Option exemption — \
         deserialize_with disables serde's implicit default, so omitting the field on read \
         becomes a real failure again"
    );
}

/// Why: #2578.
#[test]
fn a_serialize_only_type_is_not_flagged() {
    let src = r#"
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Scratch {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<String>,
}
"#;
    let lines: Vec<&str> = src.lines().collect();
    assert!(
        scan_lines(&lines, "<test>", &HashSet::new()).is_empty(),
        "a Serialize-only struct (no Deserialize derived) must be exempt (route 3) regardless \
         of whether `default` is present — there's no reader for the omission to break"
    );

    let src_no_default = r#"
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Scratch {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<String>,
}
"#;
    let lines2: Vec<&str> = src_no_default.lines().collect();
    assert!(
        scan_lines(&lines2, "<test>", &HashSet::new()).is_empty(),
        "a Serialize-only struct's skip_serializing_if field must be exempt even with no \
         default at all — the type can never be read back, so there's nothing to protect"
    );
}

/// Why: #2578.
#[test]
fn the_ts_export_cfg_attr_wrapper_does_not_mask_the_real_derive() {
    let src = r#"
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct Scratch {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<String>,
}
"#;
    let lines: Vec<&str> = src.lines().collect();
    let findings = scan_lines(&lines, "<test>", &HashSet::new());
    assert_eq!(
        findings.len(),
        1,
        "a type deriving real Deserialize behind a trailing ts-export cfg_attr wrapper must \
         still be recognized as deriving Deserialize, and its unguarded skip_serializing_if \
         field must be flagged — found {findings:?} instead"
    );
}

#[test]
fn an_enum_variant_field_resolves_to_the_enum_as_its_container() {
    let src = r#"
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Unrelated {
    pub x: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Scratch {
    Variant {
        #[serde(skip_serializing_if = "Vec::is_empty")]
        items: Vec<String>,
    },
}
"#;
    let lines: Vec<&str> = src.lines().collect();
    let findings = scan_lines(&lines, "<test>", &HashSet::new());
    assert_eq!(
        findings.len(),
        1,
        "the enum variant's field must resolve to `Scratch` (which derives Deserialize) as its \
         container, not to the preceding Serialize-only `Unrelated` struct — found {findings:?}"
    );
}

/// Why: #2578.
#[test]
fn an_attribute_with_no_closing_bracket_at_all_panics_instead_of_silently_skipping_the_rest_of_the_file() {
    let src = r#"
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Scratch {
    #[serde(skip_serializing_if = "Vec::is_empty"
    pub items: Vec<String>,
}
"#;
    let lines: Vec<&str> = src.lines().collect();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| scan_lines(&lines, "<planted>", &HashSet::new())));
    assert!(
        result.is_err(),
        "an attribute block with no closing `]` anywhere in the scanned range must panic loudly \
         (naming the file and line) instead of silently skipping the unguarded `items` field \
         that follows it"
    );
    let msg = result.unwrap_err();
    let msg = msg.downcast_ref::<String>().map(String::as_str).unwrap_or("<non-string panic payload>");
    assert!(
        msg.contains("<planted>") && msg.contains("never closed"),
        "the panic must name the file label and explain the block never closed, got: {msg}"
    );
}

#[test]
fn a_trailing_attribute_with_no_closing_bracket_still_panics_with_nothing_downstream_to_miss() {
    let src = r#"
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Scratch {
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub items: Vec<String>,
}

#[cfg_attr(test, doc = "see https://example.com/x"
fn helper() {}
"#;
    let lines: Vec<&str> = src.lines().collect();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| scan_lines(&lines, "<planted-tail>", &HashSet::new())));
    assert!(result.is_err(), "an unclosed trailing attribute must panic even with no field after it to miss");
}

/// Why: #2578.
#[test]
fn a_url_containing_a_double_slash_inside_a_doc_string_does_not_falsely_unbalance_the_attribute_scan() {
    let src = r#"
#[derive(Debug, Clone, Serialize, Deserialize)]
#[doc = "See https://example.com/spec"]
pub struct Scratch {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<String>,
}
"#;
    let lines: Vec<&str> = src.lines().collect();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| scan_lines(&lines, "<planted>", &HashSet::new())));
    assert!(
        result.is_ok(),
        "a `//` inside an ordinary doc-string URL value must not blind the attribute scan or \
         panic — got {:?}",
        result.err()
    );
    assert_eq!(
        result.unwrap().len(),
        1,
        "the scan must still correctly find and flag `items`'s unguarded skip_serializing_if \
         after correctly parsing through the doc-string URL"
    );
}

/// Why: #2578.
#[test]
fn a_help_string_containing_a_url_does_not_falsely_unbalance_the_attribute_scan() {
    let src = r#"
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Scratch {
    #[arg(long, help = "Base URL, e.g. http://localhost:1234")]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<String>,
}
"#;
    let lines: Vec<&str> = src.lines().collect();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| scan_lines(&lines, "<planted>", &HashSet::new())));
    assert!(
        result.is_ok(),
        "a `//` inside a `help = \"...\"` URL value must not blind the attribute scan or panic \
         — got {:?}",
        result.err()
    );
    assert_eq!(result.unwrap().len(), 1, "the scan must still correctly flag `items`'s unguarded skip_serializing_if");
}

/// Why: #2578.
#[test]
fn an_unbalanced_bracket_inside_a_quoted_attribute_string_does_not_break_the_depth_counter() {
    let src = r#"
#[derive(Debug, Clone, Serialize, Deserialize)]
#[doc = "index with arr[0"]
pub struct Scratch {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<String>,
}
"#;
    let lines: Vec<&str> = src.lines().collect();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| scan_lines(&lines, "<planted>", &HashSet::new())));
    assert!(
        result.is_ok(),
        "an unbalanced `[` inside an ordinary quoted attribute string must not desync the \
         bracket-depth counter or panic — got {:?}",
        result.err()
    );
    assert_eq!(result.unwrap().len(), 1, "the scan must still correctly flag `items`'s unguarded skip_serializing_if");
}

/// Why: #2578: `config_access.rs` has a `#[must_use = "..."]` string continued over `\`-newlines.
#[test]
fn a_string_literal_continued_across_multiple_lines_via_backslash_newline_does_not_break_the_depth_counter() {
    let src = "\n\
#[derive(Debug, Clone, Serialize, Deserialize)]\n\
#[must_use = \"line one \\\n\
              line two\"]\n\
pub struct Scratch {\n\
    #[serde(skip_serializing_if = \"Vec::is_empty\")]\n\
    pub items: Vec<String>,\n\
}\n";
    let lines: Vec<&str> = src.lines().collect();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| scan_lines(&lines, "<planted>", &HashSet::new())));
    assert!(
        result.is_ok(),
        "a string literal continued across physical lines via `\\`-newline must not desync the \
         quote-aware depth counter or panic — got {:?}",
        result.err()
    );
    assert_eq!(result.unwrap().len(), 1, "the scan must still correctly flag `items`'s unguarded skip_serializing_if");
}

/// Why: #2578.
#[test]
fn a_serialize_derive_plus_hand_written_deserialize_impl_is_not_exempt() {
    let src = r#"
#[derive(Debug, Clone, Serialize)]
pub struct Scratch {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<String>,
}

impl<'de> Deserialize<'de> for Scratch {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        unimplemented!()
    }
}
"#;
    let lines: Vec<&str> = src.lines().collect();
    let findings = scan_lines(&lines, "<test>", &HashSet::new());
    assert_eq!(
        findings.len(),
        1,
        "a type deriving Serialize only but with a hand-written `impl Deserialize for Scratch` \
         is deserializable and must NOT get the write-only exemption — found {findings:?} instead"
    );
}

#[test]
fn a_serialize_derive_with_no_hand_written_deserialize_impl_stays_exempt() {
    let src = r#"
#[derive(Debug, Clone, Serialize)]
pub struct Scratch {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<String>,
}
"#;
    let lines: Vec<&str> = src.lines().collect();
    assert!(
        scan_lines(&lines, "<test>", &HashSet::new()).is_empty(),
        "with no hand-written Deserialize impl anywhere in the file, the Serialize-only \
         exemption must still apply"
    );
}

/// Why: #2578.
#[test]
fn skip_serializing_if_is_default_value_does_not_grant_the_default_exemption() {
    let src = r#"
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Scratch {
    #[serde(skip_serializing_if = "is_default")]
    pub count: u32,
}
"#;
    let lines: Vec<&str> = src.lines().collect();
    let findings = scan_lines(&lines, "<test>", &HashSet::new());
    assert_eq!(
        findings.len(),
        1,
        "`skip_serializing_if = \"is_default\"` must NOT be mistaken for a real `#[serde(default)]` \
         keyword just because the quoted VALUE contains the substring \"default\" — found \
         {findings:?} instead"
    );
}

/// Why: #2578.
#[test]
fn rename_to_default_does_not_grant_the_default_exemption() {
    let src = r#"
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Scratch {
    #[serde(rename = "default", skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<String>,
}
"#;
    let lines: Vec<&str> = src.lines().collect();
    let findings = scan_lines(&lines, "<test>", &HashSet::new());
    assert_eq!(
        findings.len(),
        1,
        "`rename = \"default\"` must NOT be mistaken for a real `#[serde(default)]` keyword just \
         because the renamed KEY happens to spell \"default\" — found {findings:?} instead"
    );
}

#[test]
fn a_real_default_keyword_next_to_a_default_shaped_value_is_still_recognized() {
    let src = r#"
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Scratch {
    #[serde(default, rename = "default", skip_serializing_if = "is_default")]
    pub count: u32,
}
"#;
    let lines: Vec<&str> = src.lines().collect();
    assert!(
        scan_lines(&lines, "<test>", &HashSet::new()).is_empty(),
        "a real, unquoted `default` keyword must still be recognized even when it sits beside \
         `rename = \"default\"` and `skip_serializing_if = \"is_default\"` on the same attribute"
    );
}

/// Why: #2578.
#[test]
fn default_written_before_skip_serializing_if_on_an_adjacent_line_is_recognized() {
    let src = r#"
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Scratch {
    #[serde(default)]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<String>,
}
"#;
    let lines: Vec<&str> = src.lines().collect();
    assert!(
        scan_lines(&lines, "<test>", &HashSet::new()).is_empty(),
        "`#[serde(default)]` written on its own line directly ABOVE `#[serde(skip_serializing_if \
         = ...)]` (no blank/code line between) is the same split-attribute shape as the \
         already-supported after-ordering — it must be recognized too"
    );
}

#[test]
fn a_default_attribute_separated_by_a_real_line_is_not_merged_backward() {
    let src = r#"
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Scratch {
    #[serde(default)]
    pub other: u32,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<String>,
}
"#;
    let lines: Vec<&str> = src.lines().collect();
    let findings = scan_lines(&lines, "<test>", &HashSet::new());
    assert_eq!(
        findings.len(),
        1,
        "a `default` attribute belonging to a DIFFERENT, preceding field must not be merged into \
         `items`'s check just because it's a `default` attribute somewhere above — found \
         {findings:?} instead"
    );
}

/// Why: #2578.
#[test]
fn a_fully_qualified_option_type_is_exempt() {
    let src = r#"
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Scratch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maybe: std::option::Option<String>,
}
"#;
    let lines: Vec<&str> = src.lines().collect();
    assert!(
        scan_lines(&lines, "<test>", &HashSet::new()).is_empty(),
        "`std::option::Option<T>` is a real, safe bare Option and must get the same route-2 \
         exemption as the unqualified spelling"
    );
}

#[test]
fn an_option_whose_generic_argument_contains_a_path_is_still_exempt() {
    let src = r#"
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Scratch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload: Option<serde_json::Value>,
}
"#;
    let lines: Vec<&str> = src.lines().collect();
    assert!(
        scan_lines(&lines, "<test>", &HashSet::new()).is_empty(),
        "`Option<serde_json::Value>` is a bare Option whose generic argument merely HAS a path — \
         the `::` inside the angle brackets must not defeat the Option check"
    );
}

/// Why: #2578.
#[test]
fn a_derive_on_the_same_line_as_the_struct_declaration_is_recognized() {
    let src = r#"
#[derive(Debug, Clone, Serialize, Deserialize)] pub struct Scratch {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<String>,
}
"#;
    let lines: Vec<&str> = src.lines().collect();
    let findings = scan_lines(&lines, "<test>", &HashSet::new());
    assert_eq!(
        findings.len(),
        1,
        "a derive sharing the struct's own declaration line must still be read — `Scratch` \
         derives Deserialize here and its unguarded field must be flagged — found {findings:?}"
    );
}

#[test]
fn a_serialize_only_derive_on_the_same_line_as_the_struct_declaration_is_exempt() {
    let src = r#"
#[derive(Debug, Clone, Serialize)] pub struct Scratch {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<String>,
}
"#;
    let lines: Vec<&str> = src.lines().collect();
    assert!(
        scan_lines(&lines, "<test>", &HashSet::new()).is_empty(),
        "a Serialize-only derive sharing the struct's own declaration line must still grant the \
         write-only exemption"
    );
}

/// Why: #2578.
#[test]
fn a_multiline_cfg_attr_between_the_derive_and_the_struct_does_not_break_the_write_only_exemption() {
    let src = r#"
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(
    feature = "ts-export",
    derive(ts_rs::TS)
)]
pub struct Scratch {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<String>,
}
"#;
    let lines: Vec<&str> = src.lines().collect();
    assert!(
        scan_lines(&lines, "<test>", &HashSet::new()).is_empty(),
        "a multi-line `#[cfg_attr(...)]` between the real Serialize-only derive and the struct \
         must not break the backward derive lookup — `Scratch` derives Serialize only and its \
         skip_serializing_if field must stay exempt (route 3)"
    );
}

#[test]
fn a_multiline_cfg_attr_between_the_derive_and_the_struct_still_finds_a_real_deserialize_derive() {
    let src = r#"
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(
    feature = "ts-export",
    derive(ts_rs::TS)
)]
pub struct Scratch {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<String>,
}
"#;
    let lines: Vec<&str> = src.lines().collect();
    let findings = scan_lines(&lines, "<test>", &HashSet::new());
    assert_eq!(
        findings.len(),
        1,
        "a multi-line `#[cfg_attr(...)]` between the real derive and the struct must not break \
         the backward derive lookup — `Scratch` derives Deserialize on the line above it and its \
         unguarded field must be flagged — found {findings:?}"
    );
}

/// Why: #2578.
#[test]
fn a_same_line_attribute_and_field_is_attributed_to_its_own_field_not_the_next_line() {
    let src = r#"
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Scratch {
    #[serde(default)] pub level: u8,
    #[serde(skip_serializing_if = "Vec::is_empty")] pub tags: Vec<String>,
}
"#;
    let lines: Vec<&str> = src.lines().collect();
    let findings = scan_lines(&lines, "<test>", &HashSet::new());
    assert_eq!(
        findings.len(),
        1,
        "the same-line attribute-and-field form must be caught exactly once — found {findings:?}"
    );
    assert!(
        findings[0].1.contains("tags"),
        "the finding must point at `tags`'s OWN line (the same-line attribute-and-field form), \
         not some unrelated line the old forward walk stumbled onto — got {findings:?}"
    );
}

/// Why: #2578.
#[test]
fn a_precedings_same_line_fields_default_does_not_leak_into_the_next_fields_check() {
    let src = r#"
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cfg {
    #[serde(default)] pub level: u8,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub names: Vec<String>,
}
"#;
    let lines: Vec<&str> = src.lines().collect();
    let findings = scan_lines(&lines, "<test>", &HashSet::new());
    assert_eq!(
        findings.len(),
        1,
        "`names` carries no `default` of its own and must stay flagged — `level`'s same-line \
         `default` (a different field entirely) must not leak into `names`'s check just because \
         the gap between them is vacuously empty — found {findings:?}"
    );
    assert!(findings[0].1.contains("names"), "the finding must point at `names`, got {findings:?}");
}

#[test]
fn a_same_line_attribute_and_field_with_default_present_is_not_flagged() {
    let src = r#"
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Scratch {
    #[serde(default, skip_serializing_if = "Vec::is_empty")] pub tags: Vec<String>,
}
"#;
    let lines: Vec<&str> = src.lines().collect();
    assert!(
        scan_lines(&lines, "<test>", &HashSet::new()).is_empty(),
        "a same-line attribute-and-field pair that already carries `default` must not be flagged"
    );
}

#[test]
fn a_same_line_attribute_and_field_bare_option_is_exempt() {
    let src = r#"
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Scratch {
    #[serde(skip_serializing_if = "Option::is_none")] pub maybe: Option<String>,
}
"#;
    let lines: Vec<&str> = src.lines().collect();
    assert!(
        scan_lines(&lines, "<test>", &HashSet::new()).is_empty(),
        "a same-line attribute-and-field pair on a bare Option field must stay exempt (route 2)"
    );
}

/// Why: #2578.
#[test]
fn a_hand_written_deserialize_impl_in_a_sibling_file_of_the_same_crate_is_recognized() {
    let src = r#"
#[derive(Debug, Clone, Serialize)]
pub struct Scratch {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<String>,
}
"#;
    let lines: Vec<&str> = src.lines().collect();

    assert!(
        scan_lines(&lines, "<test-a.rs>", &HashSet::new()).is_empty(),
        "with no known cross-file hand impl, a Serialize-only type must still get the \
         write-only exemption"
    );

    let sibling_src = r#"
impl<'de> Deserialize<'de> for Scratch {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        unimplemented!()
    }
}
"#;
    let sibling_lines: Vec<&str> = sibling_src.lines().collect();
    let mut crate_hand_impls = HashSet::new();
    collect_hand_deserialize_impls(&sibling_lines, &mut crate_hand_impls);

    let findings = scan_lines(&lines, "<test-a.rs>", &crate_hand_impls);
    assert_eq!(
        findings.len(),
        1,
        "once the crate-wide hand-impl set names `Scratch` (found in the SIBLING file), the \
         write-only exemption must be denied — `Scratch` is genuinely deserializable via that \
         sibling impl — found {findings:?} instead"
    );
}

/// Why: #2578.
#[test]
fn a_two_line_hand_written_deserialize_impl_header_is_recognized() {
    let src = r#"
#[derive(Debug, Clone, Serialize)]
pub struct Scratch {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<String>,
}

impl<'de> Deserialize<'de>
    for Scratch
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        unimplemented!()
    }
}
"#;
    let lines: Vec<&str> = src.lines().collect();
    let findings = scan_lines(&lines, "<test>", &HashSet::new());
    assert_eq!(
        findings.len(),
        1,
        "a hand-written `impl Deserialize for Scratch` header wrapped across two physical lines \
         must still deny the write-only exemption — found {findings:?} instead"
    );
}

/// Why: #2578.
#[test]
fn an_escaped_quote_inside_an_attribute_string_does_not_flip_quote_parity() {
    let src = r#"
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Scratch {
    #[serde(rename = "a \"default\" value", skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<String>,
}
"#;
    let lines: Vec<&str> = src.lines().collect();
    let findings = scan_lines(&lines, "<test>", &HashSet::new());
    assert_eq!(
        findings.len(),
        1,
        "an escaped quote inside `rename`'s value must not desync quote-parity tracking and \
         expose the escaped \"default\" text as if it were the real, unquoted keyword — found \
         {findings:?} instead"
    );
}

#[test]
fn strip_quoted_content_does_not_toggle_on_an_escaped_quote() {
    let text = r#"rename = "a \"default\" value", skip_serializing_if = "Vec::is_empty""#;
    let stripped = strip_quoted_content(text);
    assert!(
        !has_keyword_outside_strings(&stripped, "default"),
        "an escaped quote inside the value must not flip string parity and expose the escaped \
         \"default\" text as an unquoted keyword — stripped form was: {stripped:?}"
    );
}

/// Why: #2578.
#[test]
fn an_unquoted_token_merely_containing_the_default_keyword_as_a_substring_is_not_mistaken_for_the_real_keyword() {
    let src = r#"
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Scratch {
    #[serde(not_default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<String>,
}
"#;
    let lines: Vec<&str> = src.lines().collect();
    let findings = scan_lines(&lines, "<test>", &HashSet::new());
    assert_eq!(
        findings.len(),
        1,
        "`not_default` is a bare unquoted TOKEN, not the real `default` keyword — a substring \
         check would wrongly grant the exemption (all 24 prior tests stayed green under a \
         substring check, which is exactly why this needed its own dedicated pin) — found \
         {findings:?} instead"
    );
}

#[test]
fn has_keyword_outside_strings_requires_a_whole_token_not_a_substring() {
    assert!(
        !has_keyword_outside_strings("not_default, skip_serializing_if", "default"),
        "`not_default` must not be mistaken for the whole-token keyword `default`"
    );
    assert!(
        has_keyword_outside_strings("not_default, default, skip_serializing_if", "default"),
        "a REAL, separately-present whole-token `default` alongside `not_default` must still \
         be recognized"
    );
}
