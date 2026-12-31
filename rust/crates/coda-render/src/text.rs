//! Terminal text measurement and wrapping.
//!
//! Terminal layout is measured in cells, not characters. A single user-perceived
//! character (grapheme cluster) can occupy zero, one, or two cells, so all width
//! arithmetic goes through here rather than using `str::len` or `chars().count()`.

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Columns a tab advances to the next multiple of.
pub const TAB_WIDTH: usize = 4;

/// Display width of a string in terminal cells.
///
/// Measured per grapheme cluster, exactly as ratatui measures what it draws.
/// Summing per-character widths would be wrong: a ZWJ emoji sequence such as
/// `👨‍👩‍👧` is several wide characters but occupies only two cells.
pub fn width(text: &str) -> usize {
    text.graphemes(true).map(grapheme_width).sum()
}

/// Display width of a single grapheme cluster.
///
/// This must agree with ratatui, which places every cell from these same
/// widths: a zero-width grapheme (soft hyphen, zero-width space, BOM, a lone
/// combining mark) is appended to the previous cell, so counting it as a cell
/// would leave everything after it drawn one column left of where the layout
/// put it.
pub fn grapheme_width(grapheme: &str) -> usize {
    // Fast path: printable ASCII is always one cell.
    let mut chars = grapheme.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        if (' '..'\u{7F}').contains(&c) {
            return 1;
        }
    }
    grapheme.width()
}

/// Whether `c` makes an emoji sequence's width depend on the terminal.
fn joins_emoji(c: char) -> bool {
    c == '\u{200D}' || ('\u{1F3FB}'..='\u{1F3FF}').contains(&c) || ('\u{E0020}'..='\u{E007F}').contains(&c)
}

/// A form of `grapheme` every terminal draws in [`grapheme_width`] cells.
///
/// ZWJ sequences (`👨‍👩‍👧`), skin-tone modifiers (`👍🏽`) and tag sequences
/// (subdivision flags) are two cells to ratatui, but terminals that measure by
/// code point — legacy conhost, Windows Terminal outside grapheme mode — print
/// every component, overrunning the cells after them. ratatui never repaints
/// what it believes is unchanged, so the overrun stays on screen while the
/// content scrolls, and can spill into the scrollbar column. Such a cluster is
/// drawn as its first emoji instead, padded to the cells the layout gave it.
/// Anything else is returned unchanged.
pub fn terminal_stable(grapheme: &str) -> std::borrow::Cow<'_, str> {
    // Only emoji clusters: a ZWJ also joins Indic conjuncts (`क्‍ष`), which
    // are letters and must be drawn whole.
    let emoji_base = grapheme
        .chars()
        .next()
        .is_some_and(|c| c >= '\u{A9}' && !c.is_alphanumeric());
    if !emoji_base || !grapheme.chars().any(joins_emoji) {
        return std::borrow::Cow::Borrowed(grapheme);
    }
    let cells = grapheme_width(grapheme);
    let mut stable: String = grapheme
        .split('\u{200D}')
        .next()
        .unwrap_or_default()
        .chars()
        .filter(|&c| !joins_emoji(c))
        .collect();
    if width(&stable) > cells {
        stable.clear();
    }
    let padding = cells - width(&stable);
    stable.extend(std::iter::repeat_n(' ', padding));
    std::borrow::Cow::Owned(stable)
}

/// Expands tabs to spaces so that widths are stable and wrapping is predictable.
pub fn expand_tabs(text: &str) -> String {
    if !text.contains('\t') {
        return text.to_string();
    }

    let mut out = String::with_capacity(text.len());
    let mut column = 0usize;
    for grapheme in text.graphemes(true) {
        if grapheme == "\t" {
            let advance = TAB_WIDTH - (column % TAB_WIDTH);
            out.extend(std::iter::repeat(' ').take(advance));
            column += advance;
        } else {
            out.push_str(grapheme);
            column += grapheme_width(grapheme);
        }
    }
    out
}

/// Truncates to `max_width` cells, appending an ellipsis when text was removed.
///
/// The result never exceeds `max_width` cells, including the ellipsis.
pub fn truncate_with_ellipsis(text: &str, max_width: usize) -> String {
    if width(text) <= max_width {
        return text.to_string();
    }
    if max_width == 0 {
        return String::new();
    }
    if max_width == 1 {
        return "…".to_string();
    }

    let budget = max_width - 1;
    let mut out = String::new();
    let mut used = 0usize;
    for grapheme in text.graphemes(true) {
        let w = grapheme_width(grapheme);
        if used + w > budget {
            break;
        }
        out.push_str(grapheme);
        used += w;
    }
    out.push('…');
    out
}

