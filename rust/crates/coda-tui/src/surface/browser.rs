//! The browser surface: a filterable table with an optional detail view.
//!
//! Wraps the existing [`Browser`] rather than reimplementing it. `Browser`
//! already does columns, filtering, selection, paging, a detail view and extra
//! per-browser keys, and it is well covered by tests — it *is* the table
//! control this phase needed. Rewriting eight working browsers onto a second,
//! identical widget would have been churn with a real chance of regression and
//! nothing to show for it.
//!
//! What this adds is the part that was missing: browsers now live on the same
//! stack as prompts and forms, with one key path and one render path, so an
//! engine prompt outranks a browser because it is `Exclusive` rather than
//! because of the order of two `if` statements.

use super::{Surface, SurfaceAction, SurfaceOutcome};
use crate::overlay::{Browser, Intent, View};
use coda_render::text;
use coda_render::theme::{Role, Theme};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use std::cell::Cell;

/// Which browser is open, so the host knows what an action refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserKind {
    Models,
    Schedules,
    Skills,
    Plugins,
    Hooks,
    Mcp,
    Tasks,
    Sessions,
}

/// What a row's keys do, supplied when the browser is built.
///
/// Carried by the surface rather than looked up by kind in the host. A browser
/// that knows its own actions can be added in one place and cannot be *half*
/// added by forgetting one of several matches — a failure that is invisible
/// until someone presses the key and nothing happens.
#[derive(Default)]
pub struct RowActions {
    /// Enter on a row.
    pub activate: Option<Box<dyn Fn(&str) -> SurfaceAction>>,
    /// Space on a row.
    pub toggle: Option<Box<dyn Fn(&str) -> SurfaceAction>>,
    /// Per-browser keys acting on the selected row, such as `d` to delete.
    pub keys: Vec<(char, Box<dyn Fn(&str) -> SurfaceAction>)>,
    /// Per-browser keys acting on the browser rather than a row, such as `n`
    /// to add a server.
    pub bare_keys: Vec<(char, Box<dyn Fn() -> SurfaceAction>)>,
    pub horizontal: Option<Box<dyn Fn(&str, i32) -> SurfaceAction>>,
}

impl RowActions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn on_activate(mut self, f: impl Fn(&str) -> SurfaceAction + 'static) -> Self {
        self.activate = Some(Box::new(f));
        self
    }

    pub fn on_toggle(mut self, f: impl Fn(&str) -> SurfaceAction + 'static) -> Self {
        self.toggle = Some(Box::new(f));
        self
    }

    pub fn on_horizontal(mut self, f: impl Fn(&str, i32) -> SurfaceAction + 'static) -> Self {
        self.horizontal = Some(Box::new(f));
        self
    }

    /// A key acting on the selected row. Does nothing when nothing is selected.
    pub fn on_key(mut self, key: char, f: impl Fn(&str) -> SurfaceAction + 'static) -> Self {
        self.keys.push((key, Box::new(f)));
        self
    }

    /// A key acting on the browser rather than on a row.
    ///
    /// Separate from [`on_key`] because the two differ precisely when the list
    /// is empty, and both directions are bugs. "Add a server" that needs a row
    /// is dead on a project with no servers — the first time anyone reaches
    /// for it. "Delete" that runs without a row deletes the id `""`.
    ///
    /// [`on_key`]: RowActions::on_key
    pub fn on_bare_key(mut self, key: char, f: impl Fn() -> SurfaceAction + 'static) -> Self {
        self.bare_keys.push((key, Box::new(f)));
        self
    }

    fn for_intent(&self, intent: &Intent) -> Option<SurfaceAction> {
        match intent {
            Intent::Activate(id) => self.activate.as_ref().map(|f| f(id)),
            Intent::Toggle(id) => self.toggle.as_ref().map(|f| f(id)),
            // A row-independent key first: it is the one that must still work
            // with the list empty, which is when `id` is `None`.
            Intent::Key(c, id) => self
                .bare_keys
                .iter()
                .find(|(key, _)| key == c)
                .map(|(_, f)| f())
                .or_else(|| {
                    let id = id.as_deref()?;
                    self.keys
                        .iter()
                        .find(|(key, _)| key == c)
                        .map(|(_, f)| f(id))
                }),
            // `Delete` is the physical Del key, an alias for whatever `d`
            // does. Without this it fell through to the host and was dropped,
            // so Del quietly stopped deleting.
            Intent::Delete(id) => self
                .keys
                .iter()
                .find(|(key, _)| *key == 'd')
                .map(|(_, f)| f(id)),
            _ => None,
        }
    }

    /// Every key this set claims, row-dependent or not.
    fn declared_keys(&self) -> Vec<char> {
        self.keys
            .iter()
            .map(|(k, _)| *k)
            .chain(self.bare_keys.iter().map(|(k, _)| *k))
            .collect()
    }
}

