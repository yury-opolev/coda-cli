//! Recognition of plain `http://` / `https://` URLs in transcript text.
//!
//! One policy, one function: [`find_urls`] runs over *sanitized logical text*
//! (a whole paragraph, table cell or source line) once per block render, never
//! per wrapped row or per draw. Matches become [`LinkTarget`]s in source byte
//! coordinates, and [`row_links`] places them on the cells of each wrapped row
//! through the row's source pieces, so every fragment of a URL that wraps
//! carries the same shared destination.

use std::ops::Range;
use std::sync::Arc;

use linkify::{LinkFinder, LinkKind};

use crate::line::{LinkSpan, Span};
use crate::text::{self, WrappedRow};
use crate::theme::Role;

/// Byte ranges of http/https URLs in `text`, in order, non-overlapping.
///
/// Boundary rules (trailing punctuation and quotes excluded, balanced brackets
/// kept, never crossing whitespace) are `linkify`'s; this only narrows its
/// matches to fully-qualified `http://` / `https://` URLs with something after
/// the `://`. Bare domains, emails and other schemes are never links.
///
/// `linkify` only stops at ASCII whitespace, so a match is additionally cut at
/// the first Unicode whitespace, invisible/bidi formatting character or
/// CJK/typographic terminator (see [`ends_url`]); the cut slice is re-matched
/// so the trailing-punctuation and bracket-balancing rules apply to it, and
/// scanning resumes at the cut so a URL after it is still found.
pub fn find_urls(text: &str) -> Vec<Range<usize>> {
    if !text.contains("://") {
        return Vec::new();
    }
    let mut finder = LinkFinder::new();
    finder.kinds(&[LinkKind::Url]);
    finder.url_must_have_scheme(true);

    let mut out = Vec::new();
    let mut pos = 0;
    while pos < text.len() {
        let Some(link) = finder.links(&text[pos..]).next() else { break };
        let start = pos + link.start();
        let candidate = link.as_str();
        let Some(cut) = candidate.find(ends_url) else {
            if is_http_url(candidate) {
                out.push(start..pos + link.end());
            }
            pos += link.end();
            continue;
        };
        let shortened = &candidate[..cut];
        if let Some(inner) = finder.links(shortened).next() {
            if inner.start() == 0 && is_http_url(inner.as_str()) {
                out.push(start..start + inner.end());
            }
        }
        // `cut > 0` (a match starts with its scheme), so this always advances.
        pos = start + cut.max(1);
        while !text.is_char_boundary(pos) {
            pos += 1;
        }
    }
    out
}

/// Characters a URL never runs past, beyond linkify's own ASCII rules:
/// Unicode whitespace, invisible/bidi formatting characters (which could hide
/// or reorder part of a destination) and CJK/fullwidth/typographic punctuation
/// that conventionally ends a URL in prose.
fn ends_url(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '\u{00AD}'
                | '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{2069}'
                | '\u{FEFF}'
                | '。' | '、' | '，' | '．' | '：' | '；' | '！' | '？'
                | '（' | '）' | '「' | '」' | '『' | '』' | '【' | '】'
                | '〈' | '〉' | '《' | '》' | '…' | '—'
        )
}

fn is_http_url(candidate: &str) -> bool {
    let has_prefix = |prefix: &str| {
        candidate.len() > prefix.len()
            && candidate.is_char_boundary(prefix.len())
            && candidate[..prefix.len()].eq_ignore_ascii_case(prefix)
    };
    has_prefix("http://") || has_prefix("https://")
}

/// A destination attached to a source byte range, with optional colour.
#[derive(Debug, Clone)]
pub struct LinkTarget {
    pub range: Range<usize>,
    pub url: Arc<str>,
    /// Colour for the linked run; `None` attaches only the clickable range.
    pub role: Option<Role>,
}