/// Truncates to `max_width` cells without adding any marker.
pub fn truncate(text: &str, max_width: usize) -> String {
    if width(text) <= max_width {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for grapheme in text.graphemes(true) {
        let w = grapheme_width(grapheme);
        if used + w > max_width {
            break;
        }
        out.push_str(grapheme);
        used += w;
    }
    out
}

/// Wraps text to `max_width` cells, breaking at ASCII spaces.
///
/// Mirrors the C# formatter: only `' '` is a break opportunity, words are
/// rejoined with a single space, and a word wider than the budget is hard-split
/// at grapheme boundaries rather than allowed to overflow. Returns at least one
/// line.
pub fn wrap(text: &str, max_width: usize) -> Vec<String> {
    wrap_mapped(text, max_width).into_iter().map(|row| row.text).collect()
}

/// A verbatim run of a wrapped row copied from the source text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Piece {
    /// Byte offset of the run in the row's display text.
    pub display: usize,
    /// Byte offset of the run in the wrapped source text.
    pub source: usize,
    /// Length of the run in bytes (identical in both).
    pub len: usize,
}

/// One wrapped row plus where each of its runs came from in the source.
///
/// Wrapping can collapse runs of spaces, insert separators and hard-split
/// words, so a row's display offsets drift from its source offsets. The
/// pieces record that drift exactly, which is what lets a byte range found in
/// the unwrapped text (a link) be placed on the cells the reader sees.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WrappedRow {
    pub text: String,
    pub pieces: Vec<Piece>,
}

impl WrappedRow {
    /// Source byte range the row consumed (first piece start .. last piece
    /// end); `None` when the row copied nothing from the source.
    pub fn source_range(&self) -> Option<std::ops::Range<usize>> {
        let first = self.pieces.first()?;
        let last = self.pieces.last()?;
        Some(first.source..last.source + last.len)
    }

    /// Display *cell* range covering `source ∩ row`, or `None` if disjoint or
    /// empty.
    ///
    /// The display start comes from the first intersecting piece and the end
    /// from the last, so a range spanning a separator the wrapper inserted or
    /// collapsed stays one range. Cell bounds snap outwards to whole grapheme
    /// clusters, so a zero-width mark is never split from its base.
    pub fn cells_for(&self, source: std::ops::Range<usize>) -> Option<std::ops::Range<usize>> {
        if source.end <= source.start {
            return None;
        }
        let mut intersecting = self
            .pieces
            .iter()
            .filter(|p| p.source < source.end && source.start < p.source + p.len);
        let first = intersecting.next()?;
        let last = intersecting.last().unwrap_or(first);
        let display_start = first.display + source.start.max(first.source) - first.source;
        let display_end = last.display + source.end.min(last.source + last.len) - last.source;

        let mut cell = 0usize;
        let mut start = None;
        let mut end = 0usize;
        for (index, grapheme) in self.text.grapheme_indices(true) {
            let cells = grapheme_width(grapheme);
            if start.is_none() && index + grapheme.len() > display_start {
                start = Some(cell);
            }
            if index < display_end {
                end = cell + cells;
            }
            cell += cells;
        }
        let start = start?;
        (end > start).then_some(start..end)
    }

    /// Adds `by` to every piece's source offset, for rows wrapped from a
    /// sub-slice of the text the ranges were found in.
    pub fn offset_source(&mut self, by: usize) {
        for piece in &mut self.pieces {
            piece.source += by;
        }
    }

    /// Appends `run`, copied verbatim from source byte `source`.
    fn push_source(&mut self, source: usize, run: &str) {
        let display = self.text.len();
        match self.pieces.last_mut() {
            Some(last) if last.display + last.len == display && last.source + last.len == source => {
                last.len += run.len();
            }
            _ => self.pieces.push(Piece { display, source, len: run.len() }),
        }
        self.text.push_str(run);
    }
}

