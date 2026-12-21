//! (#1352 Tier 2, #2310) Prefilter hits over a source, window each hit, pack windows into sizing-bounded units.
//! The caller owns enumerating files and compiling the prefilter; this module owns merging, packing and the span cap.

use anyhow::Result;
use std::rc::Rc;

/// One file a [`SiteSource`] is willing to consider, plus the 1-indexed
/// line numbers within it worth testing as prefilter candidates.
pub struct SiteSourceFile {
    pub file: String,
    /// `Rc<String>`, the type the per-file read cache holds, so rule passes share the bytes (`Rc<str>` would reallocate). Why: #3914.
    pub content: Rc<String>,
    /// 1-indexed lines to test, sorted ascending; a file with none is absent from [`SiteSource::files`], not empty.
    pub candidates: Vec<usize>,
}

/// Where [`plan_site_units`] gets its files and candidate lines; the impls are `darkmux-lab`'s (`crawl::plan`).
pub trait SiteSource {
    /// `&mut self`: a source reads through a cache it owns and records read failures as it goes.
    fn files(&mut self) -> Result<Vec<SiteSourceFile>>;
}

/// One packed unit's sites, before the caller assigns an id (ids interleave across rules and sources).
pub struct PlannedUnit {
    pub sites: Vec<PlannedSite>,
    pub est_tokens: usize,
}

/// Mirrors `crawl::plan::Site`'s fields; this crate cannot depend on that type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedSite {
    pub file: String,
    pub line: usize,
    pub start: usize,
    pub end: usize,
    pub hits: Vec<usize>,
}

pub struct SiteUnitParams {
    /// Lines of context on each side of a hit — `Rule::window_or_default()`.
    pub window: usize,
    pub max_sites_per_unit: usize,
    pub max_est_tokens_per_unit: usize,
    /// Cap a merged span at this many lines; `None` (the tree walk) never splits. A diff hunk is one contiguous run of
    /// hits, so without a cap it would be one unbounded site (#2310).
    pub max_span_lines: Option<usize>,
}

/// Rules over a source, to windows, to units: `is_hit` is the caller's compiled prefilter and `est_tokens` its token
/// heuristic. Whether to call at all for an empty prefilter is the caller's decision.
pub fn plan_site_units(
    source: &mut dyn SiteSource,
    is_hit: &dyn Fn(&str) -> bool,
    params: &SiteUnitParams,
    est_tokens: &dyn Fn(&str) -> usize,
) -> Result<Vec<PlannedUnit>> {
    let mut batch: Vec<(PlannedSite, usize)> = Vec::new();
    for f in source.files()? {
        let lines: Vec<&str> = f.content.lines().collect();
        let total = lines.len();
        let mut hits: Vec<usize> = Vec::new();
        for &ln in &f.candidates {
            if ln == 0 || ln > total {
                continue; // a candidate line outside the file's own range is never a hit
            }
            if is_hit(lines[ln - 1]) {
                hits.push(ln);
            }
        }
        if hits.is_empty() {
            continue;
        }
        for (s, e, first, hit_list) in merge_windows(&hits, params.window, total) {
            for (cs, ce, cfirst, chits) in split_span(s, e, first, &hit_list, params.max_span_lines) {
                let tokens = est_tokens(&window_text(&lines, cs, ce));
                batch.push((
                    PlannedSite { file: f.file.clone(), line: cfirst, start: cs, end: ce, hits: chits },
                    tokens,
                ));
            }
        }
    }

    let mut out = Vec::new();
    let mut cur_sites: Vec<PlannedSite> = Vec::new();
    let mut cur_tokens = 0usize;
    for (site, tok) in batch {
        let would_exceed_count = cur_sites.len() + 1 > params.max_sites_per_unit;
        let would_exceed_tokens = !cur_sites.is_empty() && cur_tokens + tok > params.max_est_tokens_per_unit;
        if !cur_sites.is_empty() && (would_exceed_count || would_exceed_tokens) {
            out.push(PlannedUnit { sites: std::mem::take(&mut cur_sites), est_tokens: cur_tokens });
            cur_tokens = 0;
        }
        cur_sites.push(site);
        cur_tokens += tok;
    }
    if !cur_sites.is_empty() {
        out.push(PlannedUnit { sites: cur_sites, est_tokens: cur_tokens });
    }
    Ok(out)
}

/// Merge sorted 1-indexed hits into `(start, end, first_hit, every_hit)` spans with `window` lines of context, clamped.
/// `crawl::plan` keeps its own copy for edge-kind rules (#2310).
fn merge_windows(hits: &[usize], window: usize, total_lines: usize) -> Vec<(usize, usize, usize, Vec<usize>)> {
    let clamp_end = total_lines.max(1);
    let mut spans: Vec<(usize, usize, usize, Vec<usize>)> = Vec::new();
    for &h in hits {
        let s = h.saturating_sub(window).max(1);
        let e = (h + window).min(clamp_end);
        match spans.last_mut() {
            Some(last) if s <= last.1 + 1 => {
                last.1 = last.1.max(e);
                last.3.push(h);
            }
            _ => spans.push((s, e, h, vec![h])),
        }
    }
    spans
}

