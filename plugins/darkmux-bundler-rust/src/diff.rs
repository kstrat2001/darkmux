//! Splits a unified diff into per-file hunks. A copy of darkmux-lab's parser: this plugin uses no darkmux crate,
//! as a third-party one could not. Why: #1319.

use std::collections::BTreeSet;

#[derive(Debug, Clone, Default)]
pub struct Hunk {
    /// 1-indexed, from the header's `+c`.
    pub new_start: u32,
    /// Added and unchanged context lines: a context line locates a changed function just as well.
    pub new_lines: BTreeSet<u32>,
    /// Removed and context lines, in order.
    pub old_block: Vec<String>,
    /// Added and context lines, in order.
    pub new_block: Vec<String>,
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

/// In first-appearance order.
pub fn parse_diff(diff_text: &str) -> Vec<(String, Vec<Hunk>)> {
    let mut files: Vec<(String, Vec<Hunk>)> = Vec::new();
    let mut path: Option<String> = None;
    let mut cur: Option<Hunk> = None;
    let mut new_ln: u32 = 0;

    fn flush(files: &mut Vec<(String, Vec<Hunk>)>, path: &Option<String>, cur: &mut Option<Hunk>) {
        if let (Some(h), Some(p)) = (cur.take(), path) {
            match files.iter_mut().find(|(fp, _)| fp == p) {
                Some(entry) => entry.1.push(h),
                None => files.push((p.clone(), vec![h])),
            }
        }
    }

    for ln in diff_text.lines() {
        if let Some(rest) = ln.strip_prefix("+++ b/") {
            flush(&mut files, &path, &mut cur);
            path = if rest == "/dev/null" {
                None
            } else {
                Some(rest.to_string())
            };
            cur = None;
            continue;
        }
        if let Some(start) = parse_hunk_header(ln) {
            flush(&mut files, &path, &mut cur);
            cur = Some(Hunk {
                new_start: start,
                ..Default::default()
            });
            new_ln = start;
            continue;
        }
        if cur.is_none() || path.is_none() {
            continue;
        }
        if ln.starts_with('+') && !ln.starts_with("+++") {
            let content = &ln[1..];
            let h = cur.as_mut().unwrap();
            h.added.push(content.to_string());
            h.new_block.push(content.to_string());
            h.new_lines.insert(new_ln);
            new_ln += 1;
        } else if ln.starts_with('-') && !ln.starts_with("---") {
            let content = &ln[1..];
            let h = cur.as_mut().unwrap();
            h.removed.push(content.to_string());
            h.old_block.push(content.to_string());
        } else if let Some(content) = ln.strip_prefix(' ') {
            let h = cur.as_mut().unwrap();
            h.old_block.push(content.to_string());
            h.new_block.push(content.to_string());
            h.new_lines.insert(new_ln);
            new_ln += 1;
        }
    }
    flush(&mut files, &path, &mut cur);
    files
}

/// The `c` of `@@ -a[,b] +c[,d] @@`, or `None` when `ln` is no hunk header.
fn parse_hunk_header(ln: &str) -> Option<u32> {
    let rest = ln.strip_prefix("@@ -")?;
    let space = rest.find(' ')?;
    let after_minus = &rest[space + 1..];
    let plus_digits = after_minus.strip_prefix('+')?;
    let end = plus_digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(plus_digits.len());
    if end == 0 {
        return None;
    }
    let tail = &plus_digits[end..];
    if !(tail.starts_with(',') || tail.starts_with(' ')) {
        return None;
    }
    plus_digits[..end].parse::<u32>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_single_file_single_hunk() {
        let diff = [
            "diff --git a/x.rs b/x.rs",
            "--- a/x.rs",
            "+++ b/x.rs",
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
        assert_eq!(path, "x.rs");
        assert_eq!(hunks.len(), 1);
        let h = &hunks[0];
        assert_eq!(h.new_start, 1);
        assert_eq!(h.added, vec!["new line", "added line"]);
        assert_eq!(h.removed, vec!["old line"]);
        assert_eq!(h.new_lines, [1, 2, 3, 4].into_iter().collect::<BTreeSet<u32>>());
    }

    #[test]
    fn dev_null_target_drops_file() {
        let diff = "+++ /dev/null\n@@ -1,2 +0,0 @@\n-gone\n-gone2\n";
        let files = parse_diff(diff);
        assert!(files.is_empty());
    }

    #[test]
    fn multiple_hunks_same_file_collect_under_one_entry() {
        let diff = ["+++ b/a.rs", "@@ -1,1 +1,1 @@", "+x", "+++ b/a.rs", "@@ -10,1 +10,1 @@", "+y"].join("\n");
        let files = parse_diff(&diff);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].1.len(), 2);
    }
}