impl std::fmt::Debug for RowActions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RowActions")
            .field("activate", &self.activate.is_some())
            .field("toggle", &self.toggle.is_some())
            .field("horizontal", &self.horizontal.is_some())
            .field("keys", &self.declared_keys())
            .finish()
    }
}

/// Minimum content rows of the `/tasks` list, so a list of a few tasks (or
/// none) does not look cramped.
const TASKS_MIN_LIST_ROWS: u16 = 8;

pub struct BrowserSurface {
    browser: Browser,
    kind: BrowserKind,
    actions: RowActions,
    /// The last detail viewport's wrapped-row limit, not its natural size.
    detail_limit: Cell<Option<usize>>,
}

impl BrowserSurface {
    pub fn new(kind: BrowserKind, browser: Browser) -> Self {
        Self {
            browser,
            kind,
            actions: RowActions::default(),
            detail_limit: Cell::new(None),
        }
    }

    /// Attaches the actions this browser's rows raise.
    ///
    /// Registers each action's key on the browser too. Without that, a key
    /// with an action but no registration is swallowed before it ever reaches
    /// the surface — the action would exist and never fire, which is the
    /// half-added failure this whole arrangement is meant to prevent.
    pub fn with_actions(mut self, actions: RowActions) -> Self {
        self.browser.add_extra_keys(&actions.declared_keys());
        self.actions = actions;
        self
    }

    pub fn kind(&self) -> BrowserKind {
        self.kind
    }

    pub fn browser(&self) -> &Browser {
        &self.browser
    }

    pub fn browser_mut(&mut self) -> &mut Browser {
        &mut self.browser
    }

    /// Every detail row laid out at `width`, before the viewport is applied.
    fn wrapped_detail(&self, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let style = theme.style(Role::ComposerText);
        crate::detail::layout(
            self.browser.detail_lines(),
            self.browser.detail_formats(),
            width,
        )
        .into_iter()
        .map(|row| Line::from(Span::styled(row, style)))
        .collect()
    }
}

impl Surface for BrowserSurface {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn title(&self) -> String {
        self.browser.title().to_string()
    }

    fn hints(&self) -> String {
        // The status row and the key list share one line. A filter being typed
        // outranks both: it is what the user is doing right now.
        //
        // The old three-row layout had a dedicated status row; folding it in
        // here keeps `set_status` visible rather than writing to something
        // nothing renders, which is what happened when the row was dropped.
        if let Some(filter) = self.browser.filter_text() {
            return format!("/{filter}");
        }
        let status = self.browser.status();
        if status.is_empty() {
            self.browser.footer().to_string()
        } else {
            format!("{status}    {}", self.browser.footer())
        }
    }

