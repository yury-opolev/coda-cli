//! An approval in the person's own turn: what the agent wants to do, all of it. One that fits into the window
//! is answered at once. Of a longer one the end must have been on the screen before it can be allowed.

use coda_render::text;
use coda_render::theme::{Role, Theme};
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use std::cell::Cell;

use super::reading::{end_of, rows_of, Reading, Row};
use crate::remote::requests::Shown;
use crate::state::PendingPrompt;

pub(super) struct Approval {
    shown: Shown,
    /// Only the start of the request is here.
    only_start: Option<String>,
    reading: Reading,
    /// The place behind the text and its notes. It is the same for each width.
    end: usize,
    /// The last frame showed a part of the text.
    is_long: Cell<bool>,
    /// Rows are below the last one of the window.
    has_more: Cell<bool>,
    /// The window has no room for the text.
    is_tiny: Cell<bool>,
    /// The person tried to allow it too early.
    is_refused: Cell<bool>,
}

impl Approval {
    /// `None`: a question, which has its own view.
    pub fn of(prompt: &PendingPrompt) -> Option<Self> {
        let text = match prompt {
            PendingPrompt::Permission { tool, preview } => format!("{tool}\n\n{preview}"),
            PendingPrompt::PlanApproval { plan } => plan.clone(),
            PendingPrompt::Question { .. } => return None,
        };
        let mut shown = Shown::of_engine(&text);
        shown.text.truncate(shown.text.trim_end_matches('\n').len());
        Some(Self {
            end: end_of(&shown.text) + 1,
            shown,
            only_start: None,
            reading: Reading::default(),
            is_long: Cell::new(false),
            has_more: Cell::new(false),
            is_tiny: Cell::new(false),
            is_refused: Cell::new(false),
        })
    }

    pub fn has_only_the_start(&mut self, note: Option<String>) {
        self.only_start = note;
    }

    pub fn can_only_be_denied(&self) -> bool {
        self.only_start.is_some()
    }

    /// Whether the person can allow it now. When not, the next frame says why.
    pub fn allows(&self) -> bool {
        let allows = self.reading.has_seen(self.end) && !self.is_tiny.get() && self.only_start.is_none();
        self.is_refused.set(!allows);
        allows
    }

    /// The last frame showed a part of it, and its end was not shown yet.
    pub fn hides_the_end(&self) -> bool {
        self.is_long.get() && !self.reading.has_seen(self.end)
    }

    /// Space turns the page then, and is no typing.
    pub fn has_more(&self) -> bool {
        self.has_more.get()
    }

    /// `false`: all of it is on the screen.
    pub fn scroll_by(&self, rows: usize, down: bool) -> bool {
        self.is_refused.set(false);
        self.reading.scroll_by(rows, down);
        self.is_long.get()
    }

    pub fn turn_page(&self, down: bool) {
        self.is_refused.set(false);
        self.reading.turn_page(down);
    }

    pub fn covered(&self, is_covered: bool) {
        self.reading.covered(is_covered);
    }

    pub fn reading(&self) -> Reading {
        self.reading.clone()
    }

    pub fn goes_on(&mut self, reading: Reading) {
        self.reading = reading;
    }

    fn notes(&self, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let notes = self.shown.notes().into_iter().chain(self.only_start.clone());
        let rows = notes.flat_map(|note| text::wrap(&note, width));
        rows.map(|row| Line::from(Span::styled(row, theme.style(Role::Notification)))).collect()
    }

    fn rows(&self, width: usize, theme: &Theme) -> Vec<Row> {
        let style = theme.style(Role::PromptText);
        let row = |(text, end)| Row { line: Line::from(Span::styled(text, style)), end };
        rows_of(&self.shown.text, width).into_iter().map(row).collect()
    }

    pub fn height(&self, width: usize, theme: &Theme) -> usize {
        let notes = self.notes(width, theme).len();
        self.rows(width, theme).len() + notes + usize::from(notes > 0)
    }

    pub fn render(&self, area: Rect, theme: &Theme) -> Vec<Line<'static>> {
        let (width, height) = (usize::from(area.width.max(1)), usize::from(area.height));
        let (mut rows, mut notes) = (self.rows(width, theme), self.notes(width, theme));
        if !notes.is_empty() {
            notes.insert(0, Line::default());
        }
        let end_of_text = self.end - 1;
        self.is_tiny.set(false);
        self.has_more.set(false);
        self.is_long.set(rows.len() + notes.len() > height);
        if !self.is_long.get() {
            self.reading.saw(self.end);
            return rows.into_iter().map(|row| row.line).chain(notes).collect();
        }
        let note = |text: &str| {
            let style = theme.style(Role::Notification);
            text::wrap(text, width).into_iter().map(|row| Line::from(Span::styled(row, style))).collect::<Vec<_>>()
        };
        // Room for the longest lines that can stand below the text, so that it does not jump.
        let most = note(&status(rows.len(), rows.len(), Some(rows.len()), true)).len();
        if !notes.is_empty() && notes.len() + most + 1 > height {
            // They scroll with the text, and must be seen too.
            rows.extend(notes.drain(..).map(|line| Row { line, end: end_of_text }));
            if let Some(last) = rows.last_mut() {
                last.end = self.end;
            }
        }
        let Some(room) = height.checked_sub(notes.len() + most).filter(|room| *room > 0) else {
            self.is_tiny.set(true);
            return note("Make this window larger to read and allow this.").into_iter().take(height).collect();
        };
        let ends: Vec<_> = rows.iter().map(|row| row.end).collect();
        let page = self.reading.page(rows, room);
        if ends.last().is_some_and(|last| *last == end_of_text && self.reading.has_seen(*last)) {
            self.reading.saw(self.end);
        }
        self.has_more.set(page.below > 0);
        let hidden = ends.iter().filter(|end| !self.reading.has_seen(**end)).count();
        let status = note(&status(page.above, page.below, (hidden > 0).then_some(hidden), self.is_refused.get()));
        page.lines.into_iter().chain(notes).chain(status).collect()
    }
}

/// Where the window stands in the text, and what the person can do. `hidden`: so many rows were not shown yet.
fn status(above: usize, below: usize, hidden: Option<usize>, is_refused: bool) -> String {
    let space = if below > 0 { "Space, " } else { "" };
    let place = format!("{above} rows above, {below} rows below. {space}PgDn and PgUp scroll.");
    match hidden {
        None => place,
        Some(hidden) if is_refused => format!("{place} Nothing was approved: {hidden} rows were not shown yet."),
        Some(_) => format!("{place} You can allow it after you saw the end."),
    }
}
