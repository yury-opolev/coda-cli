//! A text that can be longer than its window. What counts is what was really on the screen: the place up to
//! which all of it was shown is a place in the text, so another width or height changes nothing about it, and
//! a page never begins behind it.

use coda_render::text;
use ratatui::text::Line;
use std::cell::Cell;

/// A row, and the place in the text where it ends. A place counts the characters that are no spaces, and the
/// ends of lines: each way to wrap the text has the same ones.
pub struct Row {
    pub line: Line<'static>,
    pub end: usize,
}

/// `text` in rows of `width`, and where each ends.
pub(super) fn rows_of(text: &str, width: usize) -> Vec<(String, usize)> {
    let mut rows = Vec::new();
    let mut end = 0;
    for line in text.split('\n') {
        for row in text::wrap(&text::expand_tabs(line), width.max(1)) {
            end += row.chars().filter(|c| *c != ' ').count();
            rows.push((row, end));
        }
        end += 1;
        if let Some(last) = rows.last_mut() {
            last.1 = end;
        }
    }
    rows
}

/// The place behind all of `text`.
pub(super) fn end_of(text: &str) -> usize {
    text.chars().filter(|c| !" \t\n".contains(*c)).count() + text.split('\n').count()
}

#[derive(Default, Clone)]
pub struct Reading {
    /// The first row that is shown. A page puts it back when there are no more rows.
    scroll: Cell<usize>,
    /// The rows of the last page.
    room: Cell<usize>,
    /// All before this place was on the screen.
    seen: Cell<usize>,
    /// Something else is drawn over it, so nobody reads it now.
    is_covered: Cell<bool>,
}

pub struct Page {
    pub lines: Vec<Line<'static>>,
    pub above: usize,
    pub below: usize,
}

impl Reading {
    /// The rows that the window shows now, at most `room`.
    pub fn page(&self, rows: Vec<Row>, room: usize) -> Page {
        self.room.set(room);
        let first_new = rows.iter().position(|row| row.end > self.seen.get()).unwrap_or(rows.len());
        let above = self.scroll.get().min(rows.len().saturating_sub(room)).min(first_new);
        self.scroll.set(above);
        let below = rows.len().saturating_sub(above + room);
        let shown: Vec<_> = rows.into_iter().skip(above).take(room).collect();
        if let Some(last) = shown.last() {
            self.saw(last.end);
        }
        Page { lines: shown.into_iter().map(|row| row.line).collect(), above, below }
    }

    pub fn covered(&self, is_covered: bool) {
        self.is_covered.set(is_covered);
    }

    pub fn is_covered(&self) -> bool {
        self.is_covered.get()
    }

    pub fn saw(&self, end: usize) {
        if !self.is_covered.get() {
            self.seen.set(self.seen.get().max(end));
        }
    }

    pub fn has_seen(&self, end: usize) -> bool {
        self.seen.get() >= end
    }

    pub fn scroll_by(&self, rows: usize, down: bool) {
        let (from, rows) = (self.scroll.get(), rows.min(self.room.get().max(1)));
        self.scroll.set(if down { from.saturating_add(rows) } else { from.saturating_sub(rows) });
    }

    /// The last row of a page is the first one of the next.
    pub fn turn_page(&self, down: bool) {
        self.scroll_by(self.room.get().saturating_sub(1).max(1), down);
    }

    pub fn to_the_start(&self) {
        self.scroll.set(0);
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_width_has_the_same_places() {
        let family = ['\u{1f468}', '\u{200d}', '\u{1f469}'].iter().collect::<String>();
        let text = format!("one  two\tthree\n\n{} \u{6f22}\u{5b57}\u{6f22}\u{5b57} {family} e\u{301}\n end ", "x".repeat(90));
        for width in 2..120 {
            assert_eq!(rows_of(&text, width).last().unwrap().1, end_of(&text), "{width}");
        }
        assert_eq!(rows_of("", 10), [(String::new(), 1)]);
        assert_eq!(end_of(""), 1);
    }
}