/// Split a merged span into chunks of at most `cap` lines (#2310); a chunk with no hit is dropped.
fn split_span(
    start: usize,
    end: usize,
    first: usize,
    hits: &[usize],
    cap: Option<usize>,
) -> Vec<(usize, usize, usize, Vec<usize>)> {
    let Some(cap) = cap.filter(|c| *c > 0 && end - start + 1 > *c) else {
        return vec![(start, end, first, hits.to_vec())];
    };
    let mut out = Vec::new();
    let mut s = start;
    while s <= end {
        let e = (s + cap - 1).min(end);
        let chunk_hits: Vec<usize> = hits.iter().copied().filter(|h| *h >= s && *h <= e).collect();
        if let Some(&chunk_first) = chunk_hits.first() {
            out.push((s, e, chunk_first, chunk_hits));
        }
        s = e + 1;
    }
    out
}

fn window_text(lines: &[&str], start: usize, end: usize) -> String {
    lines[start.saturating_sub(1)..end.min(lines.len())].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FixedSource(Vec<SiteSourceFile>);
    impl SiteSource for FixedSource {
        fn files(&mut self) -> Result<Vec<SiteSourceFile>> {
            Ok(self.0.iter().map(|f| SiteSourceFile {
                file: f.file.clone(),
                content: f.content.clone(),
                candidates: f.candidates.clone(),
            }).collect())
        }
    }

    fn params(window: usize, max_sites: usize, max_tokens: usize, max_span_lines: Option<usize>) -> SiteUnitParams {
        SiteUnitParams { window, max_sites_per_unit: max_sites, max_est_tokens_per_unit: max_tokens, max_span_lines }
    }

    fn chars_est(s: &str) -> usize {
        s.chars().count().div_ceil(4)
    }

    #[test]
    fn a_hit_line_becomes_one_windowed_site() {
        let content: Rc<String> = Rc::new("a\nb\nHIT\nc\nd\n".to_string());
        let mut source = FixedSource(vec![SiteSourceFile { file: "f.ts".into(), content, candidates: (1..=5).collect() }]);
        let out = plan_site_units(&mut source, &|l| l == "HIT", &params(1, 40, 16_000, None), &chars_est).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].sites.len(), 1);
        let site = &out[0].sites[0];
        assert_eq!((site.start, site.end, site.line, site.hits.clone()), (2, 4, 3, vec![3]));
    }

    #[test]
    fn no_hits_produces_no_units() {
        let content: Rc<String> = Rc::new("a\nb\nc\n".to_string());
        let mut source = FixedSource(vec![SiteSourceFile { file: "f.ts".into(), content, candidates: (1..=3).collect() }]);
        let out = plan_site_units(&mut source, &|_| false, &params(1, 40, 16_000, None), &chars_est).unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn a_span_wider_than_the_cap_splits_into_several_sites() {
        // (#2310) 10 contiguous hit lines, cap 4: three chunks (4, 4, 2), never one.
        let content: Rc<String> = Rc::new((1..=10).map(|n| format!("l{n}")).collect::<Vec<_>>().join("\n") + "\n");
        let candidates: Vec<usize> = (1..=10).collect();
        let mut source = FixedSource(vec![SiteSourceFile { file: "f.ts".into(), content, candidates }]);
        let out = plan_site_units(&mut source, &|_| true, &params(0, 40, 1_000_000, Some(4)), &chars_est).unwrap();
        let sites: Vec<&PlannedSite> = out.iter().flat_map(|u| u.sites.iter()).collect();
        assert_eq!(sites.len(), 3, "{sites:?}");
        assert_eq!((sites[0].start, sites[0].end), (1, 4));
        assert_eq!((sites[1].start, sites[1].end), (5, 8));
        assert_eq!((sites[2].start, sites[2].end), (9, 10));
        // no line is lost across the split, and none is duplicated
        let mut every_hit: Vec<usize> = sites.iter().flat_map(|s| s.hits.clone()).collect();
        every_hit.sort_unstable();
        assert_eq!(every_hit, (1..=10).collect::<Vec<_>>());
    }

    #[test]
    fn without_a_cap_a_wide_span_never_splits() {
        let content: Rc<String> = Rc::new((1..=10).map(|n| format!("l{n}")).collect::<Vec<_>>().join("\n") + "\n");
        let candidates: Vec<usize> = (1..=10).collect();
        let mut source = FixedSource(vec![SiteSourceFile { file: "f.ts".into(), content, candidates }]);
        let out = plan_site_units(&mut source, &|_| true, &params(0, 40, 1_000_000, None), &chars_est).unwrap();
        let sites: Vec<&PlannedSite> = out.iter().flat_map(|u| u.sites.iter()).collect();
        assert_eq!(sites.len(), 1, "no cap set: the whole run stays one span, {sites:?}");
        assert_eq!((sites[0].start, sites[0].end), (1, 10));
    }

    #[test]
    fn sizing_caps_split_units_the_same_way_collect_site_units_did() {
        let content: Rc<String> = Rc::new("a\nHIT1\nb\nHIT2\nc\nHIT3\n".to_string());
        let mut source = FixedSource(vec![SiteSourceFile { file: "f.ts".into(), content, candidates: (1..=6).collect() }]);
        // window 0 so each hit is its own 1-line span, cap of 1 site/unit
        // forces three separate units.
        let out = plan_site_units(&mut source, &|l| l.starts_with("HIT"), &params(0, 1, 1_000_000, None), &chars_est)
            .unwrap();
        assert_eq!(out.len(), 3, "{:?}", out.iter().map(|u| u.sites.len()).collect::<Vec<_>>());
    }
}
