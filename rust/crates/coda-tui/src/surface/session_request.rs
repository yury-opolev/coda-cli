//! The question about a request of another session.
//!
//! No turn waits for it, so the person can close it and go on: the request then waits. The text comes
//! from outside. Each of its rows has a bar before it, and nothing else has one, so the text cannot
//! look like the question or like a choice.
//!
//! It can open while the person looks elsewhere and types. So letters and digits are never an answer: the
//! first one gives the keyboard back, and what was typed goes to the message box. While nothing is chosen
//! this also holds for the keys that edit there and for Up, which recalls an older message.

use coda_render::text;
use coda_render::theme::{Role, Theme};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use std::cell::Cell;
use std::time::{Duration, Instant};

use super::reading::{rows_of, Page, Reading, Row};
use super::{Placement, Surface, SurfaceAction, SurfaceOutcome};
use crate::remote::requests::{Choice, Shown, CHOICES};
use crate::render::glyphs;

pub(super) const WHEEL_ROWS: usize = 3;
/// A key that comes sooner was meant for what was on the screen before. A letter that comes sooner after
/// another key is part of a word.
pub(super) const TOO_EARLY: Duration = Duration::from_millis(700);
/// A key that comes sooner after another one was pasted, or is held down: nobody types so fast.
pub(super) const TOO_FAST: Duration = Duration::from_millis(100);
/// A `v` that is older opened the text, and is no start of a word.
const WORD: Duration = Duration::from_secs(2);

/// How far the person read, for the next time that the question opens.
#[derive(Clone)]
pub struct Progress {
    reading: Reading,
    is_whole: bool,
    is_read: bool,
}

pub struct SessionRequestSurface {
    key: String,
    /// The line above the text.
    head: String,
    choices: &'static [(Choice, &'static str)],
    shown: Shown,
    /// Only the start of it is here, so it cannot be allowed.
    only_start: Option<String>,
    is_whole: bool,
    highlighted: Cell<Option<usize>>,
    /// "All" was chosen and waits for its confirmation.
    is_all: Cell<bool>,
    /// When it was drawn first. Before that nobody can have read it.
    drawn: Cell<Option<Instant>>,
    last_key: Cell<Option<Instant>>,
    is_covered: Cell<bool>,
    /// The letters since it opened, for the message box when it turns out that the person was typing.
    typed: String,
    /// When the last `v` opened or closed the whole text.
    last_v: Cell<Option<Instant>>,
    /// The end of the whole request was on the screen.
    is_read: Cell<bool>,
    /// The window has room for the question.
    has_room: Cell<bool>,
    reading: Reading,
}

impl SessionRequestSurface {
    pub fn new(key: String, shown: Shown) -> Self {
        let head = format!("Session {} asks:", shown.label);
        Self::with(key, head, &CHOICES, shown)
    }