/// Bare URLs as targets (role = `role`), skipping any overlapping `explicit`;
/// result sorted, explicit included.
///
/// Explicit Markdown links win: a bare match overlapping one (for example
/// the display text of `[https://good.com](https://evil.com)`) is dropped, so
/// deceptive-link marking is never undercut by a second, honest-looking link.
pub fn merge_bare(text: &str, explicit: Vec<LinkTarget>, role: Option<Role>) -> Vec<LinkTarget> {
    let mut targets = explicit;
    let bare: Vec<LinkTarget> = find_urls(text)
        .into_iter()
        .filter(|range| {
            !targets
                .iter()
                .any(|t| t.range.start < range.end && range.start < t.range.end)
        })
        .map(|range| LinkTarget { url: Arc::from(&text[range.clone()]), range, role })
        .collect();
    if bare.is_empty() {
        return targets;
    }
    targets.extend(bare);
    targets.sort_by_key(|t| t.range.start);
    targets
}

/// Colour spans (targets with a role) and LinkSpans for one wrapped row,
/// shifted by `offset_cells`.
///
/// Every fragment clones the target's `Arc`, so a URL wrapped over many rows
/// is stored once.
pub fn row_links(
    row: &WrappedRow,
    targets: &[LinkTarget],
    offset_cells: usize,
) -> (Vec<Span>, Vec<LinkSpan>) {
    let mut spans = Vec::new();
    let mut links = Vec::new();
    let Some(consumed) = row.source_range() else {
        return (spans, links);
    };
    for target in targets {
        if target.range.end <= consumed.start || target.range.start >= consumed.end {
            continue;
        }
        let Some(cells) = row.cells_for(target.range.clone()) else {
            continue;
        };
        let (start, end) = (cells.start + offset_cells, cells.end + offset_cells);
        if let Some(role) = target.role {
            spans.push(Span::new(start, end, role));
        }
        links.push(LinkSpan::new(start, end, target.url.clone()));
    }
    (spans, links)
}

/// Sanitized single source line → preformatted rows with LinkSpans only (no
/// colour), so syntax and error colours stay as they are.
pub fn preformatted_rows(sanitized_line: &str, width: usize) -> Vec<(String, Vec<LinkSpan>)> {
    preformatted_rows_with_targets(sanitized_line, width).0
}

