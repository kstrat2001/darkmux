//! Finds function boundaries by matching braces, not by parsing: good enough to pick what a review reads.

/// Blanks strings, comments and char literals. `in_block_comment` is the caller's, threaded across every line.
/// An ambiguous `'` reads as a lifetime: the reverse would eat the rest of the line.
pub fn sanitize_line(line: &str, in_block_comment: &mut bool) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(chars.len());
    let mut i = 0usize;
    let mut in_string = false;
    while i < chars.len() {
        if *in_block_comment {
            if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                *in_block_comment = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        let c = chars[i];
        if in_string {
            if c == '\\' {
                i += 2;
                continue;
            }
            if c == '"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if c == '/' && chars.get(i + 1) == Some(&'*') {
            *in_block_comment = true;
            i += 2;
            continue;
        }
        match c {
            '/' if chars.get(i + 1) == Some(&'/') => break,
            '"' => {
                in_string = true;
                out.push(' ');
                i += 1;
            }
            '\'' => {
                if chars.get(i + 1) == Some(&'\\') {
                    if let Some(close) = (i + 2..chars.len()).find(|&j| chars[j] == '\'') {
                        i = close + 1;
                    } else {
                        i += 1;
                    }
                    out.push(' ');
                } else if chars.get(i + 2) == Some(&'\'') {
                    i += 3;
                    out.push(' ');
                } else {
                    out.push(c); // lifetime — no skip
                    i += 1;
                }
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

pub fn brace_delta(line: &str, in_block_comment: &mut bool) -> i32 {
    let mut delta = 0i32;
    for c in sanitize_line(line, in_block_comment).chars() {
        match c {
            '{' => delta += 1,
            '}' => delta -= 1,
            _ => {}
        }
    }
    delta
}

/// In any order or combination, so `pub(crate) async unsafe fn` strips whole.
fn strip_fn_modifiers(line: &str) -> &str {
    let mut rest = line.trim_start();
    loop {
        let mut advanced = false;
        // Before the bare `pub` branch, which would strip only `pub` and leave a signature nothing resolves.
        if let Some(r) = rest.strip_prefix("pub(in ") {
            if let Some(close_idx) = r.find(')') {
                rest = r[close_idx + 1..].trim_start();
                advanced = true;
            }
        }
        if advanced {
            continue;
        }
        for prefix in ["pub(crate)", "pub(super)", "pub(self)", "pub"] {
            if let Some(r) = rest.strip_prefix(prefix) {
                if r.is_empty() || r.starts_with(char::is_whitespace) || r.starts_with('(') {
                    rest = r.trim_start();
                    advanced = true;
                    break;
                }
            }
        }
        if advanced {
            continue;
        }
        for kw in ["const", "async", "unsafe", "default"] {
            if let Some(r) = rest.strip_prefix(kw) {
                if r.starts_with(char::is_whitespace) {
                    rest = r.trim_start();
                    advanced = true;
                    break;
                }
            }
        }
        if advanced {
            continue;
        }
        if let Some(r) = rest.strip_prefix("extern") {
            let r = r.trim_start();
            let r = if let Some(after_quote) = r.strip_prefix('"') {
                match after_quote.find('"') {
                    Some(idx) => after_quote[idx + 1..].trim_start(),
                    None => r,
                }
            } else {
                r
            };
            rest = r;
            advanced = true;
        }
        if !advanced {
            return rest;
        }
    }
}

pub fn is_fn_signature(line: &str) -> bool {
    extract_fn_name(line).is_some()
}

/// `None` for a bare `fn(...)` type, which has no name.
pub fn extract_fn_name(line: &str) -> Option<String> {
    let rest = strip_fn_modifiers(line);
    let rest = rest.strip_prefix("fn")?;
    let rest = rest.strip_prefix(char::is_whitespace)?;
    let rest = rest.trim_start();
    let end = rest
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    Some(rest[..end].to_string())
}

fn is_attached_prefix_line(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("#[") || t.starts_with("///") || t.starts_with("//!")
}

/// Attributes and doc comments above a signature belong to its bundle.
fn extent_start(lines: &[String], sig_idx: usize) -> usize {
    let mut start = sig_idx;
    while start > 0 && is_attached_prefix_line(&lines[start - 1]) {
        start -= 1;
    }
    start
}

/// `None` when the braces never balance within `lines`: the function runs past what is visible.
fn find_fn_extent_end(lines: &[String], sig_idx: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut seen_open = false;
    let mut in_block_comment = false;
    for (i, line) in lines.iter().enumerate().skip(sig_idx) {
        let d = brace_delta(line, &mut in_block_comment);
        if d != 0 {
            seen_open = true;
        }
        depth += d;
        if seen_open && depth <= 0 {
            return Some(i);
        }
    }
    None
}

/// Inclusive, 0-indexed positions in the scanned lines.
pub struct FnSpan {
    pub name: String,
    pub start0: usize,
    pub end0: usize,
    pub closed: bool,
}

fn resolve_span_from_signature(lines: &[String], sig_idx: usize) -> Option<FnSpan> {
    let name = extract_fn_name(&lines[sig_idx])?;
    let start0 = extent_start(lines, sig_idx);
    match find_fn_extent_end(lines, sig_idx) {
        Some(end0) => Some(FnSpan { name, start0, end0, closed: true }),
        None => Some(FnSpan { name, start0, end0: lines.len().saturating_sub(1), closed: false }),
    }
}

/// A `fn` nested inside an earlier function belongs to it and is not listed.
pub fn find_all_fns_in_lines(lines: &[String]) -> Vec<FnSpan> {
    let mut spans = Vec::new();
    let mut i = 0usize;
    while i < lines.len() {
        if is_fn_signature(&lines[i]) {
            if let Some(span) = resolve_span_from_signature(lines, i) {
                // Unclosed resumes at the next line: `end0` may be the end of the window after a brace miscount,
                // and jumping there would silently drop every function that follows. Why: #1333.
                let next = if span.closed { span.end0 + 1 } else { i + 1 };
                spans.push(span);
                i = next.max(i + 1);
                continue;
            }
        }
        i += 1;
    }
    spans
}

/// The nearest `fn` above whose braces contain `touched_idx`, which may sit in a gap between two functions.
pub fn find_enclosing_fn(lines: &[String], touched_idx: usize) -> Option<FnSpan> {
    let mut search_from = touched_idx.min(lines.len().saturating_sub(1));
    loop {
        let sig_idx = (0..=search_from).rev().find(|&i| is_fn_signature(&lines[i]))?;
        let name = extract_fn_name(&lines[sig_idx])?;
        let start0 = extent_start(lines, sig_idx);
        if let Some(end0) = find_fn_extent_end(lines, sig_idx) {
            if end0 >= touched_idx {
                return Some(FnSpan { name, start0, end0, closed: true });
            }
            if sig_idx == 0 {
                return None;
            }
            search_from = sig_idx - 1;
            continue;
        }
        // Never closed in the whole file: report it truncated rather than fail.
        return Some(FnSpan { name, start0, end0: lines.len().saturating_sub(1), closed: false });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(s: &str) -> Vec<String> {
        s.lines().map(str::to_string).collect()
    }

    #[test]
    fn brace_delta_ignores_string_contents() {
        assert_eq!(brace_delta(r#"    let s = "{ not a brace }";"#, &mut false), 0);
    }

    #[test]
    fn brace_delta_ignores_line_comments() {
        assert_eq!(brace_delta("    // this { comment } has braces", &mut false), 0);
    }

    #[test]
    fn brace_delta_distinguishes_lifetime_from_char_literal() {
        assert_eq!(
            brace_delta("fn foo<'a>(x: &'a str) {", &mut false),
            1,
            "lifetime must not eat the real brace"
        );
        assert_eq!(brace_delta("let c = '{';", &mut false), 0, "a char literal brace must not count");
    }

    #[test]
    fn brace_delta_ignores_single_line_block_comment() {
        assert_eq!(brace_delta("    /* if x { */ real_code();", &mut false), 0);
    }

    #[test]
    fn brace_delta_threads_block_comment_state_across_lines() {
        let mut state = false;
        assert_eq!(brace_delta("/* commented out:", &mut state), 0);
        assert!(state, "still inside the block comment after line 1");
        assert_eq!(brace_delta("   while cond {", &mut state), 0, "the brace is still inside the comment");
        assert!(state, "still inside the block comment after line 2");
        assert_eq!(brace_delta("*/ fn real() {", &mut state), 1, "the comment closes, then a real brace counts");
        assert!(!state, "the block comment has closed");
    }

    #[test]
    fn extract_fn_name_handles_modifier_combinations() {
        assert_eq!(extract_fn_name("fn plain(x: u32) {"), Some("plain".to_string()));
        assert_eq!(extract_fn_name("pub fn public_one() {"), Some("public_one".to_string()));
        assert_eq!(extract_fn_name("pub(crate) async fn combo() {"), Some("combo".to_string()));
        assert_eq!(extract_fn_name("pub async unsafe fn many_mods() {"), Some("many_mods".to_string()));
        assert_eq!(extract_fn_name("extern \"C\" fn ffi_fn() {"), Some("ffi_fn".to_string()));
        assert_eq!(extract_fn_name("fn generic<T: Clone>(x: T) {"), Some("generic".to_string()));
        assert_eq!(extract_fn_name("    let x = 1;"), None);
        assert_eq!(extract_fn_name("struct Foo { field: u32 }"), None);
        assert_eq!(
            extract_fn_name("pub(in crate::foo) fn restricted() {"),
            Some("restricted".to_string())
        );
    }

    #[test]
    fn find_all_fns_in_lines_resolves_simple_function() {
        let l = lines("fn foo(x: u32) -> u32 {\n    let y = x + 1;\n    y\n}\n");
        let spans = find_all_fns_in_lines(&l);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].name, "foo");
        assert_eq!(spans[0].start0, 0);
        assert_eq!(spans[0].end0, 3);
        assert!(spans[0].closed);
    }

    #[test]
    fn find_all_fns_in_lines_includes_attributes_and_doc_comments() {
        let l = lines("/// Does a thing.\n#[test]\nfn my_test() {\n    assert!(true);\n}\n");
        let spans = find_all_fns_in_lines(&l);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].start0, 0, "the doc comment + attribute must be included");
        assert_eq!(spans[0].end0, 4);
    }

    #[test]
    fn find_all_fns_in_lines_marks_truncated_when_never_closes() {
        let l = lines("fn long_fn() {\n    let a = 1;\n    let b = 2;\n");
        let spans = find_all_fns_in_lines(&l);
        assert_eq!(spans.len(), 1);
        assert!(!spans[0].closed, "the window never showed a closing brace");
        assert_eq!(spans[0].end0, l.len() - 1);
    }

    /// Why: #1333.
    #[test]
    fn find_all_fns_in_lines_survives_a_commented_out_brace() {
        let l = lines(
            "fn first() {\n    /* if x { */\n    1\n}\n\nfn second() {\n    2\n}\n\nfn third() {\n    3\n}\n",
        );
        let spans = find_all_fns_in_lines(&l);
        assert_eq!(spans.len(), 3, "all three siblings must be found, not just the first");
        assert_eq!(spans[0].name, "first");
        assert!(spans[0].closed, "the commented-out brace must not corrupt the count");
        assert_eq!(spans[1].name, "second");
        assert_eq!(spans[2].name, "third");
    }

    #[test]
    fn find_all_fns_in_lines_survives_a_multiline_block_comment() {
        let l = lines(
            "fn alpha() {\n    /* a comment\n       spanning multiple lines\n       with a { brace */\n    1\n}\n\nfn beta() {\n    2\n}\n",
        );
        let spans = find_all_fns_in_lines(&l);
        assert_eq!(spans.len(), 2, "both functions must be found across the multi-line comment");
        assert_eq!(spans[0].name, "alpha");
        assert!(spans[0].closed);
        assert_eq!(spans[1].name, "beta");
    }

    #[test]
    fn find_enclosing_fn_skips_a_closed_sibling_above() {
        let l = lines(
            "fn sibling_above() {\n    1\n}\n\nfn target() {\n    let x = 2;\n    x\n}\n",
        );
        let span = find_enclosing_fn(&l, 5).expect("should find target, not sibling_above");
        assert_eq!(span.name, "target");
        assert_eq!(span.start0, 4);
        assert_eq!(span.end0, 7);
    }

    #[test]
    fn find_all_fns_in_lines_resolves_every_sibling_in_one_window() {
        let l = lines(
            "fn first() {\n    1\n}\n\nfn second() {\n    2\n}\n\nfn third() {\n    3\n}\n",
        );
        let spans = find_all_fns_in_lines(&l);
        assert_eq!(spans.len(), 3);
        assert_eq!(spans[0].name, "first");
        assert_eq!(spans[1].name, "second");
        assert_eq!(spans[2].name, "third");
        assert!(spans.iter().all(|s| s.closed));
    }

    #[test]
    fn find_all_fns_in_lines_skips_nested_signatures() {
        let l = lines(
            "fn outer() {\n    fn inner() {\n        1\n    }\n    inner()\n}\n",
        );
        let spans = find_all_fns_in_lines(&l);
        assert_eq!(spans.len(), 1, "the nested fn is part of outer's own bundle, not a sibling");
        assert_eq!(spans[0].name, "outer");
    }

    #[test]
    fn find_all_fns_in_lines_empty_when_no_signature_present() {
        let l = lines("    let mid = compute();\n    return mid;\n");
        assert!(find_all_fns_in_lines(&l).is_empty());
    }
}