    /// The same manner for another question.
    pub(super) fn with(key: String, head: String, choices: &'static [(Choice, &'static str)], shown: Shown) -> Self {
        Self {
            key,
            head,
            choices,
            shown,
            only_start: None,
            is_whole: false,
            highlighted: Cell::new(None),
            is_all: Cell::new(false),
            drawn: Cell::new(None),
            last_key: Cell::new(None),
            is_covered: Cell::new(false),
            typed: String::new(),
            last_v: Cell::new(None),
            is_read: Cell::new(false),
            has_room: Cell::new(false),
            reading: Reading::default(),
        }
    }

    pub fn progress(&self) -> Progress {
        Progress { reading: self.reading.clone(), is_whole: self.is_whole, is_read: self.is_read.get() }
    }

    pub fn goes_on(&mut self, from: Progress) {
        self.reading = from.reading;
        self.is_whole = from.is_whole;
        self.is_read.set(from.is_read);
    }

    pub(super) fn has_only_the_start(&mut self, note: Option<String>) {
        self.only_start = note;
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    /// Another window is over it. When that one is gone, the person sees this one anew.
    pub fn covered(&self, is_covered: bool) {
        if self.is_covered.replace(is_covered) != is_covered {
            self.highlighted.set(None);
            self.is_all.set(false);
            self.drawn.set(None);
        }
    }

    /// Whether the person can have meant this key for the question: it comes `pause` after the one before.
    fn is_meant(&self, key: KeyEvent, before: Option<Instant>, pause: Duration) -> bool {
        key.kind == KeyEventKind::Press && before.is_none_or(|before| before.elapsed() >= pause)
    }

    fn letter(&mut self, letter: char, is_meant_for_v: bool, is_meant: bool) -> SurfaceOutcome {
        if letter == 'y' && self.is_all.get() && is_meant {
            return self.answer(Choice::All);
        }
        self.forget_an_old_v();
        self.typed.push(letter);
        if letter == 'v' && is_meant_for_v {
            self.is_whole = !self.is_whole;
            self.reading.to_the_start();
            self.last_v.set(Some(Instant::now()));
            return SurfaceOutcome::Handled;
        }
        self.give_back(None)
    }

    fn forget_an_old_v(&mut self) {
        if self.last_v.get().is_some_and(|time| time.elapsed() >= WORD) {
            self.last_v.set(None);
            self.typed.clear();
        }
    }

    /// The person was typing: what they typed is for the message box, and `then` does its work there.
    fn give_back(&mut self, then: Option<KeyEvent>) -> SurfaceOutcome {
        self.forget_an_old_v();
        let text = std::mem::take(&mut self.typed);
        SurfaceOutcome::Emit(SurfaceAction::TypedOverSession { key: self.key.clone(), text, then })
    }

    #[cfg(test)]
    pub fn was_long_ago(&self) {
        let before = |time: Option<Instant>| time.and_then(|time| time.checked_sub(TOO_EARLY));
        self.drawn.set(before(self.drawn.get()));
        self.last_key.set(before(self.last_key.get()));
        self.last_v.set(before(self.last_v.get()));
    }

    fn move_to(&self, step: impl Fn(Option<usize>) -> Option<usize>) {
        if !self.is_all.get() {
            self.highlighted.set(step(self.highlighted.get()));
        }
    }

    fn confirm(&self) -> SurfaceOutcome {
        match self.highlighted.get().map(|at| self.choices[at].0) {
            Some(Choice::Once | Choice::All) if !self.is_read.get() || !self.has_room.get() || self.only_start.is_some() => {}
            Some(Choice::All) => self.is_all.set(true),
            Some(choice) => return self.answer(choice),
            None => {}
        }
        SurfaceOutcome::Handled
    }

    fn answer(&self, choice: Choice) -> SurfaceOutcome {
        SurfaceOutcome::Emit(SurfaceAction::AnswerSession { key: self.key.clone(), choice })
    }

    fn scroll_by(&self, rows: usize, down: bool) {
        self.reading.scroll_by(rows, down);
    }

    fn parts(&self, width: usize, theme: &Theme) -> Parts {
        let row = |text: String, role| Line::from(Span::styled(text, theme.style(role)));
        let head = text::wrap(&self.head, width).into_iter().map(|line| row(line, Role::PromptAccent)).collect();

        let (cut, missing) = if self.is_whole { (self.shown.text.as_str(), 0) } else { self.shown.cut() };
        let bar = |(line, end)| Row { line: row(format!("{} {line}", glyphs::RULE_VERTICAL), Role::PromptText), end };
        let mut theirs: Vec<_> = rows_of(cut, width.saturating_sub(2)).into_iter().map(bar).collect();
        if let Some(last) = theirs.last_mut().filter(|_| missing > 0) {
            // The line goes on there.
            last.end -= 1;
        }

        let mut notes = self.shown.notes();
        notes.extend(self.only_start.clone());
        if missing > 0 {
            notes.push(format!("{missing} more characters: press v to see all of it. {AFTER_THE_END}"));
        }
        let notes = notes.iter().flat_map(|note| text::wrap(note, width));
        let notes = notes.map(|line| row(line, Role::Notification)).collect();

        let foot = if self.is_all.get() {
            let lines = ALL.iter().flat_map(|line| text::wrap(line, width));
            lines.map(|line| row(line, Role::PromptAccent)).collect()
        } else {
            let choices = self.choices.iter().enumerate().map(|(index, (_, label))| {
                let is_highlighted = Some(index) == self.highlighted.get();
                let marker = if is_highlighted { glyphs::OPTION_MARKER } else { glyphs::OPTION_BLANK };
                let style = if is_highlighted {
                    theme.style(Role::CompletionSelectedText).bg(theme.fg(Role::CompletionSelectedBackground))
                } else {
                    theme.style(Role::CompletionNormal)
                };
                Line::from(Span::styled(format!("{marker}{label}"), style))
            });
            choices.collect()
        };
        Parts { head, theirs, notes, foot, is_cut: missing > 0 }
    }
}

