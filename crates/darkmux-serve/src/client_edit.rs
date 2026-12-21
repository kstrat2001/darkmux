//! Where a hand edit's selected rendered words sit in a source file; whitespace runs and HTML entities fold. Why: #3533.
//! Text split by inline markup is not found, and the app falls back to a Coder run.

const ENTITIES: &[(&str, char)] = &[
    ("&amp;", '&'),
    ("&lt;", '<'),
    ("&gt;", '>'),
    ("&quot;", '"'),
    ("&#39;", '\''),
    ("&apos;", '\''),
    ("&nbsp;", ' '),
    ("&#123;", '{'),
    ("&#125;", '}'),
];

/// Types whose source a page shows decoded, where `&`, `<`, `>`, `{` or `}` typed as text would read as markup.
const MARKUP: &[&str] = &["html", "htm", "vue", "svelte", "astro", "jsx", "tsx", "mdx", "md", "markdown"];

/// In a markup file, markup characters become entities every [`MARKUP`] type decodes; quotes stay as typed.
pub fn as_source(file: &str, new: &str) -> String {
    let ext = file.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    if !MARKUP.contains(&ext.as_str()) {
        return new.to_string();
    }
    let mut out = String::with_capacity(new.len());
    for c in new.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '{' => out.push_str("&#123;"),
            '}' => out.push_str("&#125;"),
            c => out.push(c),
        }
    }
    out
}