    fn placement(&self) -> super::Placement {
        if self.kind == BrowserKind::Tasks {
            return super::Placement::FitContent { preferred_width: u16::MAX };
        }
        // Browsers are tables; they earn more of the screen than a short form.
        super::Placement::Modal {
            width_pct: 90,
            height_pct: 85,
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> SurfaceOutcome {
        if key.kind != KeyEventKind::Release && key.modifiers == KeyModifiers::NONE
            && self.browser.view() == View::List && !self.browser.is_filtering()
        {
            let direction = match key.code {
                KeyCode::Left => Some(-1),
                KeyCode::Right => Some(1),
                _ => None,
            };
            if let (Some(direction), Some(action)) = (direction, &self.actions.horizontal) {
                return match self.browser.selected_id() {
                    Some(id) => SurfaceOutcome::Emit(action(id, direction)),
                    None => SurfaceOutcome::Handled,
                };
            }
        }
        // The limit is in wrapped rows, as rendered, so the tail of a long
        // final line is reachable in every browser.
        let intent = self
            .browser
            .handle_with_detail_limit(key, self.detail_limit.get());
        match intent {
            Intent::Redraw => SurfaceOutcome::Handled,
            Intent::Ignored => SurfaceOutcome::Ignored,
            Intent::Close => SurfaceOutcome::Close,
            // A configured action wins: the browser knows what its own rows
            // do. Anything it has no action for still reaches the host, so a
            // browser part-way through being converted keeps working.
            ref other => match self.actions.for_intent(other) {
                Some(action) => SurfaceOutcome::Emit(action),
                None => SurfaceOutcome::Emit(SurfaceAction::Browser {
                    kind: self.kind,
                    intent,
                }),
            },
        }
    }

    fn desired_size(&self, max_width: u16, theme: &Theme) -> (u16, u16) {
        let probe = Rect::new(0, 0, max_width.max(1), u16::MAX / 2);
        let natural = if self.browser.view() == View::Detail {
            // Measure all wrapped rows without a render, which would record
            // this probe's viewport as the scroll limit.
            self.wrapped_detail(probe.width as usize, theme)
                .len()
                .min(u16::MAX as usize) as u16
        } else {
            self.render(probe, theme).len() as u16
        };
        // A short `/tasks` list gets a little room; a long one is exactly as
        // tall as its rows. The stack clamps either to the terminal.
        let height = if self.kind == BrowserKind::Tasks && self.browser.view() == View::List {
            natural.max(TASKS_MIN_LIST_ROWS)
        } else {
            natural
        };
        (max_width, height)
    }

    fn render(&self, area: Rect, theme: &Theme) -> Vec<Line<'static>> {
        let width = area.width.max(1) as usize;
        let height = area.height as usize;
        if height == 0 {
            return Vec::new();
        }

        let mut lines: Vec<Line<'static>> = Vec::new();

        match self.browser.view() {
            View::Detail => {
                let wrapped = self.wrapped_detail(width, theme);
                let last = wrapped.len().saturating_sub(height);
                self.detail_limit.set(Some(last));
                let scroll = self.browser.detail_scroll().min(last);
                lines.extend(wrapped.into_iter().skip(scroll).take(height));
            }
            View::List => {
                let items = self.browser.visible_items();
                // The column fitting lives on Browser and is already tested
                // there; duplicating it here would give two answers to the
                // same question and no way to notice when they diverged.
                let mut widths = self.browser.fit_columns(width);
                if self.kind == BrowserKind::Tasks {
                    let used = widths.iter().sum::<usize>() + widths.len().saturating_sub(1);
                    if let Some(description) = widths.last_mut() {
                        *description += width.saturating_sub(used);
                    }
                }

                let headings: Vec<String> = self
                    .browser
                    .columns()
                    .iter()
                    .enumerate()
                    .map(|(i, c)| {
                        let w = widths.get(i).copied().unwrap_or(0);
                        let text = text::truncate(c.header, w);
                        let pad = w.saturating_sub(text::width(&text));
                        format!("{text}{}", " ".repeat(pad))
                    })
                    .collect();
                lines.push(Line::from(Span::styled(
                    headings.join(" "),
                    theme.style(Role::Heading),
                )));

                // Paged so the selection stays visible: the header costs a row.
                let body = height.saturating_sub(1);
                let selected = self.browser.selected_index();
                let scroll = selected.saturating_sub(body.saturating_sub(1));

                for (offset, item) in items.iter().skip(scroll).take(body).enumerate() {
                    let is_selected = scroll + offset == selected;
                    let mut style = if is_selected {
                        theme
                            .style(Role::SelectionText)
                            .bg(theme.fg(Role::SelectionBackground))
                    } else if item.is_current {
                        theme.style(Role::Heading)
                    } else {
                        theme.style(Role::ComposerText)
                    };
                    if item.is_current {
                        style = style.add_modifier(ratatui::style::Modifier::BOLD);
                    }
                    lines.push(Line::from(Span::styled(
                        self.browser.format_columns(item, &widths),
                        style,
                    )));
                }

                if items.is_empty() {
                    let message = match self.browser.empty_message() {
                        Some(message) if self.browser.items().is_empty() => message,
                        _ => "Nothing to show.",
                    };
                    lines.push(Line::from(Span::styled(
                        message.to_string(),
                        theme.style(Role::Notification),
                    )));
                }
            }
        }

        lines.truncate(height);
        lines
    }
}



#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::{Column, Item};
    use crate::surface::stack::SurfaceStack;
    use crossterm::event::{KeyCode, KeyModifiers};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn surface() -> BrowserSurface {
        let mut browser = Browser::new(
            "Skills",
            vec![
                Column::new("Name", 24),
                Column::new("Summary", 40),
            ],
        )
        .with_footer("Enter select");
        browser.set_items(vec![
            Item::new("a", vec!["alpha".into(), "first".into()]),
            Item::new("b", vec!["beta".into(), "second".into()]),
            Item::new("c", vec!["gamma".into(), "third".into()]),
        ]);
        BrowserSurface::new(BrowserKind::Skills, browser)
    }

    #[test]
    fn tasks_use_spare_width_for_the_description() {
        let description = "a task description that is longer than forty-four cells and should remain visible";
        let mut browser = Browser::new("Tasks", vec![
            Column::new("", 1),
            Column::new("id", 16),
            Column::new("status", 10),
            Column::new("kind", 10),
            Column::new("description", 44),
        ]);
        browser.set_items(vec![Item::new("task", vec![
            "*".into(), "task".into(), "running".into(), "agent".into(), description.into(),
        ])]);
        let s = BrowserSurface::new(BrowserKind::Tasks, browser);
        let lines = s.render(Rect::new(0, 0, 140, 5), &Theme::default());
        assert!(lines[1].to_string().contains(description));
        for width in [10, 40, 85, 140] {
            assert!(s.render(Rect::new(0, 0, width, 5), &Theme::default())
                .iter().all(|line| line.width() <= width as usize));
        }
    }