/// The question, the text of the other session, what to know about it, and the choices.
struct Parts {
    head: Vec<Line<'static>>,
    theirs: Vec<Row>,
    notes: Vec<Line<'static>>,
    foot: Vec<Line<'static>>,
    is_cut: bool,
}

/// The longest choice with its marker.
const MIN_WIDTH: usize = 29;
const AFTER_THE_END: &str = "You can allow it after you saw the end.";
const ALL: [&str; 3] = [
    "Allow all from this session?",
    "This trusts everything that steers that session. Its requests then run here without a question.",
    "Press y to allow all, or Esc to go back.",
];

impl Surface for SessionRequestSurface {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn title(&self) -> String {
        "Another session asks".to_owned()
    }

    fn hints(&self) -> String {
        format!(
            "{} chooses  Enter answer  v see all  PgUp/PgDn scroll  Esc answer later",
            glyphs::ARROW_DOWN
        )
    }

    fn is_drawn_over(&self, is_covered: bool) {
        self.reading.covered(is_covered);
    }

    fn placement(&self) -> Placement {
        Placement::FitContent { preferred_width: 110 }
    }

    fn desired_size(&self, max_width: u16, theme: &Theme) -> (u16, u16) {
        let Parts { head, theirs, notes, foot, .. } = self.parts(usize::from(max_width.max(1)), theme);
        let rows = head.len() + theirs.len() + notes.len() + 1 + foot.len();
        (max_width, rows.min(usize::from(u16::MAX / 2)) as u16)
    }

    fn handle_key(&mut self, key: KeyEvent) -> SurfaceOutcome {
        // A chord is never an answer, and Ctrl+C still works.
        if key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) {
            return SurfaceOutcome::Ignored;
        }
        let before = self.last_key.replace(Some(Instant::now()));
        let is_early = self.drawn.get().is_none_or(|drawn| drawn.elapsed() < TOO_EARLY);
        let is_meant = !is_early && self.is_meant(key, before, TOO_FAST);
        if let KeyCode::Char(letter) = key.code {
            let is_meant_for_v = !is_early && self.is_meant(key, before, TOO_EARLY);
            return self.letter(letter, is_meant_for_v, is_meant);
        }
        // From here on the person uses the question: a `v` before was meant for it.
        if matches!(key.code, KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown) {
            self.typed.clear();
        }
        let is_held = !self.is_meant(key, before, TOO_FAST);
        let is_chosen = self.highlighted.get().is_some();
        match key.code {
            KeyCode::Up if !is_chosen && !is_held => return self.give_back(Some(key)),
            KeyCode::Backspace | KeyCode::Delete | KeyCode::Home | KeyCode::End | KeyCode::Left | KeyCode::Right
            | KeyCode::Tab | KeyCode::BackTab
                if !is_chosen =>
            {
                return self.give_back(Some(key));
            }
            _ if is_early => {}
            KeyCode::Esc if !is_meant => {}
            KeyCode::Esc if self.is_all.replace(false) => {}
            KeyCode::Esc => return self.answer(Choice::Later),
            KeyCode::Enter if is_meant && key.modifiers.is_empty() => return self.confirm(),
            KeyCode::Up if is_meant => self.move_to(|at| at?.checked_sub(1)),
            KeyCode::Down if is_meant => self.move_to(|at| Some(at.map_or(0, |at| (at + 1).min(self.choices.len() - 1)))),
            KeyCode::PageUp => self.reading.turn_page(false),
            KeyCode::PageDown => self.reading.turn_page(true),
            _ => {}
        }
        SurfaceOutcome::Handled
    }

    fn handle_mouse(&mut self, event: MouseEvent, _content: Rect) -> SurfaceOutcome {
        match event.kind {
            MouseEventKind::ScrollUp => self.scroll_by(WHEEL_ROWS, false),
            MouseEventKind::ScrollDown => self.scroll_by(WHEEL_ROWS, true),
            _ => return SurfaceOutcome::Ignored,
        }
        self.typed.clear();
        SurfaceOutcome::Handled
    }

    /// Only the text scrolls, or all but the choices when the window is small. A row says what is hidden.
    fn render(&self, area: Rect, theme: &Theme) -> Vec<Line<'static>> {
        if !self.reading.is_covered() {
            self.drawn.set(self.drawn.get().or_else(|| Some(Instant::now())));
        }
        let (width, height) = (usize::from(area.width.max(1)), usize::from(area.height));
        let Parts { mut head, mut theirs, mut notes, foot, is_cut } = self.parts(width, theme);
        let note = |text: &str| Line::from(Span::styled(text.to_owned(), theme.style(Role::Notification)));
        let is_wide = width >= MIN_WIDTH;
        self.has_room.set(true);
        let end = theirs.last().map_or(0, |row| row.end);
        if is_wide && head.len() + theirs.len() + notes.len() + 1 + foot.len() <= height {
            self.reading.to_the_start();
            self.reading.saw(end);
            self.is_read.set(self.is_read.get() || (self.reading.has_seen(end) && !is_cut));
            let theirs = theirs.into_iter().map(|row| row.line).collect();
            return [head, theirs, notes, vec![Line::default()], foot].concat();
        }
        // One row for the text, and one that says what is hidden.
        let scrolls_all = head.len() + notes.len() + foot.len() + 2 > height;
        if scrolls_all {
            let around = |lines: &mut Vec<Line<'static>>, end| {
                lines.drain(..).map(|line| Row { line, end }).collect::<Vec<_>>()
            };
            let before = around(&mut head, 0);
            let after = around(&mut notes, end);
            theirs = before.into_iter().chain(theirs).chain(after).collect();
        }
        let Some(room) = height.checked_sub(head.len() + notes.len() + foot.len() + 1).filter(|room| *room > 0 && is_wide)
        else {
            self.has_room.set(false);
            let text = "Make this window larger to read and answer the request.";
            return text::wrap(text, width).iter().map(|line| note(line)).take(height).collect();
        };
        let Page { lines: shown, above, below } = self.reading.page(theirs, room);
        // The notes belong to what must be seen.
        let is_end = !self.reading.is_covered() && self.reading.has_seen(end) && (below == 0 || !scrolls_all);
        self.is_read.set(self.is_read.get() || (is_end && !is_cut));
        let mut hidden = format!("{above} rows above, {below} rows below.");
        if !self.is_read.get() && !is_cut {
            hidden = format!("{hidden} {AFTER_THE_END}");
        }
        [head, shown, notes, vec![note(&text::truncate_with_ellipsis(&hidden, width))], foot].concat()
    }
}

