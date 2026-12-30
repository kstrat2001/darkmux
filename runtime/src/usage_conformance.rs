//! Every model call emits exactly one usage event; a new call site changes a count
//! here and fails until it is rostered: #2902.

enum Duty {
    /// The HTTP transport itself; its callers owe the event.
    Transport,
    /// `records_in`'s body must contain `marker`; `test` drives the path.
    Emits {
        records_in: (&'static str, &'static str),
        marker: &'static str,
        test: &'static str,
    },
}

struct CallSite {
    /// Path relative to this crate's manifest dir.
    file: &'static str,
    caller: &'static str,
    token: &'static str,
    duty: Duty,
}

const ROSTER: &[CallSite] = &[
    CallSite {
        file: "src/lmstudio.rs",
        caller: "chat",
        token: "post",
        duty: Duty::Transport,
    },
    CallSite {
        file: "src/lmstudio.rs",
        caller: "send_streaming",
        token: "post",
        duty: Duty::Transport,
    },
    // Both replies reach `AgentLoop::plan_calls`, which writes one `model.completed` per call.
    CallSite {
        file: "src/loop_phases.rs",
        caller: "send",
        token: "chat",
        duty: Duty::Emits {
            records_in: ("src/loop_phases.rs", "plan_calls"),
            marker: "append_model_completed(",
            test: "loop_runner::tests::every_compactor_call_lands_as_one_compaction_call_event_and_turns_name_their_model",
        },
    },
    CallSite {
        file: "src/loop_runner.rs",
        caller: "run_streaming_turn",
        token: "chat_streaming_ticking",
        duty: Duty::Emits {
            records_in: ("src/loop_phases.rs", "plan_calls"),
            marker: "append_model_completed(",
            test: "lmstudio::tests::accumulated_stream_carries_the_served_model_from_its_chunks",
        },
    },
    // Each captures its reply before any parsing that can fail, so a refused compaction
    // still accounts for every call.
    CallSite {
        file: "src/compaction.rs",
        caller: "request_narrative_reply",
        token: "chat",
        duty: Duty::Emits {
            records_in: ("src/compaction.rs", "request_narrative_reply"),
            marker: "CompactorCall::from_response(",
            test: "compaction::tests::narrative_compaction_reports_its_one_compactor_call",
        },
    },
    CallSite {
        file: "src/compaction.rs",
        caller: "call_and_parse",
        token: "chat",
        duty: Duty::Emits {
            records_in: ("src/compaction.rs", "call_and_parse"),
            marker: "CompactorCall::from_response(",
            test: "compaction::tests::structured_compaction_reports_its_one_compactor_call",
        },
    },
    // The loop's one compaction site, shared by the resume catch-up and the main loop: #3136.
    CallSite {
        file: "src/loop_phases.rs",
        caller: "attempt_compaction",
        token: "compact",
        duty: Duty::Emits {
            records_in: ("src/loop_phases.rs", "attempt_compaction"),
            marker: "append_compaction_call(",
            test: "loop_runner::tests::every_compactor_call_lands_as_one_compaction_call_event_and_turns_name_their_model",
        },
    },
    CallSite {
        file: "src/loop_phases.rs",
        caller: "structured_compaction",
        token: "structured_compact",
        duty: Duty::Emits {
            records_in: ("src/loop_phases.rs", "attempt_compaction"),
            marker: "append_compaction_call(",
            test: "compaction::tests::structured_compaction_reports_its_one_compactor_call",
        },
    },
];

/// Counted as identifiers: a call, a bare call after `use`, and a path reference that
/// could be bound and called later. Test-only and raw `ureq` names count too.
const NAMES: &[&str] = &[
    "post",
    "request",
    "chat",
    "chat_streaming",
    "chat_streaming_ticking",
    "compact",
    "structured_compact",
];

fn is_test_only_file(rel: &str) -> bool {
    rel.ends_with("_tests.rs") || rel == "src/test_support.rs" || rel == "src/usage_conformance.rs"
}