    #[test]
    fn tasks_fit_the_filtered_list_and_wrapped_details() {
        let mut s = surface();
        s.kind = BrowserKind::Tasks;
        let mut items = s.browser.items().to_vec();
        items[0].detail = vec!["long output ".repeat(20)];
        s.browser.set_items(items);
        assert!(matches!(s.placement(), super::super::Placement::FitContent { .. }));
        assert_eq!(s.desired_size(80, &Theme::default()), (80, 8));
        s.handle_key(key(KeyCode::Char('/')));
        for c in "alpha".chars() {
            s.handle_key(key(KeyCode::Char(c)));
        }
        s.handle_key(key(KeyCode::Enter));
        assert_eq!(s.desired_size(80, &Theme::default()), (80, 8));
        s.handle_key(key(KeyCode::Enter));
        assert!(s.desired_size(40, &Theme::default()).1 > 1);
    }

    fn task_surface(instructions: &str, output: &str) -> BrowserSurface {
        titled_task_surface("Review", instructions, output)
    }

    fn titled_task_surface(title: &str, instructions: &str, output: &str) -> BrowserSurface {
        let result = serde_json::from_value(serde_json::json!({
            "sessionId": "s",
            "tasks": [{
                "id": "task-1", "kind": "subagent", "title": title,
                "description": instructions, "status": "running", "mode": "background",
                "outputTail": output,
            }],
        }))
        .unwrap();
        BrowserSurface::new(
            BrowserKind::Tasks,
            crate::browsers::tasks(&result, crate::browsers::TaskView::Active),
        )
    }

    fn task_detail_stack(instructions: &str, output: &str) -> SurfaceStack {
        titled_task_detail_stack("Review", instructions, output)
    }

    fn titled_task_detail_stack(title: &str, instructions: &str, output: &str) -> SurfaceStack {
        let mut stack = SurfaceStack::default();
        stack.push(Box::new(titled_task_surface(title, instructions, output)));
        stack.handle_key(key(KeyCode::Enter));
        stack
    }

    fn full_task_detail(stack: &SurfaceStack, width: u16) -> Vec<String> {
        let browser = stack
            .top()
            .unwrap()
            .as_any()
            .downcast_ref::<BrowserSurface>()
            .unwrap()
            .browser();
        crate::detail::layout(browser.detail_lines(), browser.detail_formats(), width as usize)
    }

    #[test]
    fn a_modal_browsers_last_wrapped_detail_row_is_reachable() {
        let theme = Theme::default();
        let mut s = surface();
        let mut items = s.browser.items().to_vec();
        items[0] = items[0].clone().with_detail_sections(vec![
            (crate::detail::DetailFormat::Field, vec!["name           alpha".into(), String::new()]),
            (
                crate::detail::DetailFormat::Prose,
                vec![format!("{}FINAL", "a long skill description ".repeat(40))],
            ),
        ]);
        s.browser.set_items(items);
        let mut stack = SurfaceStack::default();
        stack.push(Box::new(s));
        stack.handle_key(key(KeyCode::Enter));
        let area = Rect::new(0, 0, 60, 16);
        let initial = stack.render(area, &theme).remove(0);
        let full = full_task_detail(&stack, initial.content.width);
        assert!(full.len() > initial.content.height as usize);
        stack.handle_key(key(KeyCode::End));
        let bottom = stack.render(area, &theme).remove(0);
        assert_eq!(bottom.region, initial.region);
        assert_eq!(bottom.lines.last().unwrap().to_string(), *full.last().unwrap());
        assert!(full.last().unwrap().ends_with("FINAL"));
    }

    mod rendered_task_detail {
        use super::*;
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        const LOREM: &str = "lorem ipsum dolor sit amet consectetur adipiscing elit sed do eiusmod \
            tempor incididunt ut labore et dolore magna aliqua enim ad minim veniam quis nostrud \
            exercitation ullamco laboris nisi aliquip ex ea commodo consequat";
        const CODE: [&str; 3] = [
            "name        value    unit",
            "latency     12.5     ms",
            "throughput  9000     req/s",
        ];

        fn title() -> String {
            let mut title = String::from("Investigate");
            for word in "the intermittent failures in the nightly integration suite across \
                every supported platform and summarise the root causes with concrete reproduction \
                steps and proposed fixes for each affected component"
                .split_whitespace()
            {
                title.push(' ');
                title.push_str(word);
            }
            title
        }