/// [`preformatted_rows`] plus the targets found on the line, for callers that
/// need to know where the line's last URL ended (streaming).
pub(crate) fn preformatted_rows_with_targets(
    sanitized_line: &str,
    width: usize,
) -> (Vec<(String, Vec<LinkSpan>)>, Vec<LinkTarget>) {
    let targets = merge_bare(sanitized_line, Vec::new(), None);
    if targets.is_empty() {
        let rows = text::wrap_preformatted(sanitized_line, width)
            .into_iter()
            .map(|row| (row, Vec::new()))
            .collect();
        return (rows, targets);
    }
    let rows = text::wrap_preformatted_mapped(sanitized_line, width)
        .into_iter()
        .map(|row| {
            let links = row_links(&row, &targets, 0).1;
            (row.text, links)
        })
        .collect();
    (rows, targets)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn urls(text: &str) -> Vec<&str> {
        find_urls(text).into_iter().map(|r| &text[r]).collect()
    }

    #[test]
    fn excludes_trailing_sentence_punctuation_and_quotes() {
        for tail in [".", ",", ";", ":", "!", "?", "\"", "'"] {
            let text = format!("see https://e.com/a{tail} next");
            assert_eq!(urls(&text), vec!["https://e.com/a"], "{text:?}");
        }
        assert_eq!(urls("\"https://e.com/q\""), vec!["https://e.com/q"]);
    }

    #[test]
    fn excludes_an_unbalanced_closing_parenthesis_but_keeps_a_balanced_one() {
        assert_eq!(urls("(see https://e.com/a)"), vec!["https://e.com/a"]);
        assert_eq!(
            urls("https://en.wikipedia.org/wiki/Rust_(programming_language)"),
            vec!["https://en.wikipedia.org/wiki/Rust_(programming_language)"]
        );
    }

    #[test]
    fn ignores_everything_but_fully_qualified_http_and_https() {
        for text in [
            "ftp://e.com/x",
            "mailto:me@e.com",
            "me@e.com",
            "www.e.com",
            "e.com/x",
            "javascript:alert(1)",
            "file:///c/x",
            "https://",
            "http:// e.com",
        ] {
            assert!(find_urls(text).is_empty(), "{text:?} -> {:?}", urls(text));
        }
    }

    #[test]
    fn accepts_an_uppercase_scheme() {
        assert_eq!(urls("go HTTPS://E.COM now"), vec!["HTTPS://E.COM"]);
        assert_eq!(urls("Http://e.com/x"), vec!["Http://e.com/x"]);
    }

    #[test]
    fn finds_several_urls_in_order_without_crossing_whitespace() {
        assert_eq!(
            urls("a https://a.com/x b http://b.com/y"),
            vec!["https://a.com/x", "http://b.com/y"]
        );
        let text = "https://e.com/a\nhttps://f.com";
        let ranges = find_urls(text);
        assert_eq!(urls(text), vec!["https://e.com/a", "https://f.com"]);
        assert!(ranges.iter().all(|r| !text[r.clone()].contains('\n')));
    }

    #[test]
    fn keeps_query_fragment_and_percent_escapes() {
        let url = "https://e.com/a%20b?q=1&r=two#frag";
        assert_eq!(urls(&format!("open {url}.")), vec![url]);
    }

    #[test]
    fn byte_ranges_land_on_char_boundaries_after_unicode_text() {
        let text = "日本語 🚀 https://e.com/パス x";
        let ranges = find_urls(text);
        assert_eq!(ranges.len(), 1);
        assert!(text.is_char_boundary(ranges[0].start) && text.is_char_boundary(ranges[0].end));
        assert_eq!(&text[ranges[0].clone()], "https://e.com/パス");
    }

    #[test]
    fn stops_at_unicode_whitespace_and_cjk_or_typographic_punctuation() {
        for text in [
            "見る\u{3000}https://e.com/q\u{3000}x",
            "https://e.com/q。次",
            "（https://e.com/q）",
            "「https://e.com/q」",
            "https://e.com/q\u{2003}x",
            "https://e.com/q\u{200A}x",
            "https://e.com/q\u{2028}x",
            "https://e.com/q…",
            "https://e.com/q—x",
            "『https://e.com/q』、【https://e.com/q】",
        ] {
            let found = urls(text);
            assert!(!found.is_empty(), "{text:?}");
            assert!(found.iter().all(|u| *u == "https://e.com/q"), "{text:?} -> {found:?}");
        }
    }

    #[test]
    fn a_url_after_a_cut_point_is_still_found() {
        assert_eq!(
            urls("https://a.com/x\u{3000}https://b.com/y。"),
            vec!["https://a.com/x", "https://b.com/y"]
        );
    }

    #[test]
    fn invisible_and_bidi_characters_end_a_url() {
        assert_eq!(urls("https://e.com/\u{200B}x"), vec!["https://e.com/"]);
        assert_eq!(urls("https://e.com/q\u{202E}gpj.exe"), vec!["https://e.com/q"]);
        for invisible in ['\u{200D}', '\u{2066}', '\u{2060}', '\u{FEFF}', '\u{00AD}'] {
            let text = format!("https://e.com/q{invisible}z");
            assert_eq!(urls(&text), vec!["https://e.com/q"], "{text:?}");
        }
    }

    #[test]
    fn re_applies_trailing_punctuation_rules_after_a_cut() {
        assert_eq!(urls("https://e.com/q.\u{3000}x"), vec!["https://e.com/q"]);
        assert_eq!(urls("(https://e.com/q)\u{3000}x"), vec!["https://e.com/q"]);
        assert!(find_urls("https://\u{200B}e.com").is_empty());
    }

    fn target(text: &str, needle: &str, url: &str, role: Role) -> LinkTarget {
        let start = text.find(needle).unwrap();
        LinkTarget { range: start..start + needle.len(), url: url.into(), role: Some(role) }
    }

    #[test]
    fn merge_drops_bare_urls_overlapping_an_explicit_link() {
        let text = "https://good.com and https://b.com/x";
        let explicit = vec![target(text, "https://good.com", "https://evil.com", Role::LinkDeceptive)];
        let merged = merge_bare(text, explicit, Some(Role::Link));
        let found: Vec<_> = merged
            .iter()
            .map(|t| (&text[t.range.clone()], &*t.url, t.role))
            .collect();
        assert_eq!(
            found,
            vec![
                ("https://good.com", "https://evil.com", Some(Role::LinkDeceptive)),
                ("https://b.com/x", "https://b.com/x", Some(Role::Link)),
            ]
        );
    }

    #[test]
    fn merge_sorts_explicit_and_bare_targets_by_position() {
        let text = "https://a.com/x then docs";
        let explicit = vec![target(text, "docs", "./docs", Role::Link)];
        let merged = merge_bare(text, explicit, None);
        let starts: Vec<_> = merged.iter().map(|t| t.range.start).collect();
        assert_eq!(starts, vec![0, text.find("docs").unwrap()]);
        assert_eq!(merged[0].role, None);
    }

    #[test]
    fn row_links_place_every_fragment_on_cells_sharing_one_destination() {
        let text = "go https://example.com/a/long/path ok";
        let targets = merge_bare(text, Vec::new(), Some(Role::Link));
        let rows = text::wrap_mapped(text, 10);
        let mut covered = String::new();
        for row in &rows {
            let (spans, links) = row_links(row, &targets, 2);
            assert_eq!(spans.len(), links.len());
            for (span, link) in spans.iter().zip(&links) {
                assert_eq!((span.start, span.end, span.role), (link.start, link.end, Role::Link));
                assert!(Arc::ptr_eq(&link.url, &targets[0].url));
                covered.push_str(&row.text[link.start - 2..link.end - 2]);
            }
        }
        assert_eq!(covered, "https://example.com/a/long/path");
    }

    #[test]
    fn row_links_without_a_role_emit_no_colour() {
        let text = "x https://e.com";
        let targets = merge_bare(text, Vec::new(), None);
        let rows = text::wrap_mapped(text, 80);
        let (spans, links) = row_links(&rows[0], &targets, 0);
        assert!(spans.is_empty());
        assert_eq!(links, vec![LinkSpan::new(2, 15, "https://e.com")]);
    }

    #[test]
    fn preformatted_rows_link_every_fragment_in_cells() {
        let line = "日本 let u = \"https://e.com/q?a=1\";";
        let rows = preformatted_rows(line, 12);
        let texts: Vec<_> = rows.iter().map(|(t, _)| t.clone()).collect();
        assert_eq!(texts, text::wrap_preformatted(line, 12));
        let mut covered = String::new();
        let mut first: Option<Arc<str>> = None;
        for (row, links) in &rows {
            for link in links {
                assert_eq!(&*link.url, "https://e.com/q?a=1");
                let shared = first.get_or_insert_with(|| link.url.clone());
                assert!(Arc::ptr_eq(shared, &link.url));
                // Cells → chars: everything on these rows after the CJK is one cell per char.
                let mut cell = 0;
                for ch in row.chars() {
                    let w = text::width(&ch.to_string());
                    if cell >= link.start && cell < link.end {
                        covered.push(ch);
                    }
                    cell += w;
                }
            }
        }
        assert_eq!(covered, "https://e.com/q?a=1");
    }
}
