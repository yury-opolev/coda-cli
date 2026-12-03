//! Lays out a browser's detail view at the width it is given.
//!
//! Detail text comes in three shapes. `label      value` fields wrap their
//! value under itself. Model-written prose (task instructions, reports, skill
//! descriptions) arrives hard-wrapped at whatever column the model chose, so it
//! is reflowed at word boundaries — but only where the source was evidently
//! broken by a wrapper; lists, headings, code and tables keep their lines.
//! Preformatted text (command output, logs) is never joined, only hard-wrapped.

use coda_render::text;
use unicode_segmentation::UnicodeSegmentation;

/// How one detail line is laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DetailFormat {
    /// A `label      value` row, or plain text wrapped on its own.
    #[default]
    Field,
    /// Model-written text, reflowed with its neighbouring prose lines.
    Prose,
    /// Output or code: never joined, hard-wrapped.
    Preformatted,
}

/// Lays detail lines out at `width` cells; every row is at most `width` cells.
/// `formats[i]` describes `lines[i]`; a missing entry means Field.
pub fn layout(lines: &[String], formats: &[DetailFormat], width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    let mut pending: Vec<String> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let format = formats.get(i).copied().unwrap_or_default();
        for sub in text::sanitize(line).split('\n') {
            if format == DetailFormat::Prose {
                pending.push(sub.to_string());
                continue;
            }
            if !pending.is_empty() {
                out.extend(prose(&std::mem::take(&mut pending), width));
            }
            match format {
                DetailFormat::Preformatted => out.extend(hard_wrap(sub, width)),
                _ => out.extend(field(sub, width)),
            }
        }
    }
    if !pending.is_empty() {
        out.extend(prose(&pending, width));
    }
    out
}