/// [`wrap`], also recording which source bytes each row's text came from.
///
/// Separator and collapsed spaces inserted by the wrapper are not pieces.
pub fn wrap_mapped(text: &str, max_width: usize) -> Vec<WrappedRow> {
    if max_width == 0 {
        return vec![WrappedRow::default()];
    }

    let mut lines = Vec::new();
    let mut current = WrappedRow::default();
    let mut current_width = 0usize;
    let mut next_word = 0usize;

    for word in text.split(' ') {
        let word_start = next_word;
        next_word += word.len() + 1;
        if word.is_empty() {
            // A run of spaces: only meaningful mid-line, where it separates
            // words. Leading spaces on a wrapped line are dropped.
            if current_width > 0 && current_width < max_width {
                current.text.push(' ');
                current_width += 1;
            }
            continue;
        }

        let word_width = width(word);
        let separator = usize::from(current_width > 0 && !current.text.ends_with(' '));

        if current_width + separator + word_width <= max_width {
            if separator == 1 {
                current.text.push(' ');
                current_width += 1;
            }
            current.push_source(word_start, word);
            current_width += word_width;
            continue;
        }

        if current_width > 0 {
            lines.push(std::mem::take(&mut current));
            current_width = 0;
        }

        if word_width <= max_width {
            current.push_source(word_start, word);
            current_width = word_width;
            continue;
        }

        // A single word wider than the budget: hard-split at grapheme
        // boundaries so a cluster is never torn in half.
        for (index, grapheme) in word.grapheme_indices(true) {
            let w = grapheme_width(grapheme);
            if current_width + w > max_width {
                lines.push(std::mem::take(&mut current));
                current_width = 0;
            }
            current.push_source(word_start + index, grapheme);
            current_width += w;
        }
    }

    lines.push(current);
    lines
}

/// Hard-wraps without looking for word boundaries.
///
/// Used for preformatted content (code blocks, command output) where collapsing
/// runs of spaces or breaking at spaces would corrupt the layout.
pub fn wrap_preformatted(text: &str, max_width: usize) -> Vec<String> {
    if max_width == 0 {
        return vec![String::new()];
    }

    let mut lines = Vec::new();
    let mut current = String::new();
    let mut current_width = 0usize;

    for grapheme in text.graphemes(true) {
        let w = grapheme_width(grapheme);
        if current_width + w > max_width {
            lines.push(std::mem::take(&mut current));
            current_width = 0;
        }
        current.push_str(grapheme);
        current_width += w;
    }

    lines.push(current);
    lines
}

/// [`wrap_preformatted`], also recording each row's source bytes.
pub fn wrap_preformatted_mapped(text: &str, max_width: usize) -> Vec<WrappedRow> {
    if max_width == 0 {
        return vec![WrappedRow::default()];
    }

    let mut lines = Vec::new();
    let mut current = WrappedRow::default();
    let mut current_width = 0usize;

    for (index, grapheme) in text.grapheme_indices(true) {
        let w = grapheme_width(grapheme);
        if current_width + w > max_width {
            lines.push(std::mem::take(&mut current));
            current_width = 0;
        }
        current.push_source(index, grapheme);
        current_width += w;
    }

    lines.push(current);
    lines
}

/// Strips control characters that would corrupt terminal layout.
///
/// Tool output is arbitrary process output, so it can contain escape sequences,
/// carriage returns and tabs. Anything that moves the cursor is removed rather
/// than escaped: the transcript owns the screen, and a stray `ESC [2J` from a
/// subprocess must not be able to clear it.
pub fn sanitize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                Some('[') => skip_control_sequence(&mut chars),
                Some(']' | 'P' | 'X' | '^' | '_') => skip_control_string(&mut chars, &mut out),
                // nF escapes such as `ESC ( B`: intermediates, then one final.
                Some('\u{20}'..='\u{2F}') => {
                    while chars.next_if(|c| ('\u{20}'..='\u{2F}').contains(c)).is_some() {}
                    chars.next();
                }
                _ => {}
            },
            '\u{9b}' => skip_control_sequence(&mut chars),
            '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => {
                skip_control_string(&mut chars, &mut out)
            }
            '\t' => out.push_str(&" ".repeat(TAB_WIDTH)),
            '\r' => {}
            '\n' => out.push('\n'),
            c if (c.is_control() && c != '\n') || c == '\u{7f}' => {}
            c => out.push(c),
        }
    }

    out
}

/// Skips a CSI sequence's parameters and intermediates up to its final byte.
fn skip_control_sequence(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    for next in chars.by_ref() {
        if ('\u{40}'..='\u{7E}').contains(&next) {
            break;
        }
    }
}

/// Skips an OSC/DCS/SOS/PM/APC payload up to its terminator.
///
/// Dropping only the introducer would print the payload — an OSC 8 hyperlink
/// would leave `8;;https://…` in the transcript. An unterminated string stops
/// at the end of the line so one malformed sequence cannot swallow the rest of
/// the output.
fn skip_control_string(chars: &mut std::iter::Peekable<std::str::Chars<'_>>, out: &mut String) {
    while let Some(next) = chars.next() {
        match next {
            '\u{7}' | '\u{9c}' => return,
            '\u{1b}' => {
                chars.next_if_eq(&'\\');
                return;
            }
            '\n' => {
                out.push('\n');
                return;
            }
            _ => {}
        }
    }
}

