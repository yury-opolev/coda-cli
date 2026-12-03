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
                DetailFormat::Preformatted => out.extend(text::wrap_preformatted(sub, width)),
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
    if prefix_width >= width || indent >= width {
        return text::wrap_preformatted(&format!("{prefix}{body}"), width);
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
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    let rest = &trimmed.as_bytes()[digits..];
    ((1..=9).contains(&digits) && matches!(rest, [b'.' | b')', b' ', ..])).then_some(digits + 2)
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

/// Lays out a block of model-written text.
fn prose(lines: &[String], width: usize) -> Vec<String> {
    let blank = |line: &str| line.trim().is_empty();
    // The widest line in each contiguous run of non-blank lines: the column
    // the source was most likely wrapped at.
    let mut run_max = vec![0; lines.len()];
    let mut i = 0;
    while i < lines.len() {
        let end = (i..lines.len()).find(|&j| blank(&lines[j])).unwrap_or(lines.len());
        let max = lines[i..end]
            .iter()
            .map(|l| text::width(l.trim_end()))
            .max()
            .unwrap_or(0);
        run_max[i..end].fill(max);
        i = end + 1;
    }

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
            out.extend(text::wrap_preformatted(line, width));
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
            out.extend(text::wrap_preformatted(line, width));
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
        if trimmed.starts_with('#') || trimmed.starts_with('>') {
            flush(&mut paragraph, &mut out);
            let extra = if trimmed.starts_with('>') { 2 } else { 0 };
            out.extend(hang(&line[..lead], trimmed.trim_end(), lead + extra, width));
            continue;
        }
        let continues_item = paragraph
            .as_ref()
            .and_then(|p| p.item_indent)
            .is_some_and(|indent| lead >= indent);
        if lead >= 4 && !continues_item {
            flush(&mut paragraph, &mut out);
            out.extend(text::wrap_preformatted(line, width));
            continue;
        }
        match paragraph.as_mut() {
            Some(p) if can_join(&p.last, line, run_max[i]) => {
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
                    item_indent: None,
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
fn can_join(previous: &str, next: &str, run_max: usize) -> bool {
    let first_word = next.split_whitespace().next().unwrap_or_default();
    run_max >= 40
        && !previous.ends_with("  ")
        && !previous.ends_with('\\')
        && text::width(previous.trim_end()) + 1 + text::width(first_word) > run_max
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
            ]),
        ]
        .concat();
        formats.extend(vec![Prose; prose_part.len()]);
        lines.extend(prose_part);
        lines.push("2026-12-03 12:00:01  INFO   worker-1   started".into());
        formats.push(Preformatted);
        for width in 1..=200 {
            for row in layout(&lines, &formats, width) {
                assert!(text::width(&row) <= width, "{width}: {row:?}");
            }
        }
    }

    #[test]
    fn embedded_newlines_split_and_escapes_are_stripped() {
        let lines = owned(&["first\nsecond", "\x1b[31mred\x1b[0m"]);
        assert_eq!(layout(&lines, &[], 80), ["first", "second", "red"]);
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
