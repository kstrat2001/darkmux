//! Unified-diff parsing, a port of the bundler's `parse_diff`; lives here so darkmux-lab and review delivery share
//! one parser (lab re-exports it). Why: #2310.

use std::collections::BTreeSet;


#[derive(Debug, Clone, Default)]
pub struct Hunk {
    pub new_start: u32,
    /// (#2310) The OLD side's start: a mod kit's old side is in the same coordinates as the PR diff's new side.
    pub old_start: u32,
    /// Added and context lines both: the enclosing function is found through either. Do not narrow; see
    /// `added_line_numbers` for "actually added".
    pub new_lines: BTreeSet<u32>,
    /// Only the `+` lines of `new_lines`, for asking whether a line was really changed (#1605).
    pub added_line_numbers: BTreeSet<u32>,
    pub old_block: Vec<String>,
    pub new_block: Vec<String>,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    /// (#3758) The hunk as parsed, which `mods.gate` re-serializes and applies, so it tests what delivery suggests.
    pub body: Vec<String>,
}

/// `(path, hunks)` in first-appearance order, as the reference's `dict.setdefault` gives for deterministic bundles.
pub fn parse_diff(diff_text: &str) -> Vec<(String, Vec<Hunk>)> {
    let mut files: Vec<(String, Vec<Hunk>)> = Vec::new();
    let mut path: Option<String> = None;
    let mut cur: Option<Hunk> = None;
    let mut new_ln: u32 = 0;
    // Used only to decide whether the open hunk is finished (signal 3 below, #2310).
    let mut declared = HunkHeader { old_start: 0, old_count: 0, new_start: 0, new_count: 0 };

    fn flush(files: &mut Vec<(String, Vec<Hunk>)>, path: &Option<String>, cur: &mut Option<Hunk>) {
        if let (Some(h), Some(p)) = (cur.take(), path) {
            match files.iter_mut().find(|(fp, _)| fp == p) {
                Some(entry) => entry.1.push(h),
                None => files.push((p.clone(), vec![h])),
            }
        }
    }

    // Indexed: a file header is the adjacent `--- `/`+++ ` pair, so it needs a one-line lookahead (#2310).
    let lines: Vec<&str> = diff_text.lines().collect();
    let mut i = 0usize;
    while i < lines.len() {
        let ln = lines[i];
        // (#2310) A header is positional: a `--- `/`+++ ` pair, a lone `+++ ` with no hunk open, or a lone `+++ ` before `@@`
        // once the open hunk met its declared counts. Anything else is content. Known corners: #3914.
        if ln.starts_with("--- ") {
            if let Some(next) = lines.get(i + 1).and_then(|n| n.strip_prefix("+++ ")) {
                flush(&mut files, &path, &mut cur);
                path = header_path(next);
                cur = None;
                i += 2;
                continue;
            }
        }
        if let Some(rest) = ln.strip_prefix("+++ ") {
            let hunk_finished = match cur.as_ref() {
                None => true,
                Some(h) => {
                    // Lines consumed so far, read off the hunk: new-side cursor and `old_block`.
                    let consumed_new = new_ln.saturating_sub(h.new_start);
                    let consumed_old = h.old_block.len() as u32;
                    // A pure deletion declares `+c,0`: fall back to the old side, or the hunk finishes before it starts.
                    consumed_new >= declared.new_count && (declared.new_count > 0 || consumed_old >= declared.old_count)
                }
            };
            if hunk_finished && lines.get(i + 1).is_some_and(|n| parse_hunk_header(n).is_some()) {
                flush(&mut files, &path, &mut cur);
                path = header_path(rest);
                i += 1;
                continue;
            }
        }
        i += 1;
        if let Some(h) = parse_hunk_header(ln) {
            flush(&mut files, &path, &mut cur);
            cur = Some(Hunk {
                new_start: h.new_start,
                old_start: h.old_start,
                ..Default::default()
            });
            new_ln = h.new_start;
            declared = h;
            continue;
        }
        let Some(h) = cur.as_mut().filter(|_| path.is_some()) else {
            continue;
        };
        // (#3758) A non-content line ends the hunk, so prose or a closing fence after a kit's last line is not context.
        // `\ No newline at end of file` is the one non-content line inside a hunk.
        if !push_hunk_line(h, ln, &mut new_ln) && !ln.starts_with('\\') {
            flush(&mut files, &path, &mut cur);
        }
    }
    flush(&mut files, &path, &mut cur);
    files
}