/// Braces inside string, raw-string and char literals are skipped; a mismatch fails loudly.
fn block_range(src: &str, from: usize) -> std::ops::Range<usize> {
    let b = src.as_bytes();
    let open = from + src[from..].find('{').expect("a block opens");
    let is_ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let mut depth = 0usize;
    let mut i = open;
    while i < b.len() {
        match b[i] {
            b'r' if (i == 0 || !is_ident(b[i - 1]))
                && matches!(b.get(i + 1), Some(b'"') | Some(b'#')) =>
            {
                let mut j = i + 1;
                let mut hashes = 0;
                while b.get(j) == Some(&b'#') {
                    hashes += 1;
                    j += 1;
                }
                if b.get(j) == Some(&b'"') {
                    let close = format!("\"{}", "#".repeat(hashes));
                    let end = src[j + 1..].find(&close).expect("raw string closes");
                    i = j + 1 + end + close.len();
                    continue;
                }
            }
            b'"' => {
                let mut j = i + 1;
                while b[j] != b'"' {
                    j += if b[j] == b'\\' { 2 } else { 1 };
                }
                i = j + 1;
                continue;
            }
            b'\'' => {
                // A char literal (`'{'`, `'\n'`, `'\''`), not a lifetime.
                if b.get(i + 1) == Some(&b'\\') {
                    let end = src[i + 3..].find('\'').expect("char literal closes");
                    i = i + 3 + end + 1;
                    continue;
                }
                if b.get(i + 2) == Some(&b'\'') {
                    i += 3;
                    continue;
                }
                let ch_len = src[i + 1..].chars().next().map_or(1, char::len_utf8);
                if b.get(i + 1 + ch_len) == Some(&b'\'') {
                    i += 2 + ch_len;
                    continue;
                }
            }
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return open..i + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    panic!("unbalanced braces after byte {from}");
}

/// Every `#[cfg(test)]` item cut, comment lines dropped and literal contents blanked.
fn production_source(src: &str) -> String {
    let mut prod = src
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    // A string's contents are not code: an error message naming a call is not a call.
    prod = blank_literals(&prod);
    while let Some(at) = prod.find("#[cfg(test)]") {
        let after = at + "#[cfg(test)]".len();
        let semi = prod[after..].find(';').map(|i| after + i);
        let brace = prod[after..].find('{').map(|i| after + i);
        let end = match (semi, brace) {
            (Some(s), Some(b)) if s < b => s + 1,
            (_, Some(b)) => block_range(&prod, b).end,
            (Some(s), None) => s + 1,
            (None, None) => prod.len(),
        };
        prod.replace_range(at..end, "");
    }
    prod
}

fn declared_fn(line: &str) -> Option<&str> {
    let at = line.find("fn ")?;
    if at > 0 && !line[..at].ends_with(' ') {
        return None;
    }
    let rest = &line[at + 3..];
    let end = rest.find(|c: char| !(c.is_alphanumeric() || c == '_'))?;
    (end > 0 && rest[end..].starts_with(['(', '<'])).then(|| &rest[..end])
}

/// Newlines are kept, so line structure survives.
fn blank_literals(src: &str) -> String {
    let chars: Vec<char> = src.chars().collect();
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = String::with_capacity(src.len());
    let blank = |out: &mut String, c: char| out.push(if c == '\n' { '\n' } else { ' ' });
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        // Raw string: r"…", r#"…"#, br"…".
        if c == 'r' && (i == 0 || !is_ident(chars[i - 1]) || (chars[i - 1] == 'b' && (i < 2 || !is_ident(chars[i - 2])))) {
            let mut j = i + 1;
            while chars.get(j) == Some(&'#') {
                j += 1;
            }
            if chars.get(j) == Some(&'"') {
                let hashes = j - i - 1;
                out.extend(&chars[i..=j]);
                let mut k = j + 1;
                loop {
                    if chars[k] == '"' && (0..hashes).all(|h| chars.get(k + 1 + h) == Some(&'#')) {
                        break;
                    }
                    blank(&mut out, chars[k]);
                    k += 1;
                }
                out.extend(&chars[k..=k + hashes]);
                i = k + hashes + 1;
                continue;
            }
        }
        if c == '"' {
            out.push('"');
            let mut k = i + 1;
            while chars[k] != '"' {
                if chars[k] == '\\' {
                    blank(&mut out, chars[k]);
                    k += 1;
                }
                blank(&mut out, chars[k]);
                k += 1;
            }
            out.push('"');
            i = k + 1;
            continue;
        }
        if c == '\'' {
            // A char literal ('"', '\'', 'x'), not a lifetime.
            if chars.get(i + 1) == Some(&'\\') {
                let end = (i + 3..chars.len()).find(|&k| chars[k] == '\'').expect("char literal closes");
                out.push_str(&" ".repeat(end - i + 1));
                i = end + 1;
                continue;
            }
            if chars.get(i + 2) == Some(&'\'') {
                out.push_str("   ");
                i += 3;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

/// A called name or a path reference counts; a declaration does not, and `use` lines
/// are [`aliases_of`]'s.
fn call_sites(prod: &str, name: &str) -> Vec<String> {
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    let mut current = String::from("<no fn>");
    let mut out = Vec::new();
    for line in prod.lines() {
        if let Some(decl) = declared_fn(line) {
            current = decl.to_string();
        }
        if line.trim_start().starts_with("use ") || line.trim_start().starts_with("pub use ") {
            continue;
        }
        for (at, _) in line.match_indices(name) {
            let before = &line[..at];
            let after = &line[at + name.len()..];
            if before.chars().next_back().is_some_and(is_ident)
                || after.chars().next().is_some_and(is_ident)
            {
                continue;
            }
            if before.trim_end().ends_with("fn") {
                continue;
            }
            if after.trim_start().starts_with('(') || before.ends_with("::") {
                out.push(current.clone());
            }
        }
    }
    out
}

/// `use` lines that import a counted name under another name, which would
/// hide its calls from [`call_sites`].
fn aliases_of(prod: &str, name: &str) -> Vec<String> {
    prod.lines()
        .filter(|l| l.trim_start().starts_with("use ") || l.trim_start().starts_with("pub use "))
        .filter(|l| l.contains(&format!("{name} as ")))
        .map(|l| l.trim().to_string())
        .collect()
}

fn crate_sources() -> Vec<String> {
    fn walk(dir: &std::path::Path, root: &std::path::Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, root, out);
            } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                let rel = path.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
                if !is_test_only_file(&rel) {
                    out.push(rel);
                }
            }
        }
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut out = Vec::new();
    walk(&root.join("src"), root, &mut out);
    out.sort();
    out
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel))
        .unwrap_or_else(|e| panic!("{rel}: {e}"))
}