        /// A paragraph hard-wrapped at 72 columns, as a model writes one.
        fn paragraph() -> Vec<String> {
            let mut rows: Vec<String> = Vec::new();
            let mut row = String::new();
            for word in LOREM.split_whitespace().cycle().take(90) {
                if !row.is_empty() && row.len() + 1 + word.len() > 72 {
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

        fn instructions() -> String {
            let mut lines = paragraph();
            lines.push(String::new());
            lines.extend(
                ["- check the first suite", "- check the second suite", "- write the summary"]
                    .map(String::from),
            );
            lines.push(String::new());
            lines.push("```text".into());
            lines.extend(CODE.map(String::from));
            lines.push("```".into());
            lines.join("\n")
        }

        fn log() -> Vec<String> {
            (0..12)
                .map(|i| format!("2026-12-03 12:00:{i:02}  INFO   worker-{}   started", i % 4))
                .chain(["2026-12-03 12:00:59  INFO   worker-9   finished".to_string()])
                .collect()
        }

        fn stack() -> SurfaceStack {
            titled_task_detail_stack(&title(), &instructions(), &log().join("\n"))
        }

        /// Draws the surface and returns every buffer row.
        fn draw(rendered: &crate::surface::stack::RenderedSurface, area: Rect) -> Vec<String> {
            let theme = Theme::default();
            let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
            terminal
                .draw(|frame| crate::render::draw::draw_surface(frame, rendered, &theme))
                .unwrap();
            let buffer = terminal.backend().buffer();
            for y in 0..area.height {
                for x in 0..area.width {
                    let inside = rendered.region.contains(ratatui::layout::Position { x, y });
                    assert!(
                        inside || buffer[(x, y)].symbol().trim().is_empty(),
                        "drawn outside the surface at ({x}, {y})"
                    );
                }
            }
            (0..area.height)
                .map(|y| (0..area.width).map(|x| buffer[(x, y)].symbol()).collect())
                .collect()
        }

        fn rows(rendered: &crate::surface::stack::RenderedSurface) -> Vec<String> {
            rendered.lines.iter().map(ToString::to_string).collect()
        }

        #[test]
        fn task_details_use_the_width_and_keep_code_and_logs_verbatim() {
            let theme = Theme::default();
            for width in [80u16, 120, 160] {
                let area = Rect::new(0, 0, width, 40);
                let mut stack = stack();
                let rendered = stack.render(area, &theme).remove(0);
                let lines = rows(&rendered);
                assert!(lines.iter().all(|l| text::width(l) <= rendered.content.width as usize));

                let start = lines.iter().position(|l| l.starts_with("title       ")).unwrap();
                let end = lines[start + 1..]
                    .iter()
                    .position(|l| !l.starts_with(&" ".repeat(12)))
                    .map_or(lines.len(), |n| start + 1 + n);
                if width >= 120 {
                    assert!(text::width(&lines[start]) > 100, "{width}: {:?}", lines[start]);
                }
                let words: Vec<&str> =
                    lines[start..end].iter().flat_map(|l| l.split_whitespace()).collect();
                let expected = title();
                assert_eq!(words[1..], expected.split_whitespace().collect::<Vec<_>>()[..]);

                let opening = &paragraph()[0][..20];
                let first = lines.iter().find(|l| l.starts_with(opening)).unwrap();
                if width == 160 {
                    assert!(text::width(first) > 80, "{first:?}");
                }

                let screen = draw(&rendered, area);
                for code in CODE {
                    assert!(screen.iter().any(|row| row.contains(code)), "{width}: {code:?}");
                }

                stack.handle_key(key(KeyCode::End));
                let bottom = stack.render(area, &theme).remove(0);
                let screen = draw(&bottom, area);
                let log = log();
                assert!(screen.iter().any(|row| row.contains(log.last().unwrap().as_str())));
                for row in &screen {
                    if let Some(stamp) = row.find("2026-12-03") {
                        assert!(log.iter().any(|l| row[stamp..].starts_with(l.as_str())), "{row:?}");
                    }
                }
            }
        }

        #[test]
        fn resizing_rewraps_and_the_end_stays_reachable_with_a_fixed_frame() {
            let theme = Theme::default();
            let mut stack = stack();
            let mut counts = Vec::new();
            for width in [160u16, 80, 120] {
                let area = Rect::new(0, 0, width, 40);
                let initial = stack.render(area, &theme).remove(0);
                counts.push(full_task_detail(&stack, initial.content.width).len());
                for code in [KeyCode::Down, KeyCode::PageDown, KeyCode::End] {
                    stack.handle_key(key(code));
                    let rendered = stack.render(area, &theme).remove(0);
                    assert_eq!(rendered.region, initial.region, "{width}: {code:?}");
                }
                let bottom = stack.render(area, &theme).remove(0);
                assert_eq!(rows(&bottom).last().unwrap(), log().last().unwrap());
                draw(&bottom, area);
                for code in [KeyCode::Up, KeyCode::Home] {
                    stack.handle_key(key(code));
                    let rendered = stack.render(area, &theme).remove(0);
                    assert_eq!(rendered.region, initial.region, "{width}: {code:?}");
                }
            }
            assert!(counts[1] > counts[0], "{counts:?}");
        }
    }

    #[test]
    fn task_detail_outer_bounds_stay_fixed_while_scrolling_with_or_without_output() {
        let theme = Theme::default();
        let instructions = format!("{}Review the implementation.\x1b[0m", "\x1b[31m".repeat(60));
        for output in ["", "first output\nsecond output\nlast output"] {
            for area in [Rect::new(0, 0, 100, 40), Rect::new(3, 2, 46, 14)] {
                let mut stack = task_detail_stack(&instructions, output);
                let initial = stack.render(area, &theme).remove(0);
                if area.height == 40 {
                    assert_eq!(
                        initial.content.height as usize,
                        full_task_detail(&stack, initial.content.width).len(),
                    );
                }
                for code in [
                    KeyCode::Down,
                    KeyCode::Char('j'),
                    KeyCode::PageDown,
                    KeyCode::End,
                    KeyCode::Down,
                    KeyCode::PageDown,
                    KeyCode::End,
                    KeyCode::Up,
                    KeyCode::Char('k'),
                    KeyCode::PageUp,
                    KeyCode::Home,
                ] {
                    stack.handle_key(key(code));
                    let rendered = stack.render(area, &theme).remove(0);
                    assert_eq!(
                        rendered.region, initial.region,
                        "{code:?}, output={output:?}"
                    );
                    assert_eq!(rendered.content, initial.content);
                    assert!(!rendered.lines.is_empty());
                }
            }
        }
    }

    #[test]
    fn task_detail_scrolls_every_wrapped_row_including_the_final_source_line_tail() {
        let theme = Theme::default();
        let long = format!("{}TAIL", "\x1b[31mwrapped instruction\x1b[0m ".repeat(80));
        for (instructions, output) in [(long.as_str(), ""), ("Review", long.as_str())] {
            let mut stack = task_detail_stack(instructions, output);
            let area = Rect::new(0, 0, 42, 16);
            let initial = stack.render(area, &theme).remove(0);
            let full = full_task_detail(&stack, initial.content.width);
            let height = initial.content.height as usize;
            assert!(full.len() > height + crate::overlay::PAGE_ROWS);
            let last = full.len() - height;
            let mut offset = 0;
            let keys = (0..last)
                .map(|i| {
                    if i % 2 == 0 {
                        KeyCode::Down
                    } else {
                        KeyCode::Char('j')
                    }
                })
                .chain([
                    KeyCode::Down,
                    KeyCode::PageDown,
                    KeyCode::End,
                    KeyCode::Up,
                    KeyCode::Char('k'),
                    KeyCode::PageUp,
                    KeyCode::Home,
                    KeyCode::PageDown,
                    KeyCode::End,
                    KeyCode::End,
                    KeyCode::Home,
                ]);
            for code in keys {
                offset = match code {
                    KeyCode::Down | KeyCode::Char('j') => (offset + 1).min(last),
                    KeyCode::PageDown => (offset + crate::overlay::PAGE_ROWS).min(last),
                    KeyCode::End => last,
                    KeyCode::Up | KeyCode::Char('k') => offset.saturating_sub(1),
                    KeyCode::PageUp => offset.saturating_sub(crate::overlay::PAGE_ROWS),
                    KeyCode::Home => 0,
                    _ => unreachable!(),
                };
                stack.handle_key(key(code));
                let rendered = stack.render(area, &theme).remove(0);
                let visible: Vec<_> = rendered.lines.iter().map(ToString::to_string).collect();
                assert_eq!(
                    visible,
                    full[offset..offset + height],
                    "{code:?} at {offset}"
                );
                assert_eq!(rendered.region, initial.region);
            }
        }
    }

    #[test]
    fn task_detail_remeasures_and_clamps_after_terminal_or_content_changes() {
        let theme = Theme::default();
        let instructions = "instructions ".repeat(100);
        let mut stack = task_detail_stack(&instructions, "");
        let mut offset = 0;
        for area in [
            Rect::new(0, 0, 38, 12),
            Rect::new(0, 0, 72, 22),
            Rect::new(0, 0, 100, 60),
            Rect::new(0, 0, 26, 9),
        ] {
            let rendered = stack.render(area, &theme).remove(0);
            let fresh = task_detail_stack(&instructions, "")
                .render(area, &theme)
                .remove(0);
            assert_eq!(rendered.region, fresh.region);
            assert!(rendered.region.right() <= area.right());
            assert!(rendered.region.bottom() <= area.bottom());
            let full = full_task_detail(&stack, rendered.content.width);
            let height = rendered.content.height as usize;
            let last = full.len().saturating_sub(height);
            offset = offset.min(last).saturating_sub(1);
            stack.handle_key(key(KeyCode::Up));
            let up = stack.render(area, &theme).remove(0);
            assert_eq!(
                up.lines.iter().map(ToString::to_string).collect::<Vec<_>>(),
                full[offset..(offset + height).min(full.len())],
            );
            stack.handle_key(key(KeyCode::End));
            let bottom = stack.render(area, &theme).remove(0);
            assert_eq!(
                bottom
                    .lines
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>(),
                full[last..],
            );
            offset = last;
        }

        let area = Rect::new(0, 0, 80, 60);
        let mut short = task_surface("short", "");
        short.browser_mut().restore_navigation_from(
            stack
                .top()
                .unwrap()
                .as_any()
                .downcast_ref::<BrowserSurface>()
                .unwrap()
                .browser(),
        );
        stack.replace_top(Box::new(short));
        let shrunk = stack.render(area, &theme).remove(0);
        let fresh = task_detail_stack("short", "")
            .render(area, &theme)
            .remove(0);
        assert_eq!(shrunk.region, fresh.region);
        assert_eq!(shrunk.lines, fresh.lines);
        let mut populated = task_surface("short", &"output\n".repeat(30));
        populated.browser_mut().restore_navigation_from(
            stack
                .top()
                .unwrap()
                .as_any()
                .downcast_ref::<BrowserSurface>()
                .unwrap()
                .browser(),
        );
        stack.replace_top(Box::new(populated));
        let grown = stack.render(area, &theme).remove(0);
        assert!(grown.region.height > shrunk.region.height);
    }

    #[test]
    fn an_empty_list_shows_the_browsers_own_empty_message_unless_a_filter_hid_the_rows() {
        let theme = Theme::default();
        let text = |s: &BrowserSurface| -> String {
            s.render(Rect::new(0, 0, 80, 10), &theme).iter().map(|l| l.to_string()).collect::<Vec<_>>().join("\n")
        };
        let browser = Browser::new("Tasks", vec![Column::new("id", 16)]).with_empty_message("No active tasks");
        let mut s = BrowserSurface::new(BrowserKind::Tasks, browser);
        assert!(text(&s).contains("No active tasks"));
        s.browser.set_items(vec![Item::new("s/a", vec!["alpha".into()])]);
        s.handle_key(key(KeyCode::Char('/')));
        s.handle_key(key(KeyCode::Char('z')));
        assert!(text(&s).contains("Nothing to show."), "a filter that matches nothing is not 'no tasks'");
        assert!(text(&surface_with_no_rows()).contains("Nothing to show."));
    }

    fn surface_with_no_rows() -> BrowserSurface {
        BrowserSurface::new(BrowserKind::Skills, Browser::new("Skills", vec![Column::new("Name", 24)]))
    }

    #[test]
    fn the_tasks_list_has_a_minimum_height_and_no_padding_when_full() {
        let mut s = surface();
        s.kind = BrowserKind::Tasks;
        let theme = Theme::default();
        let with_tasks = |s: &mut BrowserSurface, n: usize| {
            let items: Vec<Item> = (0..n)
                .map(|i| Item::new(format!("s/task-{i}"), vec!["•".into(), format!("task-{i}")]))
                .collect();
            s.browser.set_items(items);
            s.desired_size(80, &theme).1
        };
        assert_eq!(with_tasks(&mut s, 0), 8, "an empty list is not cramped");
        assert_eq!(with_tasks(&mut s, 3), 8, "a short list is not cramped");
        // The heading row plus 16 task rows, and no blank rows below them.
        assert_eq!(with_tasks(&mut s, 16), 17);

        let small = Rect::new(0, 0, 80, 7);
        let region = crate::surface::chrome::fit_content_region(
            s.desired_size(78, &theme), &s.hints(), small,
        );
        assert_eq!(region.height, 7, "clamped to the terminal");
    }

    #[test]
    fn other_browsers_keep_their_natural_height() {
        let s = surface();
        assert_eq!(s.desired_size(80, &Theme::default()), (80, 4));
    }

    #[test]
    fn navigation_is_handled_without_troubling_the_host() {
        let mut s = surface();
        assert!(matches!(
            s.handle_key(key(KeyCode::Down)),
            SurfaceOutcome::Handled
        ));
        assert_eq!(s.browser().selected_id(), Some("b"));
    }

    #[test]
    fn model_effort_arrows_dispatch_the_highlighted_row_not_the_active_one() {
        let mut s = surface().with_actions(RowActions::new().on_horizontal(|id, direction|
            SurfaceAction::AdjustModelEffort { model: id.into(), direction }));
        s.handle_key(key(KeyCode::Down));
        for (code, expected) in [(KeyCode::Left, -1), (KeyCode::Right, 1)] {
            assert!(matches!(s.handle_key(key(code)),
                SurfaceOutcome::Emit(SurfaceAction::AdjustModelEffort { model, direction })
                if model == "b" && direction == expected));
        }
        assert!(matches!(
            s.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::CONTROL)),
            SurfaceOutcome::Ignored,
        ));
        s.handle_key(key(KeyCode::Char('/')));
        assert!(!matches!(s.handle_key(key(KeyCode::Right)), SurfaceOutcome::Emit(_)));
    }