/// Byte length of the run of leading spaces.
fn leading(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

/// Greedy word wrap with `prefix` on the first row and `indent` spaces on the
/// rest. Runs of spaces inside a row are kept so aligned values stay aligned.
fn hang(prefix: &str, body: &str, indent: usize, width: usize) -> Vec<String> {
    if prefix.is_empty() && body.is_empty() {
        return vec![String::new()];
    }
    let prefix_width = text::width(prefix);
    let widest = body.graphemes(true).map(text::grapheme_width).max().unwrap_or(0);
    let hanging = prefix_width.max(indent);
    // When the indent leaves no room for the widest grapheme, drop it rather
    // than overflow. Only a grapheme wider than the whole width can still
    // overflow, alone on its row.
    if hanging > 0 && (hanging >= width || hanging + widest > width) {
        return hang("", &format!("{}{body}", prefix.trim_start()), 0, width);
    }

    let finish = |row: &str| row.trim_end().to_string();
    let mut rows = Vec::new();
    let mut row = prefix.to_string();
    let mut row_width = prefix_width;
    let mut start = prefix_width;
    let mut fresh = true;
    let mut gap = 0usize;
    let mut seen = false;
    for word in body.split(' ') {
        if word.is_empty() {
            gap += 1;
            continue;
        }
        let spaces = gap + usize::from(seen);
        gap = 0;
        seen = true;
        let word_width = text::width(word);
        if !fresh {
            if row_width + spaces + word_width <= width {
                row.push_str(&" ".repeat(spaces));
                row.push_str(word);
                row_width += spaces + word_width;
                continue;
            }
            rows.push(finish(&row));
            row = " ".repeat(indent);
            row_width = indent;
            start = indent;
        }
        fresh = false;
        if row_width + word_width <= width {
            row.push_str(word);
            row_width += word_width;
            continue;
        }
        // Too long for any row: split it, keeping grapheme clusters whole.
        for grapheme in word.graphemes(true) {
            let w = text::grapheme_width(grapheme);
            if row_width + w > width && row_width > start {
                rows.push(finish(&row));
                row = " ".repeat(indent);
                row_width = indent;
                start = indent;
            }
            row.push_str(grapheme);
            row_width += w;
        }
    }
    rows.push(finish(&row));
    rows
}

/// Hard-wraps by grapheme. Unlike [`text::wrap_preformatted`], a grapheme
/// wider than the width gets a row of its own without an empty row before it.
fn hard_wrap(line: &str, width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    let mut row = String::new();
    let mut row_width = 0;
    for grapheme in line.graphemes(true) {
        let w = text::grapheme_width(grapheme);
        if row_width + w > width && !row.is_empty() {
            rows.push(std::mem::take(&mut row));
            row_width = 0;
        }
        row.push_str(grapheme);
        row_width += w;
    }
    rows.push(row);
    rows
}

/// A `label      value` row wraps its value under the value; anything else
/// keeps its leading indentation on every row.
fn field(line: &str, width: usize) -> Vec<String> {
    let lead = leading(line);
    let value_start = (lead == 0 && !line.is_empty())
        .then(|| {
            let mut run = 0;
            line.char_indices().find_map(|(i, c)| {
                if c == ' ' {
                    run += 1;
                    None
                } else {
                    let found = run >= 2;
                    run = 0;
                    found.then_some(i)
                }
            })
        })
        .flatten();
    if let Some(start) = value_start {
        let indent = text::width(&line[..start]);
        if indent * 2 <= width {
            return hang(&line[..start], &line[start..], indent, width);
        }
    }
    hang(&line[..lead], &line[lead..], lead, width)
}

fn is_fence(trimmed: &str) -> bool {
    trimmed.starts_with("```") || trimmed.starts_with("~~~")
}

/// Whether a line is a table row or box drawing (U+2500 to U+257F).
fn is_table(trimmed: &str) -> bool {
    trimmed.starts_with('|')
        || trimmed
            .chars()
            .next()
            .is_some_and(|c| (0x2500..=0x257F).contains(&u32::from(c)))
}

/// Byte length of a list marker and its space at the start of `trimmed`.
fn list_marker(trimmed: &str) -> Option<usize> {
    if ["- ", "* ", "+ "].iter().any(|m| trimmed.starts_with(m)) {
        return Some(2);
    }
    // CommonMark allows nine digits, but a hard-wrapped sentence often starts a
    // line with a year ("2024. It was"), so ordered markers stop at three.
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    let rest = &trimmed.as_bytes()[digits..];
    ((1..=3).contains(&digits) && matches!(rest, [b'.' | b')', b' ', ..])).then_some(digits + 2)
}

/// An ATX heading: one to six `#` then a space or the end of the line, so
/// "#123 which" is text.
fn is_heading(trimmed: &str) -> bool {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    (1..=6).contains(&hashes) && matches!(trimmed.as_bytes().get(hashes), None | Some(b' '))
}

struct Paragraph {
    prefix: String,
    text: String,
    indent: usize,
    /// The hanging indent of a list item, which its continuation lines reach.
    item_indent: Option<usize>,
    /// The last source line, as written.
    last: String,
}

/// What the source's wrapping says about one contiguous run of non-blank
/// lines, measured over only the lines that could be joined (plain prose,
/// list items and their continuations), so a wide fence or table beside a
/// paragraph does not hide that the paragraph was wrapped.
#[derive(Clone, Copy, Default)]
struct Run {
    /// The widest joinable line: the column the source was most likely
    /// wrapped at.
    max: usize,
    /// Joinable lines, other than the run's last, after which the next
    /// joinable line's first word would not have fit within `max`: where a
    /// greedy wrapper would have broken the line.
    full: usize,
    /// Joinable lines in the run.
    lines: usize,
}

/// A run wider than this was not hard-wrapped: it is unwrapped source, such
/// as one sentence per line.
const WIDEST_WRAP: usize = 120;

/// Whether each line could be joined with its neighbours, mirroring the
/// classification in [`prose`].
fn joinable(lines: &[String]) -> Vec<bool> {
    let mut in_fence = false;
    let mut item_indent: Option<usize> = None;
    lines
        .iter()
        .map(|line| {
            let lead = leading(line);
            let trimmed = &line[lead..];
            if in_fence || is_fence(trimmed) {
                in_fence = !in_fence || !is_fence(trimmed);
                item_indent = None;
                return false;
            }
            if trimmed.trim().is_empty()
                || is_table(trimmed)
                || is_heading(trimmed)
                || trimmed.starts_with('>')
            {
                item_indent = None;
                return false;
            }
            if let Some(marker) = list_marker(trimmed) {
                item_indent = Some(text::width(&line[..lead + marker]));
                return true;
            }
            let continues_item = item_indent.is_some_and(|indent| lead >= indent);
            if !continues_item {
                item_indent = None;
            }
            lead < 4 || continues_item
        })
        .collect()
}

fn runs(lines: &[String]) -> Vec<Run> {
    let joinable = joinable(lines);
    let blank = |line: &str| line.trim().is_empty();
    let mut runs = vec![Run::default(); lines.len()];
    let mut i = 0;
    while i < lines.len() {
        let end = (i..lines.len()).find(|&j| blank(&lines[j])).unwrap_or(lines.len());
        let joined: Vec<&str> = (i..end)
            .filter(|&j| joinable[j])
            .map(|j| lines[j].trim_end())
            .collect();
        let max = joined.iter().map(|l| text::width(l)).max().unwrap_or(0);
        let full = joined
            .windows(2)
            .filter(|pair| {
                let next = pair[1].split_whitespace().next().unwrap_or_default();
                text::width(pair[0]) + 1 + text::width(next) > max
            })
            .count();
        runs[i..end].fill(Run { max, full, lines: joined.len() });
        i = end + 1;
    }
    runs
}

/// Lays out a block of model-written text.
fn prose(lines: &[String], width: usize) -> Vec<String> {
    let blank = |line: &str| line.trim().is_empty();
    let runs = runs(lines);

    let mut out = Vec::new();
    let mut paragraph: Option<Paragraph> = None;
    let flush = |paragraph: &mut Option<Paragraph>, out: &mut Vec<String>| {
        if let Some(p) = paragraph.take() {
            out.extend(hang(&p.prefix, &p.text, p.indent, width));
        }
    };
    let mut in_fence = false;
    for (i, line) in lines.iter().enumerate() {
        let lead = leading(line);
        let trimmed = &line[lead..];
        if in_fence || is_fence(trimmed) {
            flush(&mut paragraph, &mut out);
            out.extend(hard_wrap(line, width));
            // An opener enters the fence; inside one, a fence line closes it.
            in_fence = !in_fence || !is_fence(trimmed);
            continue;
        }
        if blank(line) {
            flush(&mut paragraph, &mut out);
            out.push(String::new());
            continue;
        }
        if is_table(trimmed) {
            flush(&mut paragraph, &mut out);
            out.extend(hard_wrap(line, width));
            continue;
        }
        if let Some(marker) = list_marker(trimmed) {
            flush(&mut paragraph, &mut out);
            let prefix = &line[..lead + marker];
            let indent = text::width(prefix);
            paragraph = Some(Paragraph {
                prefix: prefix.to_string(),
                text: line[lead + marker..].trim().to_string(),
                indent,
                item_indent: Some(indent),
                last: line.clone(),
            });
            continue;
        }
        if is_heading(trimmed) || trimmed.starts_with('>') {
            flush(&mut paragraph, &mut out);
            let extra = if trimmed.starts_with('>') { 2 } else { 0 };
            out.extend(hang(&line[..lead], trimmed.trim_end(), lead + extra, width));
            continue;
        }
        let item_indent = paragraph.as_ref().and_then(|p| p.item_indent);
        let continues_item = item_indent.is_some_and(|indent| lead >= indent);
        if lead >= 4 && !continues_item {
            flush(&mut paragraph, &mut out);
            out.extend(hard_wrap(line, width));
            continue;
        }
        match paragraph.as_mut() {
            Some(p) if can_join(&p.last, line, runs[i], continues_item) => {
                p.text.push(' ');
                p.text.push_str(trimmed.trim_end());
                p.last = line.clone();
            }
            _ => {
                flush(&mut paragraph, &mut out);
                paragraph = Some(Paragraph {
                    prefix: line[..lead].to_string(),
                    text: trimmed.trim_end().to_string(),
                    indent: lead,
                    // A continuation that starts a paragraph of its own is
                    // still under the item, as are the lines after it.
                    item_indent: item_indent.filter(|_| continues_item),
                    last: line.clone(),
                });
            }
        }
    }
    flush(&mut paragraph, &mut out);
    out
}

/// Whether `next` continues the line before it: only where the source was
/// evidently broken by a wrapper because the next word did not fit.
///
/// The word not fitting is not enough on its own: after the widest line of a
/// run it is always true. So a line ending in ':' (it introduces what follows,
/// often an unmarked list) never joins, a run wider than [`WIDEST_WRAP`] was
/// never wrapped, and the run must show it was wrapped: either at least two of
/// its lines (not counting the last) were followed by a word that would not
/// have fit, or it is a single sentence over two lines whose second line
/// starts in lowercase. A line hanging under a list item continues it by its
/// indent.
fn can_join(previous: &str, next: &str, run: Run, continues_item: bool) -> bool {
    let first_word = next.split_whitespace().next().unwrap_or_default();
    let wrapped = continues_item
        || run.full >= 2
        || (run.lines == 2 && first_word.chars().next().is_some_and(char::is_lowercase));
    (40..=WIDEST_WRAP).contains(&run.max)
        && wrapped
        && !previous.ends_with("  ")
        && !previous.ends_with('\\')
        && !previous.trim_end().ends_with(':')
        && text::width(previous.trim_end()) + 1 + text::width(first_word) > run.max
}

#[cfg(test)]
mod tests {
    use super::*;
    use DetailFormat::*;

    const LOREM: &str = "lorem ipsum dolor sit amet consectetur adipiscing elit sed do eiusmod \
        tempor incididunt ut labore et dolore magna aliqua enim ad minim veniam quis nostrud \
        exercitation ullamco laboris nisi aliquip ex ea commodo consequat";

    fn greedy(words: &[String], width: usize) -> Vec<String> {
        let mut rows: Vec<String> = Vec::new();
        let mut row = String::new();
        for word in words {
            if !row.is_empty() && row.len() + 1 + word.len() > width {
                rows.push(std::mem::take(&mut row));
            }
            if !row.is_empty() {
                row.push(' ');
            }
            row.push_str(word);
        }
        rows.push(row);
        rows
    }

    fn words(n: usize) -> Vec<String> {
        LOREM.split_whitespace().cycle().take(n).map(String::from).collect()
    }

    fn words_of(rows: &[String]) -> Vec<String> {
        rows.iter().flat_map(|r| r.split_whitespace()).map(String::from).collect()
    }

    fn owned(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|l| l.to_string()).collect()
    }

    fn prose(lines: &[&str], width: usize) -> Vec<String> {
        layout(&owned(lines), &vec![Prose; lines.len()], width)
    }

    #[test]
    fn a_hard_wrapped_paragraph_reflows_to_the_width() {
        let source = words(120);
        let src = greedy(&source, 72);
        assert!(src.len() > 5);
        let formats = vec![Prose; src.len()];
        let wide = layout(&src, &formats, 150);
        assert!(wide.len() < src.len(), "{wide:#?}");
        assert!(wide.iter().any(|r| text::width(r) > 72));
        assert!(wide.iter().all(|r| text::width(r) <= 150));
        assert_eq!(words_of(&wide), source);
        let narrow = layout(&src, &formats, 40);
        assert!(narrow.iter().all(|r| text::width(r) <= 40), "{narrow:#?}");
        assert_eq!(words_of(&narrow), source, "a word was split");
    }

    #[test]
    fn short_intentional_lines_stay_separate() {
        assert_eq!(prose(&["Name: alpha", "Owner: beta"], 100), ["Name: alpha", "Owner: beta"]);
    }

    #[test]
    fn list_items_stay_items_and_continuations_hang() {
        let src = [
            "Steps:",
            "- first item that the model wrote and wrapped at a narrow column",
            "  because it kept going",
            "- second item",
            "1. numbered",
        ];
        assert_eq!(
            prose(&src, 100),
            [
                "Steps:",
                "- first item that the model wrote and wrapped at a narrow column because it kept going",
                "- second item",
                "1. numbered",
            ]
        );
        let narrow = prose(&src, 40);
        let first = narrow.iter().position(|r| r.starts_with("- first")).unwrap();
        let second = narrow.iter().position(|r| r.starts_with("- second")).unwrap();
        assert!(second > first + 1);
        for row in &narrow[first + 1..second] {
            assert!(row.starts_with("  ") && !row[2..].starts_with(' '), "{row:?}");
        }
        assert!(narrow.iter().all(|r| text::width(r) <= 40));
    }

    #[test]
    fn fenced_code_and_tables_come_out_unchanged() {
        let long = greedy(&words(30), 72);
        let mut src: Vec<&str> = long.iter().map(String::as_str).collect();
        let block = [
            "```",
            "let  x     = 1;   // aligned",
            "let  total = 42;  // columns",
            "```",
            "| name  | value |",
            "|-------|-------|",
            "┌──────┐",
        ];
        src.extend(block);
        let out = prose(&src, 100);
        assert_eq!(out[out.len() - block.len()..], block);
    }

    #[test]
    fn indented_code_is_unchanged() {
        let src = ["Run this:", "    cargo test  --workspace", "    cargo build"];
        assert_eq!(prose(&src, 100), src);
    }

    #[test]
    fn preformatted_lines_are_never_joined() {
        let log = owned(&[
            "2026-12-03 12:00:01  INFO   worker-1   started processing the queue now",
            "2026-12-03 12:00:02  INFO   worker-2   started processing the queue too",
        ]);
        let formats = [Preformatted, Preformatted];
        assert_eq!(layout(&log, &formats, 120), log);
        let narrow = layout(&log, &formats, 20);
        let expected: Vec<String> =
            log.iter().flat_map(|l| text::wrap_preformatted(l, 20)).collect();
        assert_eq!(narrow, expected);
    }

    #[test]
    fn field_values_wrap_under_themselves() {
        let line = format!("title       {}", words(30).join(" "));
        let rows = layout(&[line], &[], 40);
        assert!(rows.len() > 2);
        assert!(rows[0].starts_with("title       "));
        for row in &rows[1..] {
            assert!(row.starts_with(&" ".repeat(12)) && !row[12..].starts_with(' '), "{row:?}");
        }
        assert!(rows.iter().all(|r| text::width(r) <= 40));
        assert_eq!(words_of(&rows)[1..], words(30));
    }

    #[test]
    fn no_row_is_ever_wider_than_the_width() {
        let paragraph = greedy(&words(60), 72);
        let mut lines = owned(&[
            "id          task-1",
            "name        中文中文中文中文 🎉🎉",
            &format!("title       {}", words(40).join(" ")),
            "",
            "Instructions",
        ]);
        let mut formats = vec![Field; lines.len()];
        let prose_part = [
            paragraph.clone(),
            owned(&[
                "",
                "- an item with supercalifragilisticexpialidocious words",
                "  and a continuation",
                "12) numbered",
                "# Heading",
                "> quoted text that goes on for a while",
                "```",
                "code   aligned",
                "```",
                "| a | b |",
                "    indented code",
                "- 中文中文中文中文中文 with 🎉🎉🎉 emoji",
                "  中文中文 continuation",
                "> 中文中文中文",
            ]),
        ]
        .concat();
        formats.extend(vec![Prose; prose_part.len()]);
        lines.extend(prose_part);
        lines.push("2026-12-03 12:00:01  INFO   worker-1   started".into());
        formats.push(Preformatted);
        for width in 1..=200 {
            for row in layout(&lines, &formats, width) {
                // At width 1 a two-cell grapheme cannot fit; it gets a row alone.
                let alone = width == 1 && row.graphemes(true).count() == 1;
                assert!(text::width(&row) <= width || alone, "{width}: {row:?}");
            }
        }
    }

    #[test]
    fn embedded_newlines_split_and_escapes_are_stripped() {
        let lines = owned(&["first\nsecond", "\x1b[31mred\x1b[0m"]);
        assert_eq!(layout(&lines, &[], 80), ["first", "second", "red"]);
    }

    #[test]
    fn a_colon_line_followed_by_an_unmarked_list_stays_separate() {
        let src = [
            "Fix the following issues in the authentication module please now:",
            "Login fails",
            "Token refresh",
        ];
        assert_eq!(prose(&src, 120), src);
    }

    #[test]
    fn a_wrapped_paragraph_never_joins_across_its_closing_colon() {
        let src = [
            "The rollout plan covers several services that the platform team owns and",
            "maintains, and it was reviewed carefully by everyone involved before the",
            "release, so these are the remaining follow-up issues we still need to fix:",
            "Authentication",
        ];
        let max = src.iter().map(|l| text::width(l)).max().unwrap();
        // Without the ':' rule the next word would not fit, so it would join.
        assert!(text::width(src[2]) + 1 + text::width(src[3]) > max);
        let out = prose(&src, 150);
        assert_eq!(out.len(), 3, "{out:#?}");
        assert!(out[1].ends_with("fix:"), "{out:#?}");
        assert_eq!(out[2], "Authentication");
        assert_eq!(words_of(&out), words_of(&owned(&src)));
    }

    #[test]
    fn wrapped_prose_with_long_words_reflows() {
        let text = "We moved token checks out of the handler so each request reaches the \
            authentication middleware with valid configuration and the implementation splits \
            responsibilities between modules.";
        let source: Vec<String> = text.split_whitespace().map(String::from).collect();
        for column in [72, 80] {
            let src = greedy(&source, column);
            assert_eq!(src.len(), 3);
            // The wrapper left a non-final row well short of its column.
            assert!(src[..2].iter().any(|r| r.len() + 8 < column), "{src:#?}");
            let wide = layout(&src, &vec![Prose; src.len()], 150);
            assert!(wide.len() < src.len(), "{column}: {wide:#?}");
            assert_eq!(words_of(&wide), source);
        }
    }

    #[test]
    fn very_wide_lines_are_unwrapped_source() {
        let src = [
            "The deployment finished and every service reported healthy after the rollout, so nothing else needs to happen today.",
            "Tomorrow we can look at the remaining dashboards and check whether the latency alerts still fire during the peak.",
        ];
        assert!(text::width(src[0]) > 115 && text::width(src[1]) > 110);
        assert_eq!(prose(&src, 200), src);
        let wide = [
            "The deployment finished and every service reported healthy after the rollout was complete, so nothing else needs to happen",
            "today and the team can go home; tomorrow we can look at the remaining dashboards and check whether the latency alerts still",
            "fire during the peak.",
        ];
        assert!(wide[..2].iter().all(|l| text::width(l) > 120));
        assert_eq!(prose(&wide, 200), wide);
    }

    #[test]
    fn list_item_continuations_after_a_colon_keep_hanging() {
        let src = [
            "  - Do these:",
            "    configure the authentication middleware before the first request",
            "    arrives and document every remaining responsibility for reviewers",
        ];
        let source = words_of(&owned(&src));
        for width in 25..=40 {
            let out = prose(&src, width);
            assert!(out.iter().all(|r| text::width(r) <= width), "{out:#?}");
            assert_eq!(words_of(&out), source, "{width}: a word was split: {out:#?}");
        }
    }

    #[test]
    fn a_long_line_followed_by_a_short_capitalised_line_stays_separate() {
        let src = [
            "The deployment finished and every service reported healthy afterwards",
            "Next steps",
        ];
        assert_eq!(prose(&src, 120), src);
    }

    #[test]
    fn a_two_line_sentence_continuing_in_lowercase_joins() {
        let src = [
            "The deployment finished and every service reported healthy after the",
            "rollout completed.",
        ];
        assert_eq!(prose(&src, 120), [format!("{} {}", src[0], src[1])]);
    }

    #[test]
    fn a_paragraph_followed_by_a_wide_fence_still_reflows() {
        let para = greedy(&words(60), 72);
        let mut src: Vec<String> = para.clone();
        src.push("```".into());
        src.push("x".repeat(140));
        src.push("```".into());
        let out = layout(&src, &vec![Prose; src.len()], 150);
        assert!(out.len() < src.len() - 1, "{out:#?}");
        assert_eq!(words_of(&out[..out.len() - 3]), words(60));
    }

    #[test]
    fn a_year_starting_a_line_is_not_a_list_marker() {
        let src = [
            "The migration plan was drafted by the platform team over the summer of",
            "2024. It was then reviewed by everyone involved and approved for use by",
            "the end of the year.",
        ];
        assert_eq!(prose(&src, 200), [src.join(" ")]);
        assert_eq!(list_marker("2024. It"), None);
        assert_eq!(list_marker("123. x"), Some(5));
    }

    #[test]
    fn an_issue_number_starting_a_line_is_not_a_heading() {
        let src = [
            "The regression was introduced by the change that landed earlier in",
            "#123 which touched the token refresh path in the session module code",
            "last week.",
        ];
        assert_eq!(prose(&src, 200), [src.join(" ")]);
        assert!(is_heading("## Title"));
        assert!(is_heading("#"));
        assert!(!is_heading("####### seven"));
    }

    #[test]
    fn wide_graphemes_never_overflow_after_an_indent() {
        let src = ["- 中文中文中文中文 and more 🎉🎉 text"];
        for width in 2..=12 {
            for row in prose(&src, width) {
                assert!(text::width(&row) <= width, "{width}: {row:?}");
                assert!(!row.is_empty(), "{width}: spurious empty row");
            }
        }
        for row in prose(&src, 1) {
            assert!(!row.is_empty(), "spurious empty row at width 1");
        }
        assert!(layout(&owned(&["中"]), &[Preformatted], 1) == ["中"]);
    }

    #[test]
    fn a_heading_is_not_joined_with_the_next_line() {
        let src = [
            "# A heading that is long enough to set the run maximum width",
            "following line text",
        ];
        assert_eq!(prose(&src, 200), src);
    }
}