/// Add hunk-body line `ln` to `h` (`new_ln` is the new-side cursor), or
/// `false` when `ln` is not hunk content.
fn push_hunk_line(h: &mut Hunk, ln: &str, new_ln: &mut u32) -> bool {
    let content = push_hunk_content(h, ln, new_ln);
    if content {
        h.body.push(if ln.is_empty() || ln == "\r" { " ".to_string() } else { ln.to_string() });
    }
    content
}

fn push_hunk_content(h: &mut Hunk, ln: &str, new_ln: &mut u32) -> bool {
    if let Some(content) = ln.strip_prefix('+') {
        h.added.push(content.to_string());
        h.new_block.push(content.to_string());
        h.new_lines.insert(*new_ln);
        h.added_line_numbers.insert(*new_ln);
        *new_ln += 1;
    } else if let Some(content) = ln.strip_prefix('-') {
        h.removed.push(content.to_string());
        h.old_block.push(content.to_string());
    } else if let Some(content) = ln.strip_prefix(' ') {
        h.old_block.push(content.to_string());
        h.new_block.push(content.to_string());
        h.new_lines.insert(*new_ln);
        *new_ln += 1;
    } else if ln.is_empty() || ln == "\r" {
        // (#2310) An empty line is empty context: editors and the GitHub API strip git's lone space, and skipping it
        // would shift every later line number.
        h.old_block.push(String::new());
        h.new_block.push(String::new());
        h.new_lines.insert(*new_ln);
        *new_ln += 1;
    } else {
        return false;
    }
    true
}

/// (#3758) The one check of where a hunk lands, run by `mods.gate` and by review delivery before it anchors:
/// `git apply` places a hunk by context and `+N`, never the `-N` a suggestion uses.
pub fn old_side_at<'a>(h: &Hunk, start: u32, line_at: impl Fn(u32) -> Option<&'a str>) -> bool {
    (0u32..).zip(&h.old_block).all(|(i, want)| start.checked_add(i).and_then(&line_at) == Some(want.as_str()))
}

/// Every 1-indexed line of `file_lines` where hunk `h`'s old side starts.
pub fn old_side_starts(h: &Hunk, file_lines: &[&str]) -> Vec<u32> {
    let line_at = |n: u32| n.checked_sub(1).and_then(|i| file_lines.get(i as usize)).copied();
    (1..=file_lines.len() as u32).filter(|&start| old_side_at(h, start, line_at)).collect()
}

/// (#2310) The one path normalizer (lab's `diff_git_header_paths` uses it too). Cuts at a tab, drops a lone `\r`, strips
/// an optional `b/` (never `a/`); a `--no-prefix` repo whose top directory is `b` is the sacrificed corner.
pub fn header_path(rest: &str) -> Option<String> {
    let p = rest.split('\t').next().unwrap_or(rest);
    let p = p.strip_suffix('\r').unwrap_or(p);
    // (#2310) `core.quotepath` C-quotes odd paths, so unquote before the prefix strip. A quoted value that does not
    // decode binds no file, like `/dev/null`, rather than an unmatchable raw path.
    let owned;
    let p = if p.starts_with('"') {
        owned = unquote_c_path(p)?;
        owned.as_str()
    } else {
        p
    };
    // Only `b/`: no dialect puts `a/` on the new side (#2310).
    let p = p.strip_prefix("b/").unwrap_or(p);
    if p.is_empty() || p == "/dev/null" {
        None
    } else {
        Some(p.to_string())
    }
}

