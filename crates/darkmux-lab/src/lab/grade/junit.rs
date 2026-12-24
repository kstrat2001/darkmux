//! Reads JUnit XML, the one report format, so a fixture's runner needs no code here. Comments and CDATA are
//! dropped first, so a test's own output never adds a testcase. Why: #3353, #3354.

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Counts {
    pub tests: u64,
    pub failed: u64,
    pub skipped: u64,
    /// Skipped tests that also reported a failure, as Node's failing `todo` does. Why: #3994.
    pub excused: u64,
    pub passing: Vec<String>,
}

impl Counts {
    pub fn passed(&self) -> u64 {
        self.tests - self.failed - self.skipped
    }
}

/// `None` when it is not a JUnit report.
pub(crate) fn parse(xml: &str) -> Option<Counts> {
    let xml = strip_unparsed(xml);
    if !(has_tag(&xml, "testsuites") || has_tag(&xml, "testsuite")) {
        return None;
    }
    let mut counts = Counts::default();
    let mut rest = xml.as_str();
    while let Some(start) = find_tag(rest, "testcase") {
        let after = &rest[start..];
        let end = tag_end(after)?;
        let tag = &after[..end];
        counts.tests += 1;
        let self_closing = tag.trim_end_matches('>').trim_end().ends_with('/');
        let (failed, skipped, next) = if self_closing {
            (false, false, end)
        } else {
            let body_end = after.find("</testcase>")?;
            let body = &after[end..body_end];
            (
                has_tag(body, "failure") || has_tag(body, "error"),
                has_tag(body, "skipped"),
                body_end,
            )
        };
        // Skipped wins: Node reports a failing `todo` as both, and does not count the failure. Why: #3994.
        if skipped {
            counts.skipped += 1;
            counts.excused += u64::from(failed);
        } else if failed {
            counts.failed += 1;
        } else {
            counts
                .passing
                .push(attribute(tag, "name").unwrap_or_default());
        }
        rest = &after[next..];
    }
    Some(counts)
}

fn attribute(tag: &str, name: &str) -> Option<String> {
    let mut from = 0;
    while let Some(i) = tag[from..].find(name) {
        let at = from + i;
        let before = tag[..at].chars().last();
        let rest = tag[at + name.len()..].trim_start();
        if before.is_some_and(char::is_whitespace) {
            if let Some(rest) = rest.strip_prefix('=') {
                let rest = rest.trim_start();
                let quote = rest.chars().next()?;
                if quote == '"' || quote == '\'' {
                    let value = &rest[1..];
                    return value.find(quote).map(|e| value[..e].to_string());
                }
            }
        }
        from = at + name.len();
    }
    None
}

/// One left-to-right pass, so a `<!--` inside CDATA is just text; an unclosed section runs to the end.
fn strip_unparsed(text: &str) -> String {
    const SPANS: [(&str, &str); 2] = [("<!--", "-->"), ("<![CDATA[", "]]>")];
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let next = SPANS
            .iter()
            .filter_map(|(open, close)| rest.find(open).map(|i| (i, *open, *close)))
            .min_by_key(|(i, _, _)| *i);
        let Some((i, open, close)) = next else {
            out.push_str(rest);
            return out;
        };
        out.push_str(&rest[..i]);
        match rest[i + open.len()..].find(close) {
            Some(j) => rest = &rest[i + open.len() + j + close.len()..],
            None => return out,
        }
    }
}

/// `<testcases` is not `<testcase`.
fn find_tag(text: &str, name: &str) -> Option<usize> {
    let needle = format!("<{name}");
    let mut from = 0;
    while let Some(i) = text[from..].find(&needle) {
        let at = from + i;
        match text[at + needle.len()..].chars().next() {
            Some(c) if c.is_whitespace() || c == '/' || c == '>' => return Some(at),
            None => return None,
            _ => from = at + needle.len(),
        }
    }
    None
}

fn has_tag(text: &str, name: &str) -> bool {
    find_tag(text, name).is_some()
}

/// Skips any `>` inside a quoted attribute value.
fn tag_end(text: &str) -> Option<usize> {
    let mut quote = None;
    for (i, c) in text.char_indices() {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            (None, '>') => return Some(i + 1),
            _ => {}
        }
    }
    None
}