#[cfg(test)]
mod tests {
    use coda_proto::messages::PromptSender;

    use super::*;

    fn surface(text: &str) -> SessionRequestSurface {
        let sender = PromptSender { handle: "shop".into(), title: "Shop".into(), is_session: true, approvals_off: false };
        SessionRequestSurface::new("k".into(), Shown::of(&sender, text, &[], false))
    }

    fn rows(surface: &SessionRequestSurface, width: u16, height: u16) -> Vec<String> {
        let lines = surface.render(Rect::new(0, 0, width, height), &Theme::default());
        lines.iter().map(|line| line.spans.iter().map(|span| span.content.to_string()).collect()).collect()
    }

    fn choice(outcome: SurfaceOutcome) -> Option<Choice> {
        match outcome {
            SurfaceOutcome::Emit(SurfaceAction::AnswerSession { choice, .. }) => Some(choice),
            _ => None,
        }
    }

    fn press_as(surface: &mut SessionRequestSurface, key: KeyEvent) -> Option<Choice> {
        rows(surface, 60, 20);
        choice(surface.handle_key(key))
    }

    fn press(surface: &mut SessionRequestSurface, code: KeyCode) -> Option<Choice> {
        rows(surface, 60, 20);
        surface.was_long_ago();
        press_as(surface, KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn typed(outcome: SurfaceOutcome) -> Option<String> {
        match outcome {
            SurfaceOutcome::Emit(SurfaceAction::TypedOverSession { text, .. }) => Some(text),
            _ => None,
        }
    }

    const PLAIN: KeyModifiers = KeyModifiers::NONE;

    #[test]
    fn a_choice_needs_the_arrows_and_enter_and_a_chord_is_none() {
        let mut asked = surface("do it");
        assert_eq!(press(&mut asked, KeyCode::Enter), None, "nothing is chosen yet");
        assert_eq!(press(&mut asked, KeyCode::Down), None);
        assert_eq!(press(&mut asked, KeyCode::Enter), Some(Choice::Once));
        for _ in 0..5 {
            press(&mut asked, KeyCode::Down);
        }
        assert_eq!(press(&mut asked, KeyCode::Enter), Some(Choice::Refuse));
        assert_eq!(press(&mut asked, KeyCode::Esc), Some(Choice::Later));
        for (code, modifiers) in [(KeyCode::Enter, KeyModifiers::CONTROL), (KeyCode::Enter, KeyModifiers::SHIFT)] {
            asked.was_long_ago();
            assert_eq!(press_as(&mut asked, KeyEvent::new(code, modifiers)), None);
        }
    }

    #[test]
    fn all_needs_a_second_confirmation() {
        let mut asked = surface("do it");
        press(&mut asked, KeyCode::Down);
        press(&mut asked, KeyCode::Down);
        for _ in 0..2 {
            assert_eq!(press(&mut asked, KeyCode::Enter), None);
            assert!(rows(&asked, 100, 20).iter().any(|row| row.contains("Press y")), "{:?}", rows(&asked, 100, 20));
            assert_eq!(press(&mut asked, KeyCode::Enter), None);
            assert_eq!(press(&mut asked, KeyCode::Esc), None, "back to the choices");
        }
        press(&mut asked, KeyCode::Enter);
        assert_eq!(press(&mut asked, KeyCode::Char('y')), Some(Choice::All));
    }

    /// Each word was on the screen before a yes counts, also over changes of the window and keys that come
    /// faster than the screen.
    #[test]
    fn what_was_shown_counts_over_changes_of_the_window() {
        let text = (0..400).map(|word| format!("word{word:03}")).collect::<Vec<_>>().join(" ");
        let mut asked = surface(&text);
        asked.is_whole = true;
        let mut seen = rows(&asked, 60, 20).join(" ");
        asked.was_long_ago();
        asked.handle_key(KeyEvent::new(KeyCode::Down, PLAIN));
        for step in 0..200 {
            let (width, height) = if step % 2 == 0 { (90, 20) } else { (40, 16) };
            seen += &rows(&asked, width, height).join(" ");
            if asked.is_read.get() {
                break;
            }
            for _ in 0..3 {
                asked.handle_key(KeyEvent::new(KeyCode::PageDown, PLAIN));
            }
        }
        assert!(asked.is_read.get());
        let missing: Vec<_> = (0..400).filter(|word| !seen.contains(&format!("word{word:03}"))).collect();
        assert!(missing.is_empty(), "{missing:?}");
    }

    #[test]
    fn a_question_below_another_window_is_not_read() {
        use crate::surface::stack::SurfaceStack;
        let theme = Theme::default();
        let text = (0..60).map(|line| format!("line {line}")).collect::<Vec<_>>().join("\n");
        let mut asked = surface(&text);
        asked.is_whole = true;
        let mut stack = SurfaceStack::default();
        stack.push(Box::new(asked));
        stack.render(Rect::new(0, 0, 80, 20), &theme);
        let is_read = |stack: &SurfaceStack| stack.top().unwrap().as_any().downcast_ref::<SessionRequestSurface>().unwrap().is_read.get();
        stack.push(Box::new(super::super::settings::SettingsSurface::new(&crate::config::Settings::empty_at("x".into()))));
        // The window grows, so all of it would fit.
        stack.render(Rect::new(0, 0, 80, 100), &theme);
        stack.pop();
        assert!(!is_read(&stack));
        stack.render(Rect::new(0, 0, 80, 100), &theme);
        assert!(is_read(&stack));
    }

    #[test]
    fn a_page_is_the_height_of_the_text_less_one_row() {
        let text = (0..90).map(|line| format!("line {line}")).collect::<Vec<_>>().join("\n");
        let mut asked = surface(&text);
        asked.is_whole = true;
        let theirs = |asked: &SessionRequestSurface| {
            rows(asked, 60, 40).into_iter().filter(|row| row.contains("line ")).collect::<Vec<_>>()
        };
        let first = theirs(&asked);
        assert!(first.len() > 20);
        asked.was_long_ago();
        asked.handle_key(KeyEvent::new(KeyCode::PageDown, PLAIN));
        assert_eq!(theirs(&asked)[0], *first.last().unwrap());
    }

    #[test]
    fn early_and_held_keys_are_no_answer() {
        // Before the question was drawn, and just after it.
        let mut asked = surface("do it");
        assert!(choice(asked.handle_key(KeyEvent::new(KeyCode::Esc, PLAIN))).is_none());
        for code in [KeyCode::Down, KeyCode::Enter, KeyCode::Down, KeyCode::Enter] {
            assert_eq!(press_as(&mut asked, KeyEvent::new(code, PLAIN)), None);
        }
        assert_eq!(asked.highlighted.get(), None);
        press(&mut asked, KeyCode::Down);
        assert_eq!(press_as(&mut asked, KeyEvent::new(KeyCode::Enter, PLAIN)), None, "at once after another key");
        asked.was_long_ago();
        let held = KeyEvent::new_with_kind(KeyCode::Enter, PLAIN, crossterm::event::KeyEventKind::Repeat);
        assert_eq!(press_as(&mut asked, held), None);
    }

    #[test]
    fn every_other_letter_is_typing_and_v_only_after_a_pause_is_not() {
        let key = |letter| KeyEvent::new(KeyCode::Char(letter), PLAIN);
        for letter in ['1', '2', '3', 'y', 'V', ' ', 'x'] {
            let mut asked = surface("do it");
            rows(&asked, 60, 20);
            asked.was_long_ago();
            assert_eq!(typed(asked.handle_key(key(letter))), Some(letter.to_string()));
        }
        let mut asked = surface("do it");
        rows(&asked, 60, 20);
        assert_eq!(typed(asked.handle_key(key('v'))).as_deref(), Some("v"), "too early for the question");

        let mut asked = surface("do it");
        rows(&asked, 60, 20);
        asked.was_long_ago();
        assert!(typed(asked.handle_key(key('v'))).is_none() && asked.is_whole);
        // Also after a long time.
        asked.was_long_ago();
        assert_eq!(typed(asked.handle_key(key('2'))).as_deref(), Some("v2"));
    }

    fn gives_back(outcome: SurfaceOutcome) -> Option<(String, Option<KeyCode>)> {
        match outcome {
            SurfaceOutcome::Emit(SurfaceAction::TypedOverSession { text, then, .. }) => {
                Some((text, then.map(|key| key.code)))
            }
            _ => None,
        }
    }

    /// A question that was read, and no key came for a while.
    fn read(asked: &SessionRequestSurface) {
        rows(asked, 60, 20);
        asked.was_long_ago();
    }

    #[test]
    fn only_down_starts_a_choice_and_up_can_end_it() {
        let mut asked = surface("do it");
        for code in [KeyCode::Down, KeyCode::Down, KeyCode::Up, KeyCode::Up] {
            assert_eq!(press(&mut asked, code), None);
        }
        assert_eq!(asked.highlighted.get(), None);
        assert_eq!(press(&mut asked, KeyCode::Enter), None);
        read(&asked);
        let given = gives_back(asked.handle_key(KeyEvent::new(KeyCode::Up, PLAIN)));
        assert_eq!(given, Some((String::new(), Some(KeyCode::Up))));
    }

    #[test]
    fn arrows_of_a_held_key_count_for_nothing() {
        for code in [KeyCode::Up, KeyCode::Down] {
            // A console names the repeat, or sends the same key again and again.
            let mut asked = surface("do it");
            read(&asked);
            let held = KeyEvent::new_with_kind(code, PLAIN, crossterm::event::KeyEventKind::Repeat);
            for _ in 0..3 {
                assert!(gives_back(asked.handle_key(held)).is_none());
                asked.was_long_ago();
            }
            assert_eq!(asked.highlighted.get(), None, "{code:?}");
            press(&mut asked, KeyCode::Down);
            for _ in 0..5 {
                assert!(gives_back(asked.handle_key(KeyEvent::new(code, PLAIN))).is_none());
            }
            assert_eq!(asked.highlighted.get(), Some(0), "{code:?}");
        }
    }

    #[test]
    fn a_v_that_opened_the_text_is_soon_no_typed_text() {
        let key = |code| KeyEvent::new(code, PLAIN);
        let wheel = MouseEvent { kind: MouseEventKind::ScrollDown, column: 0, row: 0, modifiers: PLAIN };
        let opened = || {
            let mut asked = surface("do it");
            read(&asked);
            asked.handle_key(key(KeyCode::Char('v')));
            read(&asked);
            asked
        };
        let hello = |mut asked: SessionRequestSurface| gives_back(asked.handle_key(key(KeyCode::Char('h')))).unwrap().0;
        assert_eq!(hello(opened()), "vh");
        for code in [KeyCode::PageDown, KeyCode::PageUp, KeyCode::Down] {
            let mut asked = opened();
            asked.handle_key(key(code));
            assert_eq!(hello(asked), "h", "{code:?}");
        }
        let mut asked = opened();
        asked.handle_mouse(wheel, Rect::new(0, 0, 60, 20));
        assert_eq!(hello(asked), "h");
        let asked = opened();
        asked.was_long_ago();
        asked.was_long_ago();
        assert_eq!(hello(asked), "h", "two seconds later");
        let mut asked = opened();
        assert_eq!(gives_back(asked.handle_key(key(KeyCode::Up))), Some((String::new(), Some(KeyCode::Up))));
    }

    #[test]
    fn it_says_how_many_rows_are_hidden_and_allows_only_after_the_end() {
        let text = (0..11).map(|line| format!("line {line}")).collect::<Vec<_>>().join("\n");
        let press_in = |asked: &mut SessionRequestSurface, height, code| {
            rows(asked, 60, height);
            asked.was_long_ago();
            choice(asked.handle_key(KeyEvent::new(code, PLAIN)))
        };
        for height in 6..=12 {
            let mut asked = surface(&text);
            let first = rows(&asked, 60, height);
            assert_eq!(first.len(), usize::from(height), "{first:?}");
            assert!(first.iter().any(|row| row.contains("0 rows above, ")), "{first:?}");
            assert!(first.last().unwrap().contains("  Refuse"), "{first:?}");
            press_in(&mut asked, height, KeyCode::Down);
            assert_eq!(press_in(&mut asked, height, KeyCode::Enter), None, "{height}");
            // Each row is shown on the way to the end.
            let mut seen = first;
            for _ in 0..20 {
                press_in(&mut asked, height, KeyCode::PageDown);
                seen.extend(rows(&asked, 60, height));
            }
            for line in 0..11 {
                assert!(seen.iter().any(|row| row.ends_with(&format!("line {line}"))), "{height} {line}");
            }
            assert!(seen.last().unwrap().contains("Refuse") && seen.iter().any(|row| row.contains(" above, 0 rows below")));
            press_in(&mut asked, height, KeyCode::PageUp);
            assert_eq!(press_in(&mut asked, height, KeyCode::Enter), Some(Choice::Once), "{height}");
        }
        // Refusing needs no reading.
        let mut asked = surface(&text);
        for _ in 0..3 {
            press_in(&mut asked, 8, KeyCode::Down);
        }
        assert_eq!(press_in(&mut asked, 8, KeyCode::Enter), Some(Choice::Refuse));
        // All of it fits: nothing to say.
        assert!(!rows(&surface(&text), 60, 30).iter().any(|row| row.contains("rows above")));
    }

    #[test]
    fn a_text_that_is_cut_was_not_seen_and_a_tiny_window_allows_nothing() {
        let mut asked = surface(&"word ".repeat(200));
        press(&mut asked, KeyCode::Down);
        assert_eq!(press(&mut asked, KeyCode::Enter), None);
        assert!(rows(&asked, 60, 40).iter().any(|row| row.contains("press v")));
        rows(&asked, 60, 40);
        asked.was_long_ago();
        asked.handle_key(KeyEvent::new(KeyCode::Char('v'), PLAIN));
        rows(&asked, 60, 40);
        assert_eq!(press(&mut asked, KeyCode::Enter), Some(Choice::Once));

        for (width, height) in [(60, 3), (60, 1), (20, 20)] {
            let mut asked = surface("a");
            for code in [KeyCode::Down, KeyCode::Enter] {
                let shown = rows(&asked, width, height).join(" ");
                assert!(shown.contains("larger") || height == 1, "{shown}");
                asked.was_long_ago();
                assert!(choice(asked.handle_key(KeyEvent::new(code, PLAIN))).is_none());
            }
        }
    }

    #[test]
    fn rows_that_the_text_wraps_into_have_the_bar_too() {
        let text = format!("{}   Allow once", "x ".repeat(19));
        let shown = rows(&surface(&text), 40, 40);
        let own: Vec<_> = shown.iter().filter(|row| !row.starts_with(glyphs::RULE_VERTICAL)).collect();
        assert_eq!(own.iter().filter(|row| row.contains("Allow once")).count(), 1, "{shown:?}");
        assert!(shown.iter().all(|row| text::width(row) <= 40), "{shown:?}");
    }
}