/// `None` is a refusal: [`header_path`] binds no file for a `"` value that does not decode (#2310).
fn unquote_c_path(s: &str) -> Option<String> {
    let inner = s.strip_prefix('"')?.strip_suffix('"')?;
    let b = inner.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0usize;
    while i < b.len() {
        if b[i] != b'\\' || i + 1 >= b.len() {
            out.push(b[i]);
            i += 1;
            continue;
        }
        let c = b[i + 1];
        if c.is_ascii_digit() && c < b'8' {
            let mut v: u32 = 0;
            let mut n = 0usize;
            while n < 3 {
                match b.get(i + 1 + n) {
                    Some(d) if d.is_ascii_digit() && *d < b'8' => {
                        v = v * 8 + u32::from(d - b'0');
                        n += 1;
                    }
                    _ => break,
                }
            }
            // 0o400..=0o777 is not a byte and git never emits one: refuse rather than truncate into another file's name.
            out.push(u8::try_from(v).ok()?);
            i += 1 + n;
            continue;
        }
        out.push(match c {
            b'a' => 0x07,
            b'b' => 0x08,
            b'f' => 0x0c,
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'v' => 0x0b,
            other => other,
        });
        i += 2;
    }
    String::from_utf8(out).ok()
}

/// (#2310) The counts are load-bearing: they decide whether an open hunk finished. An omitted count means 1.
#[derive(Debug, Clone, Copy)]
struct HunkHeader {
    old_start: u32,
    old_count: u32,
    new_start: u32,
    new_count: u32,
}