/// Removes invisible and bidirectional formatting characters: zero-width
/// marks, embeddings, overrides and isolates. None of them is a control
/// character, so [`sanitize`] keeps them, yet any of them can make text from
/// someone else read differently from what it is (`txt.exe` shown reversed).
pub fn strip_invisible(text: &str) -> String {
    text.chars()
        .filter(|c| {
            !matches!(
                c,
                '\u{061C}'
                    | '\u{200B}'..='\u{200F}'
                    | '\u{2028}'
                    | '\u{2029}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2060}'..='\u{2069}'
                    | '\u{FEFF}'
            )
        })
        .collect()
}

/// Whether `c` shows nothing, or changes how the text around it reads: soft hyphen, fillers, marks of
/// width zero and of direction, variation selectors, tags, format controls and private characters. Also the
/// small letters that stand above another one (Latin and Cyrillic): a row of them is a second text.
pub fn is_hidden(c: char) -> bool {
    matches!(
        c,
        '\u{AD}'
            | '\u{34F}'
            | '\u{363}'..='\u{36F}'
            | '\u{1ABF}'..='\u{1AC0}'
            | '\u{1ACC}'..='\u{1ACE}'
            | '\u{1DCA}'
            | '\u{1DD3}'..='\u{1DF4}'
            | '\u{2DE0}'..='\u{2DFF}'
            | '\u{A674}'..='\u{A67B}'
            | '\u{A69E}'..='\u{A69F}'
            | '\u{1E08F}'
            | '\u{61C}'
            | '\u{115F}'..='\u{1160}'
            | '\u{17B4}'..='\u{17B5}'
            | '\u{180B}'..='\u{180F}'
            | '\u{200B}'..='\u{200F}'
            | '\u{2028}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{2800}'
            | '\u{3164}'
            | '\u{E000}'..='\u{F8FF}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}'
            | '\u{FFA0}'
            | '\u{FFF0}'..='\u{FFFB}'
            | '\u{FFFE}'..='\u{FFFF}'
            | '\u{13430}'..='\u{1343F}'
            | '\u{16FE4}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D159}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0000}'..='\u{10FFFF}'
    )
}

fn is_emoji(c: char) -> bool {
    matches!(
        c,
        '\u{A9}' | '\u{AE}' | '\u{203C}' | '\u{2049}' | '\u{2122}' | '\u{2139}' | '\u{3030}' | '\u{303D}'
            | '\u{3297}' | '\u{3299}' | '\u{2190}'..='\u{21FF}' | '\u{2300}'..='\u{23FF}'
            | '\u{24C2}' | '\u{25A0}'..='\u{27BF}' | '\u{2900}'..='\u{297F}' | '\u{2B00}'..='\u{2BFF}'
            | '\u{1F000}'..='\u{1FAFF}'
    )
}

/// As many marks as a letter has in usual writing: Hebrew with points and an accent has three or four.
const MARKS_ON_A_LETTER: usize = 4;

/// The joiners of the longest usual emoji, a family of four.
const JOINERS: usize = 3;

/// `text` as a person can read all of it, and how many characters became a mark: `U+241B` for the escape
/// character and its like for other controls, `<U+E0041>` for the rest. Nothing is dropped, and what an
/// escape sequence holds stays readable. Line breaks and tabs stay. A joiner or an emoji selector stays only
/// inside a usual emoji.
pub fn visible(text: &str) -> (String, usize) {
    let chars: Vec<char> = text.replace("\r\n", "\n").chars().collect();
    let mut out = String::with_capacity(text.len());
    let (mut marks, mut joiners, mut on_letter) = (0, 0, 0);
    let mut mark = |out: &mut String, c: char| {
        marks += 1;
        match u32::from(c) {
            code @ 0..=0x1F => out.extend(char::from_u32(0x2400 + code)),
            0x7F => out.push('\u{2421}'),
            code => out.push_str(&format!("<U+{code:04X}>")),
        }
    };
    for (at, &c) in chars.iter().enumerate() {
        let before = at.checked_sub(1).map(|at| chars[at]);
        let next = chars.get(at + 1).copied();
        match c {
            '\n' | '\t' => out.push(c),
            '\u{FE0F}' if before.is_some_and(is_emoji) => out.push(c),
            '\u{FE0F}' if next == Some('\u{20E3}') && before.is_some_and(|c| c.is_ascii_digit() || "#*".contains(c)) => {
                out.push(c);
            }
            '\u{200D}' if joiners < JOINERS && next.is_some_and(is_emoji) && ends_with_emoji(&chars[..at]) => {
                joiners += 1;
                out.push(c);
                continue;
            }
            c if c.is_control() || is_hidden(c) => mark(&mut out, c),
            c if c.width() == Some(0) => {
                on_letter += 1;
                if on_letter > MARKS_ON_A_LETTER {
                    mark(&mut out, c);
                } else {
                    out.push(c);
                }
                continue;
            }
            c => out.push(c),
        }
        on_letter = 0;
        let goes_on = before == Some('\u{200D}') || c == '\u{FE0F}' || ('\u{1F3FB}'..='\u{1F3FF}').contains(&c);
        if !goes_on {
            joiners = 0;
        }
    }
    // What is left and takes no room of its own has no letter to stand on.
    let mut shown = String::with_capacity(out.len());
    for grapheme in out.graphemes(true) {
        if grapheme_width(grapheme) == 0 && !grapheme.contains(['\n', '\t']) {
            grapheme.chars().for_each(|c| mark(&mut shown, c));
        } else {
            shown.push_str(grapheme);
        }
    }
    (shown, marks)
}