/// Whitespace runs (no-break spaces included) as one space, trimmed.
pub fn normalize(text: &str) -> String {
    text.split(|c: char| c.is_whitespace() || c == '\u{a0}')
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// One pass over the source's chars, so it always ends: an entity's chars are never read again.
fn rendered(source: &str) -> Vec<(char, usize, usize)> {
    let mut out = Vec::new();
    let mut skip_to = 0;
    for (i, c) in source.char_indices() {
        if i < skip_to {
            continue;
        }
        let rest = &source[i..];
        let (shown, len) = match ENTITIES.iter().find(|(e, _)| rest.starts_with(e)) {
            Some((ent, ch)) => (*ch, ent.len()),
            None => (c, c.len_utf8()),
        };
        skip_to = i + len;
        push_shown(&mut out, shown, i, skip_to);
    }
    out
}

/// Whitespace (a no-break space too) joins the run directly before it.
fn push_shown(out: &mut Vec<(char, usize, usize)>, c: char, start: usize, end: usize) {
    if !(c.is_whitespace() || c == '\u{a0}') {
        out.push((c, start, end));
        return;
    }
    match out.last_mut() {
        Some((' ', _, run_end)) if *run_end == start => *run_end = end,
        _ => out.push((' ', start, end)),
    }
}

/// Whole words only ("more" is not in "furthermore"), without overlap; each place is looked at once.
pub fn find(source: &str, wanted: &str, limit: usize) -> Vec<(usize, usize)> {
    find_where(source, wanted, limit, &whole_words)
}

/// `used` vetoes a match by its source span: [`crate::client_image_ref::find_reference`] asks if a site uses a URL there.
pub(crate) fn spans_of(source: &str, wanted: &str, limit: usize, used: impl Fn(usize, usize) -> bool) -> Vec<(usize, usize)> {
    find_where(source, wanted, limit, &|page: &[Shown], _: &[char], at: usize, end: usize| used(page[at].1, page[end - 1].2))
}

type Shown = (char, usize, usize);

/// Whether a match at `at..end` of the page stands on its own.
type Whole<'a> = dyn Fn(&[Shown], &[char], usize, usize) -> bool + 'a;

fn find_where(
    source: &str,
    wanted: &str,
    limit: usize,
    whole: &Whole,
) -> Vec<(usize, usize)> {
    let want: Vec<char> = wanted.chars().collect();
    let page = rendered(source);
    let mut found = Vec::new();
    if want.is_empty() || want.len() > page.len() {
        return found;
    }
    // Where the next match may start: matches never overlap.
    let mut free = 0;
    for at in 0..=page.len() - want.len() {
        if found.len() >= limit {
            break;
        }
        let end = at + want.len();
        if at >= free && page[at..end].iter().map(|(c, _, _)| *c).eq(want.iter().copied()) && whole(&page, &want, at, end) {
            found.push((page[at].1, page[end - 1].2));
            free = end;
        }
    }
    found
}

/// A letter or digit on either side cuts it.
fn whole_words(page: &[Shown], want: &[char], at: usize, end: usize) -> bool {
    let alnum = |i: Option<usize>| i.and_then(|i| page.get(i)).is_some_and(|(c, _, _)| c.is_alphanumeric());
    let cut_word = (want[0].is_alphanumeric() && alnum(at.checked_sub(1)))
        || (want[want.len() - 1].is_alphanumeric() && alnum(Some(end)));
    !cut_word
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(source: &str, wanted: &str) -> Option<String> {
        let hits = find(source, &normalize(wanted), 2);
        (hits.len() == 1).then(|| source[hits[0].0..hits[0].1].to_string())
    }

    #[test]
    fn a_hand_edits_words_end_at_a_slash_or_a_dot() {
        assert_eq!(one("<p>tea/coffee</p>", "coffee").as_deref(), Some("coffee"));
        assert_eq!(one("<p>See hero.jpg.</p>", "hero.jpg").as_deref(), Some("hero.jpg"));
    }

    #[test]
    fn plain_text_matches_itself() {
        assert_eq!(
            one("<h1>Welcome home</h1>", "Welcome home").as_deref(),
            Some("Welcome home")
        );
    }

    #[test]
    fn a_wrapped_and_indented_line_reads_as_one_space() {
        let src = "<p>\n      Build something\n      people love.\n    </p>";
        assert_eq!(
            one(src, "Build something people love.").as_deref(),
            Some("Build something\n      people love.")
        );
    }

    #[test]
    fn entities_in_the_source_match_the_characters_the_page_shows() {
        assert_eq!(
            one("<p>Tea &amp; cake</p>", "Tea & cake").as_deref(),
            Some("Tea &amp; cake")
        );
        assert_eq!(
            one("<p>Hi&nbsp;there</p>", "Hi\u{a0}there").as_deref(),
            Some("Hi&nbsp;there")
        );
    }

    #[test]
    fn selection_whitespace_is_trimmed_and_collapsed() {
        assert_eq!(normalize("  Hello \n\t world  "), "Hello world");
        assert_eq!(normalize(" \n "), "");
    }

    #[test]
    fn every_occurrence_is_counted_up_to_the_limit() {
        let src = "Learn more. Learn more. Learn more.";
        assert_eq!(find(src, "Learn more", 2).len(), 2);
        assert_eq!(find(src, "Learn more", 10).len(), 3);
    }

    #[test]
    fn a_word_inside_a_longer_word_is_not_a_match() {
        assert_eq!(
            one("Furthermore, read more", "more").as_deref(),
            Some("more")
        );
    }

    #[test]
    fn text_split_by_markup_is_not_found() {
        assert_eq!(one("It is **really** good", "It is really good"), None);
    }

    #[test]
    fn typed_text_is_written_as_text_in_markup_files_only() {
        let typed = "Tea <b>&</b> {cake} \"it's\"";
        let escaped = "Tea &lt;b&gt;&amp;&lt;/b&gt; &#123;cake&#125; \"it's\"";
        for file in ["a.html", "b/c.HTM", "x.vue", "x.svelte", "x.astro", "App.jsx", "App.tsx", "p.mdx", "README.md", "n.markdown"] {
            assert_eq!(as_source(file, typed), escaped, "{file}");
        }
        for file in ["a.txt", "app.js", "app.ts", "s.css", "d.json", "Makefile", "html"] {
            assert_eq!(as_source(file, typed), typed, "{file}");
        }
    }

    #[test]
    fn escaped_text_is_found_by_what_the_page_shows() {
        let src = format!("<p>{}</p>", as_source("a.html", "{a} & <b>"));
        assert_eq!(one(&src, "{a} & <b>").as_deref(), Some("&#123;a&#125; &amp; &lt;b&gt;"));
    }

    #[test]
    fn edge_inputs_end_with_what_they_hold() {
        assert!(find("", "a", 2).is_empty());
        assert!(find("ab", "abc", 2).is_empty());
        assert!(find("a a a", "a", 0).is_empty());
        assert_eq!(find("a a a", "a", 9).len(), 3);
        assert_eq!(find("x &amp;", "&", 2), vec![(2, 7)]);
        // A no-break space entity and the spaces after it are one run.
        assert_eq!(one("Hi&nbsp;\n there", "Hi there").as_deref(), Some("Hi&nbsp;\n there"));
    }

    #[test]
    fn non_ascii_text_matches_on_char_boundaries() {
        assert_eq!(
            one("<p>Café — open</p>", "Café — open").as_deref(),
            Some("Café — open")
        );
    }
}