/// Hand-rolled `^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@`.
fn parse_hunk_header(ln: &str) -> Option<HunkHeader> {
    let rest = ln.strip_prefix("@@ -")?;
    let space = rest.find(' ')?;
    let mut minus = rest[..space].split(',');
    let old_start: u32 = minus.next()?.parse().ok()?;
    let old_count: u32 = match minus.next() {
        Some(d) => d.parse().ok()?,
        None => 1,
    };
    let after_minus = &rest[space + 1..];
    let plus_digits = after_minus.strip_prefix('+')?;
    let end = plus_digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(plus_digits.len());
    if end == 0 {
        return None;
    }
    // After the digits: `,` or ` ` then ` @@`, else not a hunk header (defensive).
    let tail = &plus_digits[end..];
    if !(tail.starts_with(',') || tail.starts_with(' ')) {
        return None;
    }
    let new_start: u32 = plus_digits[..end].parse().ok()?;
    let new_count: u32 = match tail.strip_prefix(',') {
        Some(after_comma) => {
            let n = after_comma.find(|c: char| !c.is_ascii_digit()).unwrap_or(after_comma.len());
            after_comma[..n].parse().ok()?
        }
        None => 1,
    };
    Some(HunkHeader { old_start, old_count, new_start, new_count })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_no_newline_marker_inside_a_hunk_keeps_the_hunk_open() {
        let diff = "--- a/x.ts\n+++ b/x.ts\n@@ -1,2 +1,2 @@\n keep\n-old\n\\ No newline at end of file\n+new\n\\ No newline at end of file\n";
        let files = parse_diff(diff);
        assert_eq!(files[0].1[0].old_block, vec!["keep", "old"]);
        assert_eq!(files[0].1[0].new_block, vec!["keep", "new"]);
        assert_eq!(files[0].1[0].body, vec![" keep", "-old", "+new"], "the body in order, markers kept");
    }

    #[test]
    fn a_bare_blank_body_line_is_recorded_as_empty_context() {
        let files = parse_diff("--- a/x\n+++ b/x\n@@ -1,2 +1,2 @@\n\n-a\n+b\n");
        assert_eq!(files[0].1[0].body, vec![" ", "-a", "+b"]);
    }

    #[test]
    fn a_line_that_is_not_hunk_content_ends_the_hunk() {
        let diff = "```diff\n--- a/x.ts\n+++ b/x.ts\n@@ -4,2 +4,2 @@\n keep\n-old\n+new\n```\n\n That is all.\n";
        let files = parse_diff(diff);
        assert_eq!(files[0].1[0].old_block, vec!["keep", "old"]);
        assert_eq!(files[0].1[0].new_block, vec!["keep", "new"]);
    }

    #[test]
    fn a_hunk_s_old_side_is_found_only_where_it_really_is() {
        let h = &parse_diff("--- a/x\n+++ b/x\n@@ -2,2 +2,2 @@\n b\n-c\n+C\n")[0].1[0];
        let lines = ["a", "b", "c", "b", "c"];
        let at = |n: u32| n.checked_sub(1).and_then(|i| lines.get(i as usize)).copied();
        assert!(old_side_at(h, 2, at));
        assert!(!old_side_at(h, 1, at) && !old_side_at(h, 5, at) && !old_side_at(h, u32::MAX, at));
        assert_eq!(old_side_starts(h, &lines), vec![2, 4]);
    }

    #[test]
    fn parses_single_file_single_hunk() {
        // An explicit line array: a `\` continuation would strip the leading space on context lines.
        let diff = [
            "diff --git a/x.ts b/x.ts",
            "--- a/x.ts",
            "+++ b/x.ts",
            "@@ -1,3 +1,4 @@",
            " line one",
            "-old line",
            "+new line",
            "+added line",
            " line four",
            "",
        ]
        .join("\n");
        let files = parse_diff(&diff);
        assert_eq!(files.len(), 1);
        let (path, hunks) = &files[0];
        assert_eq!(path, "x.ts");
        assert_eq!(hunks.len(), 1);
        let h = &hunks[0];
        assert_eq!(h.new_start, 1);
        assert_eq!(h.old_start, 1, "(#2310 P4b) the OLD-side start line, from the header's `-a`");
        assert_eq!(h.added, vec!["new line", "added line"]);
        assert_eq!(h.removed, vec!["old line"]);
        assert_eq!(
            h.new_lines,
            [1, 2, 3, 4].into_iter().collect::<BTreeSet<u32>>()
        );
        assert_eq!(
            h.added_line_numbers,
            [2, 3].into_iter().collect::<BTreeSet<u32>>()
        );
    }

    #[test]
    fn dev_null_target_drops_file() {
        let diff = "+++ /dev/null\n@@ -1,2 +0,0 @@\n-gone\n-gone2\n";
        let files = parse_diff(diff);
        assert!(files.is_empty());
    }

    #[test]
    fn multiple_hunks_same_file_collect_under_one_entry() {
        let diff = ["--- a/a.ts", "+++ b/a.ts", "@@ -1,1 +1,1 @@", "+x", "--- a/a.ts", "+++ b/a.ts", "@@ -10,1 +10,1 @@", "+y", ""].join("\n");
        let files = parse_diff(&diff);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].1.len(), 2);
        assert_eq!(files[0].1[0].added, vec!["x"]);
        assert_eq!(files[0].1[1].added, vec!["y"]);
    }

    /// Header shapes transcribed from real `git diff --cached -M`, `--no-prefix` and BSD `diff -Naur` output.
    #[test]
    fn every_unified_diff_dialect_parses_to_the_same_file_and_lines() {
        let body = ["@@ -1,3 +1,4 @@", " a", "-b", "+B", "+B2", " c"];
        let dialects: Vec<(&str, Vec<String>)> = vec![
            (
                "git default (a/ b/ prefixes)",
                vec!["diff --git a/src/x.ts b/src/x.ts".into(), "--- a/src/x.ts".into(), "+++ b/src/x.ts".into()],
            ),
            (
                "git --no-prefix",
                vec!["diff --git src/x.ts src/x.ts".into(), "--- src/x.ts".into(), "+++ src/x.ts".into()],
            ),
            (
                "diff -Naur (no prefix, tab + timestamp)",
                vec![
                    "diff -Naur old/src/x.ts new/src/x.ts".into(),
                    "--- old/src/x.ts\t2026-09-05 08:45:23".into(),
                    "+++ src/x.ts\t2026-09-05 08:45:23".into(),
                ],
            ),
            (
                "git default + tab-and-timestamp suffix",
                vec!["--- a/src/x.ts\t2026-09-05 08:45:23".into(), "+++ b/src/x.ts\t2026-09-05 08:45:23".into()],
            ),
        ];
        for (label, header) in dialects {
            let mut lines = header;
            lines.extend(body.iter().map(|s| s.to_string()));
            for (sep, sep_label) in [("\n", "LF"), ("\r\n", "CRLF")] {
                let text = lines.join(sep) + sep;
                let files = parse_diff(&text);
                assert_eq!(files.len(), 1, "{label} / {sep_label}: parsed {files:?}");
                assert_eq!(files[0].0, "src/x.ts", "{label} / {sep_label}");
                assert_eq!(files[0].1.len(), 1, "{label} / {sep_label}");
                let h = &files[0].1[0];
                assert_eq!(h.added, vec!["B", "B2"], "{label} / {sep_label}");
                assert_eq!(h.removed, vec!["b"], "{label} / {sep_label}");
                assert_eq!(h.new_start, 1, "{label} / {sep_label}");
                assert_eq!(h.old_start, 1, "{label} / {sep_label}");
                assert_eq!(h.new_lines, [1, 2, 3, 4].into_iter().collect::<BTreeSet<u32>>(), "{label} / {sep_label}");
                assert_eq!(h.added_line_numbers, [2, 3].into_iter().collect::<BTreeSet<u32>>(), "{label} / {sep_label}");
            }
        }
    }

    #[test]
    fn dev_null_target_drops_file_in_every_dialect() {
        for header in ["+++ /dev/null", "+++ b//dev/null", "+++ /dev/null\t2026-09-05 08:45:23"] {
            let diff = format!("{header}\n@@ -1,2 +0,0 @@\n-gone\n-gone2\n");
            assert!(parse_diff(&diff).is_empty(), "{header}");
        }
    }

    #[test]
    fn a_plus_plus_plus_line_inside_a_hunk_is_content_not_a_header() {
        let diff = ["+++ b/x.ts", "@@ -1,3 +1,4 @@", " a", "+++ foo", " b", "+z", ""].join("\n");
        let files = parse_diff(&diff);
        assert_eq!(files.len(), 1, "no phantom second file: {files:?}");
        assert_eq!(files[0].0, "x.ts");
        assert_eq!(files[0].1.len(), 1, "the hunk is not truncated: {:?}", files[0].1);
        let h = &files[0].1[0];
        assert_eq!(h.new_lines, [1, 2, 3, 4].into_iter().collect::<BTreeSet<u32>>());
        assert_eq!(h.added_line_numbers, [2, 4].into_iter().collect::<BTreeSet<u32>>());
        assert_eq!(h.added, vec!["++ foo", "z"]);
    }

    #[test]
    fn a_half_headered_concatenation_binds_every_file_not_just_the_first() {
        let diff = ["+++ b/a.ts", "@@ -1,1 +1,1 @@", "+x", "+++ b/b.ts", "@@ -1,1 +1,1 @@", "+y", ""].join("\n");
        let files = parse_diff(&diff);
        assert_eq!(files.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>(), vec!["a.ts", "b.ts"]);
        assert_eq!(files[0].1[0].added, vec!["x"]);
        assert_eq!(files[1].1[0].added, vec!["y"]);
    }

    #[test]
    fn added_and_removed_lines_whose_content_starts_with_a_marker_are_kept() {
        let diff = ["--- a/x.ts", "+++ b/x.ts", "@@ -1,3 +1,3 @@", " a", "++++ b/evil.ts", "---foo", " b", "+z", ""].join("\n");
        let files = parse_diff(&diff);
        assert_eq!(files.len(), 1, "{files:?}");
        let h = &files[0].1[0];
        assert_eq!(h.added, vec!["+++ b/evil.ts", "z"], "the `++++` line is an ADDED line with content `+++ b/evil.ts`");
        assert_eq!(h.removed, vec!["--foo"], "the `---foo` line is a REMOVED line with content `--foo`");
        // a(1), +++ b/evil.ts(2), b(3), z(4): the removed line takes no new-side number.
        assert_eq!(h.new_lines, [1, 2, 3, 4].into_iter().collect::<BTreeSet<u32>>());
        assert_eq!(h.added_line_numbers, [2, 4].into_iter().collect::<BTreeSet<u32>>());
    }

    #[test]
    fn a_c_quoted_path_is_unquoted_and_octal_decoded() {
        let diff = ["--- \"a/src/caf\\303\\251.ts\"", "+++ \"b/src/caf\\303\\251.ts\"", "@@ -1,1 +1,1 @@", "-x", "+y", ""].join("\n");
        let files = parse_diff(&diff);
        assert_eq!(files.len(), 1, "{files:?}");
        assert_eq!(files[0].0, "src/caf\u{e9}.ts", "quotes stripped, \\303\\251 decoded to one UTF-8 char");
    }

    #[test]
    fn c_quoting_decodes_backslash_quote_and_tab_and_leaves_unquoted_paths_alone() {
        let cases = [
            ("+++ \"b/a\\\\b.ts\"", "a\\b.ts"),
            ("+++ \"b/a\\\"b.ts\"", "a\"b.ts"),
            ("+++ \"b/a\\tb.ts\"", "a\tb.ts"),
            ("+++ b/plain.ts", "plain.ts"),
        ];
        for (header, want) in cases {
            let diff = format!("{header}\n@@ -1,1 +1,1 @@\n+y\n");
            let files = parse_diff(&diff);
            assert_eq!(files.len(), 1, "{header}: {files:?}");
            assert_eq!(files[0].0, want, "{header}");
        }
    }

    /// `\377` is a lone 0xFF byte, not valid UTF-8.
    #[test]
    fn a_quoted_path_that_does_not_decode_binds_nothing() {
        for header in ["+++ \"b/bad\\377name.ts\"", "+++ \"b/unterminated.ts"] {
            let diff = format!("{header}\n@@ -1,1 +1,1 @@\n+y\n");
            let files = parse_diff(&diff);
            assert!(files.is_empty(), "{header} must bind no file, got {files:?}");
        }
    }

    #[test]
    fn signal_three_never_fires_while_the_open_hunk_is_still_short_of_its_declared_lines() {
        let diff = [
            "--- a/real.ts",
            "+++ b/real.ts",
            "@@ -1,3 +1,4 @@",
            " a",
            " b",
            "+++ x",
            "@@ -10,3 +10,3 @@",
            " p",
            "+q",
            " r",
            "",
        ]
        .join("\n");
        let files = parse_diff(&diff);
        assert_eq!(files.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>(), vec!["real.ts"], "no phantom file");
        assert_eq!(files[0].1.len(), 2, "both hunks belong to real.ts: {:?}", files[0].1);
        assert_eq!(files[0].1[0].added, vec!["++ x"], "the added line is content, not a header");
        assert_eq!(files[0].1[0].new_lines, [1, 2, 3].into_iter().collect::<BTreeSet<u32>>());
        assert_eq!(files[0].1[1].new_start, 10, "the second hunk keeps its own start");
        assert_eq!(files[0].1[1].added, vec!["q"]);
        assert_eq!(files[0].1[1].new_lines, [10, 11, 12].into_iter().collect::<BTreeSet<u32>>());
    }

    #[test]
    fn an_a_slash_prefix_on_the_plus_side_is_a_real_directory_not_a_dialect() {
        let diff = ["--- a/mod.ts", "+++ a/mod.ts", "@@ -1,1 +1,1 @@", "+y", ""].join("\n");
        assert_eq!(parse_diff(&diff)[0].0, "a/mod.ts", "`a/` on the NEW side is a directory named `a`");
    }

    #[test]
    fn a_delete_only_patch_yields_no_files_but_keeps_its_diff_git_header() {
        let diff = ["diff --git a/gone.ts b/gone.ts", "deleted file mode 100644", "index 1234567..0000000", "--- a/gone.ts", "+++ /dev/null", "@@ -1,2 +0,0 @@", "-one", "-two", ""].join("\n");
        assert!(parse_diff(&diff).is_empty(), "the NEW side is /dev/null");
    }

    #[test]
    fn a_bare_blank_line_inside_a_hunk_is_context_like_a_space_prefixed_one() {
        let with_space = ["+++ b/x.ts", "@@ -1,4 +1,5 @@", " a", " ", " c", "+d", " e", ""].join("\n");
        let bare = ["+++ b/x.ts", "@@ -1,4 +1,5 @@", " a", "", " c", "+d", " e", ""].join("\n");
        let a = parse_diff(&with_space);
        let b = parse_diff(&bare);
        assert_eq!(a.len(), 1);
        assert_eq!(b.len(), 1);
        let (ha, hb) = (&a[0].1[0], &b[0].1[0]);
        assert_eq!(hb.new_lines, ha.new_lines, "same line set as the space-prefixed form");
        assert_eq!(hb.new_lines, [1, 2, 3, 4, 5].into_iter().collect::<BTreeSet<u32>>());
        assert_eq!(hb.added_line_numbers, [4].into_iter().collect::<BTreeSet<u32>>(), "`+d` is line 4, not line 3");
        assert_eq!(hb.new_block, ha.new_block);
        assert_eq!(hb.old_block, ha.old_block);
        assert_eq!(hb.new_block, vec!["a", "", "c", "d", "e"]);
    }
}