fn fn_body(file: &str, name: &str) -> String {
    let prod = production_source(&read(file));
    let mut offset = 0;
    for line in prod.split_inclusive('\n') {
        if declared_fn(line) == Some(name) {
            let r = block_range(&prod, offset);
            return prod[r].to_string();
        }
        offset += line.len();
    }
    panic!("{file}: no production fn `{name}`");
}

#[test]
fn every_model_call_site_is_on_the_roster() {
    let files = crate_sources();
    assert!(
        files.iter().any(|f| f == "src/loop_runner.rs") && files.iter().any(|f| f.starts_with("src/tools/")),
        "the walk must see the whole crate: {files:?}"
    );
    for file in &files {
        let prod = production_source(&read(file));
        for token in NAMES {
            let aliases = aliases_of(&prod, token);
            assert!(
                aliases.is_empty(),
                "{file}: {aliases:?} imports `{token}` under another name, which hides its calls \
                 from this roster (#2902); call it by its own name"
            );
            let mut found = call_sites(&prod, token);
            found.sort();
            let mut rostered: Vec<String> = ROSTER
                .iter()
                .filter(|c| c.file == file && c.token == *token)
                .map(|c| c.caller.to_string())
                .collect();
            rostered.sort();
            assert_eq!(
                found, rostered,
                "{file}: production calls of `{token}` (by enclosing fn) differ from the usage \
                 roster. A new model call must decide its usage event (#2902): write one \
                 trajectory event per call that the host maps to `telemetry.tokens`, and add a \
                 `CallSite` naming its behavioral test."
            );
        }
    }
}

#[test]
fn every_roster_path_reaches_its_event() {
    for site in ROSTER {
        if let Duty::Emits { records_in: (file, func), marker, test } = site.duty {
            assert!(
                fn_body(file, func).contains(marker),
                "{}::{} calls `{}` but `{func}` in {file} never reaches `{marker}` \
                 (behavioral test: {test})",
                site.file,
                site.caller,
                site.token
            );
        }
    }
}

/// The walk's own parser, red-proven on a fixture.
#[test]
fn production_source_cuts_test_items_but_keeps_what_follows() {
    let src = "fn a() { x.chat(r); }\n#[cfg(test)]\nfn t() { y.chat(r); }\n#[cfg(test)]\nmod tests {\n fn u() { z.chat(r); }\n}\nfn b() { w.chat(r); }\npub fn chat(&self) {}\n";
    let prod = production_source(src);
    assert_eq!(call_sites(&prod, "chat"), vec!["a".to_string(), "b".to_string()]);
}

/// The drain must stay in `attempt_compaction`, after both strategies' calls: #3136.
#[test]
fn each_loop_compaction_site_drains_its_own_calls() {
    let body = fn_body("src/loop_phases.rs", "attempt_compaction");
    let sites = body.matches("compaction::compact(").count()
        + body.matches("self.structured_compaction(").count();
    assert_eq!(sites, 2, "one call per strategy at the one site");
    assert_eq!(
        body.matches("self.trajectory.append_compaction_call(").count(),
        1,
        "one `compaction.call` drain, after both strategies' calls (#2902)"
    );
    let drain = body.find("self.trajectory.append_compaction_call(").unwrap();
    assert!(
        body.match_indices("compaction::compact(").chain(body.match_indices("self.structured_compaction(")).all(|(at, _)| at < drain),
        "the drain follows every compactor call it accounts for"
    );
    for caller in ["compact_thread", "compact_after_resume"] {
        assert_eq!(
            fn_body("src/loop_phases.rs", caller).matches("self.attempt_compaction(").count(),
            1,
            "`{caller}` compacts through the one site"
        );
    }
}

/// Each compaction site marks its start before its compactor call: #2915.
#[test]
fn each_loop_compaction_site_marks_its_start_before_the_call() {
    let body = fn_body("src/loop_phases.rs", "attempt_compaction");
    let starts: Vec<usize> = body.match_indices("trajectory.append_compaction_start(").map(|(i, _)| i).collect();
    let calls: Vec<usize> = body.match_indices("compaction::compact(").map(|(i, _)| i).collect();
    assert_eq!(calls.len(), 1, "the one compaction site (#3136)");
    assert_eq!(starts.len(), calls.len(), "one `compaction.start` per compaction site (#2915)");
    for (s, c) in starts.iter().zip(&calls) {
        assert!(s < c, "a site's start marker must precede its compactor call (#2915)");
    }
}