    #[test]
    fn current_model_stays_emphasized_when_another_row_is_selected() {
        let mut s = surface();
        let mut items = s.browser().items().to_vec();
        items[0].is_current = true;
        s.browser_mut().set_items(items);
        s.handle_key(key(KeyCode::Down));
        let lines = s.render(Rect::new(0, 0, 70, 6), &Theme::default());
        let active = &lines[1].spans[0].style;
        let selected = &lines[2].spans[0].style;
        assert!(active.add_modifier.contains(ratatui::style::Modifier::BOLD));
        assert_ne!(active, selected, "active model must remain distinct from navigation focus");
    }

    #[test]
    fn escape_closes() {
        assert!(matches!(
            surface().handle_key(key(KeyCode::Esc)),
            SurfaceOutcome::Close
        ));
    }

    #[test]
    fn an_action_carries_its_browser_kind_to_the_host() {
        // Without the kind the host cannot tell which browser asked, and would
        // have to keep a parallel field in step with the stack.
        let mut s = surface();
        match s.handle_key(key(KeyCode::Char(' '))) {
            SurfaceOutcome::Emit(SurfaceAction::Browser { kind, intent }) => {
                assert_eq!(kind, BrowserKind::Skills);
                assert_eq!(intent, Intent::Toggle("a".into()));
            }
            _ => panic!("Space did not reach the host as a toggle"),
        }
    }