fn ends_with_emoji(chars: &[char]) -> bool {
    match chars {
        [.., c, '\u{FE0F}'] | [.., c] => is_emoji(*c),
        [] => false,
    }
}

/// Wraps text and prefixes continuation lines with a hanging indent.
pub fn wrap_with_hanging_indent(text: &str, max_width: usize, indent: usize) -> Vec<String> {
    if indent >= max_width {
        return wrap(text, max_width);
    }

    let mut lines = wrap(text, max_width);
    if lines.len() <= 1 {
        return lines;
    }

    // Re-wrap the tail at the narrower budget so the indent does not push
    // content past the right edge.
    let head = lines.remove(0);
    let consumed = head.chars().count();
    let rest: String = text.chars().skip(consumed).collect();
    let rest = rest.trim_start();

    let pad = " ".repeat(indent);
    let mut out = vec![head];
    for line in wrap(rest, max_width - indent) {
        out.push(format!("{pad}{line}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_that_is_hidden_goes_without_a_mark() {
        for (text, wanted) in [
            ("a\u{1b}]0;rm -rf\u{7}b", "a\u{241b}]0;rm -rf\u{2407}b"),
            ("\u{1b}Pq\u{1b}\\\u{9d}x\u{9c}", "\u{241b}Pq\u{241b}\\<U+009D>x<U+009C>"),
            ("a\rb\u{7f}\0", "a\u{240d}b\u{2421}\u{2400}"),
            ("\u{e0041}\u{e007f}", "<U+E0041><U+E007F>"),
            ("so\u{ad}ft\u{200b}\u{202e}\u{2066}\u{feff}", "so<U+00AD>ft<U+200B><U+202E><U+2066><U+FEFF>"),
            ("\u{3164}\u{115f}\u{ffa0}\u{2800}\u{34f}", "<U+3164><U+115F><U+FFA0><U+2800><U+034F>"),
            ("a\u{fe0f}\u{fe00}\u{e0100}\u{180b}", "a<U+FE0F><U+FE00><U+E0100><U+180B>"),
            ("a\u{2028}b\u{e000}", "a<U+2028>b<U+E000>"),
            // A joiner between letters, and a lone mark with nothing to stand on.
            ("a\u{200d}b\u{200c}c", "a<U+200D>b<U+200C>c"),
            ("\n\u{301}", "\n<U+0301>"),
        ] {
            let (shown, marks) = visible(text);
            assert_eq!(shown, wanted);
            assert!(marks > 0, "{text:?}");
            assert_eq!(visible(&shown), (shown.clone(), 0), "a second time changes nothing");
        }
    }

    #[test]
    fn usual_text_and_usual_emojis_stay_as_they_are() {
        for text in [
            "one\ttwo\n  three\n",
            "caf\u{e9} cafe\u{301} \u{65e5}\u{672c} \u{5e9}\u{5dc} \u{915}\u{94d}\u{937}",
            "\u{2764}\u{fe0f} \u{1f44d}\u{1f3fd} \u{1f1e9}\u{1f1ea} 1\u{fe0f}\u{20e3}",
            "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}\u{200d}\u{1f466}",
            "\u{1f469}\u{1f3fd}\u{200d}\u{1f4bb} \u{1f3f3}\u{fe0f}\u{200d}\u{1f308}",
        ] {
            assert_eq!(visible(text), (text.to_owned(), 0));
        }
        // Windows line breaks are line breaks.
        assert_eq!(visible("a\r\nb"), ("a\nb".to_owned(), 0));
        // A terminal draws only the first emoji of a chain, so a chain cannot be longer than a family.
        let chain = ["\u{1f5d1}"; 6].join("\u{200d}");
        assert_eq!(visible(&chain).1, 1);
        // One selector for each emoji: more would carry a message.
        assert_eq!(visible("\u{2764}\u{fe0f}\u{fe0f}").1, 1);
    }

    #[test]
    fn a_letter_carries_only_a_few_marks() {
        let piled = format!("a{}b", "\u{301}".repeat(9));
        let wanted = format!("a{}{}b", "\u{301}".repeat(4), "<U+0301>".repeat(5));
        assert_eq!(visible(&piled), (wanted.clone(), 5));
        assert_eq!(visible(&wanted), (wanted, 0));
        // Small letters above a letter spell words.
        assert_eq!(visible("a\u{363}\u{36f}\u{1ddc}\u{2de0}").0, "a<U+0363><U+036F><U+1DDC><U+2DE0>");
    }

    #[test]
    fn languages_that_use_marks_stay_readable() {
        for text in [
            "Ti\u{1ebf}ng Vi\u{1ec7}t Tie\u{302}\u{301}ng Vie\u{323}\u{302}t",
            // Hebrew with points and an accent.
            "\u{5d1}\u{5bc}\u{5b0}\u{5e8}\u{5b5}\u{5d0}\u{5e9}\u{5c1}\u{5b4}\u{596}\u{5d9}\u{5ea}",
            // Arabic with all its vowels.
            "\u{627}\u{644}\u{644}\u{651}\u{64e}\u{670}\u{647}\u{650} \u{645}\u{64f}\u{62d}\u{64e}\u{645}\u{651}\u{64e}\u{62f}\u{64c}",
            // Hindi, Tamil, Bengali and Thai.
            "\u{915}\u{94d}\u{937}\u{924}\u{94d}\u{930}\u{93f}\u{92f} \u{939}\u{93f}\u{928}\u{94d}\u{926}\u{940}",
            "\u{ba4}\u{bae}\u{bbf}\u{bb4}\u{bcd} \u{9ac}\u{9be}\u{982}\u{9b2}\u{9be}",
            "\u{e17}\u{e35}\u{e48}\u{e19}\u{e35}\u{e49}",
            // Korean in single letters.
            "\u{1112}\u{1161}\u{11ab}",
        ] {
            assert_eq!(visible(text), (text.to_owned(), 0));
        }
    }

    #[test]
    fn measures_ascii_by_character_count() {
        assert_eq!(width("hello"), 5);
    }

    #[test]
    fn measures_wide_cjk_as_two_cells() {
        assert_eq!(width("日本語"), 6);
    }

    #[test]
    fn measures_emoji_as_two_cells() {
        assert_eq!(width("🚀"), 2);
    }

    #[test]
    fn measures_combining_marks_as_a_single_cell() {
        // "e" followed by a combining acute accent.
        assert_eq!(width("e\u{0301}"), 1);
    }

    #[test]
    fn zero_width_graphemes_measure_what_ratatui_draws() {
        // ratatui appends a zero-width grapheme to the previous cell, so
        // counting it as a cell shifts everything after it — a table's right
        // border lands one column short of its neighbours.
        for text in ["\u{200B}", "\u{AD}", "\u{FEFF}", "\u{200E}", "\u{0301}", "a\u{AD}b"] {
            assert_eq!(
                width(text),
                ratatui::text::Line::raw(text).width(),
                "{}",
                text.escape_unicode()
            );
        }
    }

    #[test]
    fn terminal_stable_leaves_zwj_in_indic_conjuncts_alone() {
        for conjunct in ["\u{915}\u{94D}\u{200D}\u{937}", "\u{930}\u{94D}\u{200D}\u{92F}"] {
            for grapheme in conjunct.graphemes(true) {
                assert_eq!(terminal_stable(grapheme), grapheme);
            }
        }
    }

    #[test]
    fn invisible_and_bidi_formatting_is_stripped() {
        assert_eq!(strip_invisible("a\u{202E}b\u{2066}c\u{200B}d\u{FEFF}e"), "abcde");
        assert_eq!(strip_invisible("plain\nlines"), "plain\nlines");
    }

    #[test]
    fn sanitize_strips_osc_hyperlinks_without_leaving_their_payload() {
        assert_eq!(
            sanitize("\u{1b}]8;;https://example.com\u{7}link\u{1b}]8;;\u{1b}\\ done"),
            "link done"
        );
    }

    #[test]
    fn sanitize_strips_charset_and_c1_sequences() {
        assert_eq!(sanitize("\u{1b}(Bplain"), "plain");
        assert_eq!(sanitize("\u{9b}31mred\u{9b}0m"), "red");
        assert_eq!(sanitize("\u{1b}Ptmux;payload\u{1b}\\after"), "after");
    }

    #[test]
    fn expands_tabs_to_the_next_stop() {
        assert_eq!(expand_tabs("a\tb"), "a   b");
        assert_eq!(expand_tabs("ab\tc"), "ab  c");
        assert_eq!(expand_tabs("abc\td"), "abc d");
        assert_eq!(expand_tabs("abcd\te"), "abcd    e");
    }

    #[test]
    fn leaves_tab_free_text_untouched() {
        assert_eq!(expand_tabs("plain"), "plain");
    }

    #[test]
    fn wraps_at_word_boundaries() {
        assert_eq!(
            wrap("the quick brown fox", 10),
            vec!["the quick", "brown fox"]
        );
    }

    #[test]
    fn measures_a_zwj_emoji_sequence_as_one_cluster() {
        // Summing per-character widths would give 6; the terminal advances 2.
        assert_eq!(width("👨‍👩‍👧"), 2);
    }

    #[test]
    fn sanitize_strips_ansi_escape_sequences() {
        assert_eq!(sanitize("\u{1b}[31mred\u{1b}[0m"), "red");
    }

    #[test]
    fn sanitize_strips_a_screen_clearing_sequence() {
        assert_eq!(sanitize("before\u{1b}[2Jafter"), "beforeafter");
    }

    #[test]
    fn sanitize_expands_tabs_and_drops_carriage_returns() {
        assert_eq!(sanitize("a\tb\r\nc"), "a    b\nc");
    }

    #[test]
    fn sanitize_keeps_newlines_and_normal_text() {
        assert_eq!(sanitize("line one\nline two"), "line one\nline two");
    }

    #[test]
    fn sanitize_strips_bare_control_characters() {
        assert_eq!(sanitize("a\u{7}b\u{0}c"), "abc");
    }

    #[test]
    fn preformatted_wrap_preserves_runs_of_spaces() {
        assert_eq!(wrap_preformatted("a    b", 10), vec!["a    b"]);
    }

    #[test]
    fn preformatted_wrap_hard_breaks_at_the_budget() {
        assert_eq!(wrap_preformatted("abcdefgh", 3), vec!["abc", "def", "gh"]);
    }

    #[test]
    fn preformatted_wrap_never_splits_a_grapheme() {
        for line in wrap_preformatted("日本語日本語", 3) {
            assert!(width(&line) <= 3);
        }
    }

    #[test]
    fn wrap_never_exceeds_the_budget() {
        let text = "alpha beta gamma delta epsilon zeta eta theta";
        for budget in 1..40 {
            for line in wrap(text, budget) {
                assert!(
                    width(&line) <= budget,
                    "line {line:?} exceeds budget {budget}"
                );
            }
        }
    }

    #[test]
    fn hard_splits_a_word_longer_than_the_budget() {
        let lines = wrap("supercalifragilistic", 7);
        assert!(lines.iter().all(|l| width(l) <= 7));
        assert_eq!(lines.concat(), "supercalifragilistic");
    }

    #[test]
    fn hard_splits_wide_characters_without_straddling_a_cell() {
        let lines = wrap("日本語日本語日本語", 5);
        for line in &lines {
            assert!(width(line) <= 5, "{line:?} too wide");
        }
        assert_eq!(lines.concat(), "日本語日本語日本語");
    }

    #[test]
    fn wrapping_empty_text_yields_one_empty_line() {
        assert_eq!(wrap("", 10), vec![String::new()]);
    }

    #[test]
    fn wrapping_to_zero_width_yields_one_empty_line() {
        assert_eq!(wrap("anything", 0), vec![String::new()]);
    }

    #[test]
    fn does_not_start_a_wrapped_line_with_a_space() {
        for line in wrap("aaaa bbbb cccc dddd", 6) {
            assert!(!line.starts_with(' '), "line {line:?} starts with a space");
        }
    }

    #[test]
    fn truncates_with_an_ellipsis_within_budget() {
        assert_eq!(truncate_with_ellipsis("hello world", 8), "hello w…");
        assert_eq!(width(&truncate_with_ellipsis("hello world", 8)), 8);
    }

    #[test]
    fn does_not_truncate_text_that_already_fits() {
        assert_eq!(truncate_with_ellipsis("short", 10), "short");
    }

    #[test]
    fn truncation_respects_wide_character_cells() {
        let result = truncate_with_ellipsis("日本語日本語", 5);
        assert!(width(&result) <= 5);
        assert!(result.ends_with('…'));
    }

    #[test]
    fn truncates_to_a_single_ellipsis_at_width_one() {
        assert_eq!(truncate_with_ellipsis("hello", 1), "…");
    }

    #[test]
    fn truncates_to_nothing_at_width_zero() {
        assert_eq!(truncate_with_ellipsis("hello", 0), "");
    }

    #[test]
    fn plain_truncate_adds_no_marker() {
        assert_eq!(truncate("hello world", 5), "hello");
    }

    #[test]
    fn hanging_indent_pads_continuation_lines() {
        let lines = wrap_with_hanging_indent("alpha beta gamma delta", 12, 2);
        assert!(!lines[0].starts_with(' '));
        for line in &lines[1..] {
            assert!(line.starts_with("  "), "line {line:?} lacks the indent");
            assert!(width(line) <= 12);
        }
    }

    // ── Source-aware wrapping ──────────────────────────────────────────────

    #[test]
    fn mapped_wrap_texts_are_identical_to_wrap() {
        let inputs = [
            "",
            " ",
            "   leading and trailing   ",
            "a   b c",
            "the quick brown fox jumps over the lazy dog",
            "supercalifragilistic expialidocious",
            "日本語日本語日本語 https://example.com/some/long/path?q=1#f",
            "a\u{AD}b zero\u{200B}width 👨‍👩‍👧 e\u{0301}",
        ];
        for input in inputs {
            for budget in 0..24 {
                let mapped: Vec<String> =
                    wrap_mapped(input, budget).into_iter().map(|r| r.text).collect();
                assert_eq!(mapped, wrap(input, budget), "wrap {input:?} at {budget}");
                let mapped: Vec<String> = wrap_preformatted_mapped(input, budget)
                    .into_iter()
                    .map(|r| r.text)
                    .collect();
                assert_eq!(mapped, wrap_preformatted(input, budget), "pre {input:?} at {budget}");
            }
        }
    }

    #[test]
    fn a_hard_split_word_maps_each_row_contiguously_with_no_gap() {
        let text = "abcdefghijklmnopqrstu";
        let rows = wrap_mapped(text, 7);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].source_range(), Some(0..7));
        assert_eq!(rows[1].source_range(), Some(7..14));
        assert_eq!(rows[2].source_range(), Some(14..21));
        for row in &rows {
            assert_eq!(row.cells_for(0..text.len()), Some(0..7));
        }
    }

    #[test]
    fn repeated_spaces_map_each_word_to_its_true_source_bytes() {
        let text = "a   b c";
        let rows = wrap_mapped(text, 80);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].text, "a  b c");
        // "b" is source byte 4 but display byte 3; "c" is source 6, display 5.
        assert_eq!(rows[0].cells_for(4..5), Some(3..4));
        assert_eq!(rows[0].cells_for(6..7), Some(5..6));
        // A range spanning the collapsed run stays one range.
        assert_eq!(rows[0].cells_for(0..5), Some(0..4));
        // The space run itself maps to nothing.
        assert_eq!(rows[0].cells_for(1..4), None);
    }

    #[test]
    fn wide_glyphs_before_a_range_give_cell_coordinates() {
        let text = "日本 https://x.y";
        let start = text.find("https").unwrap();
        let rows = wrap_mapped(text, 80);
        assert_eq!(rows[0].cells_for(start..text.len()), Some(5..16));
        let rows = wrap_preformatted_mapped(text, 80);
        assert_eq!(rows[0].cells_for(start..text.len()), Some(5..16));
    }

    #[test]
    fn a_range_outside_a_row_maps_to_nothing() {
        let rows = wrap_mapped("alpha beta", 5);
        assert_eq!(rows[0].cells_for(6..10), None);
        assert_eq!(rows[1].cells_for(6..10), Some(0..4));
        assert_eq!(rows[1].cells_for(3..3), None);
    }

    #[test]
    fn offset_source_shifts_rows_wrapped_from_a_sub_slice() {
        let mut rows = wrap_mapped("beta", 10);
        rows[0].offset_source(6);
        assert_eq!(rows[0].source_range(), Some(6..10));
        assert_eq!(rows[0].cells_for(6..10), Some(0..4));
    }

    #[test]
    fn preformatted_rows_keep_spaces_as_source_pieces() {
        let rows = wrap_preformatted_mapped("ab  cdef", 4);
        assert_eq!(rows[0].source_range(), Some(0..4));
        assert_eq!(rows[1].source_range(), Some(4..8));
        assert_eq!(rows[1].cells_for(4..8), Some(0..4));
    }

    #[test]
    fn a_range_ending_inside_a_grapheme_covers_the_whole_cell() {
        // "e" + combining acute: a range covering only the base still owns the cell.
        let rows = wrap_mapped("xe\u{0301}y", 10);
        assert_eq!(rows[0].cells_for(1..2), Some(1..2));
    }
}