    #[test]
    fn the_header_and_rows_line_up() {
        let lines = surface().render(Rect::new(0, 0, 40, 10), &Theme::default());
        let rendered: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.to_string()).collect())
            .collect();
        let starts: Vec<usize> = rendered
            .iter()
            .filter_map(|row| row.find("first").or_else(|| row.find("second")))
            .collect();
        assert!(
            starts.windows(2).all(|w| w[0] == w[1]),
            "columns did not align: {rendered:#?}"
        );
    }

    #[test]
    fn the_selected_row_is_marked_without_relying_on_position() {
        let mut s = surface();
        s.handle_key(key(KeyCode::Down));
        let theme = Theme::default();
        let selected_bg = theme.fg(Role::SelectionBackground);
        let marked = s
            .render(Rect::new(0, 0, 40, 10), &theme)
            .iter()
            .filter(|l| l.spans.iter().any(|sp| sp.style.bg == Some(selected_bg)))
            .count();
        assert_eq!(marked, 1, "expected exactly one highlighted row");
    }

    #[test]
    fn a_long_list_pages_to_keep_the_selection_visible() {
        let mut browser = Browser::new("Many", vec![Column::new("Name", 24)]);
        browser.set_items(
            (0..60)
                .map(|i| Item::new(format!("id{i}"), vec![format!("row{i}")]))
                .collect(),
        );
        let mut s = BrowserSurface::new(BrowserKind::Tasks, browser);
        for _ in 0..59 {
            s.handle_key(key(KeyCode::Down));
        }
        let text: String = s
            .render(Rect::new(0, 0, 40, 8), &Theme::default())
            .iter()
            .flat_map(|l| l.spans.iter().map(|sp| sp.content.to_string()))
            .collect();
        assert!(
            text.contains("row59"),
            "the selected row scrolled out of sight: {text:?}"
        );
    }

    #[test]
    fn it_never_renders_more_lines_than_the_area_allows() {
        let s = surface();
        for height in [0, 1, 2, 4, 40] {
            let area = Rect::new(0, 0, 40, height);
            assert!(s.render(area, &Theme::default()).len() <= height as usize);
        }
    }

    #[test]
    fn columns_never_exceed_the_width_they_are_given() {
        let mut browser = Browser::new(
            "Wide",
            vec![
                Column::new("One", 80),
                Column::new("Two", 80),
            ],
        );
        browser.set_items(vec![Item::new(
            "x",
            vec!["a".repeat(80), "b".repeat(80)],
        )]);
        let s = BrowserSurface::new(BrowserKind::Mcp, browser);
        for width in [10u16, 20, 40] {
            for line in s.render(Rect::new(0, 0, width, 6), &Theme::default()) {
                let rendered: usize = line
                    .spans
                    .iter()
                    .map(|sp| text::width(&sp.content))
                    .sum();
                assert!(
                    rendered <= width as usize,
                    "a {rendered}-cell row was produced for {width} cells"
                );
            }
        }
    }

    #[test]
    fn the_status_is_visible_alongside_the_key_hints() {
        // The old layout had a dedicated status row. When it was dropped,
        // set_status wrote to something nothing rendered, so a reload gave no
        // confirmation at all.
        let mut s = surface();
        s.browser.set_status("reloaded");
        let hints = s.hints();
        assert!(hints.contains("reloaded"), "status missing from {hints:?}");
        assert!(hints.contains("Enter select"), "hints lost: {hints:?}");
    }

    #[test]
    fn selecting_by_id_moves_to_that_row() {
        // A reload builds a fresh Browser, which starts at the top; without
        // this the user's place is silently thrown away.
        let mut s = surface();
        assert!(s.browser.select_by_id("c"));
        assert_eq!(s.browser.selected_id(), Some("c"));
        assert!(!s.browser.select_by_id("nope"));
        assert_eq!(s.browser.selected_id(), Some("c"), "a miss moved the selection");
    }

    #[test]
    fn the_filter_replaces_the_hints_while_it_is_being_typed() {
        let mut s = surface();
        s.handle_key(key(KeyCode::Char('/')));
        s.handle_key(key(KeyCode::Char('b')));
        assert_eq!(s.hints(), "/b");
    }
}
