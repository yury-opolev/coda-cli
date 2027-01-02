//! The surface stack: key routing, render order and modality enforcement.
//!
//! Keys go to the top surface; anything it declines falls through to the
//! global keymap, which is what keeps `Ctrl+C` working while a surface is
//! open. Rendering runs bottom-up so a detail view sits over the list that
//! opened it.

use super::{Modality, Surface, SurfaceAction, SurfaceOutcome};
use coda_render::theme::Theme;
use crossterm::event::{KeyCode, KeyEvent, MouseEvent};
use ratatui::layout::Rect;
use ratatui::text::Line;

/// What handling a key did to the stack as a whole.
pub enum StackOutcome {
    /// A surface consumed the key.
    Handled,
    /// No surface consumed it; the caller's global keymap may act.
    Ignored,
    /// A surface asked the application to do something.
    Action(SurfaceAction),
}

/// One surface's rendered output and where it goes.
pub struct RenderedSurface {
    /// The whole surface including its chrome.
    pub region: Rect,
    /// The placement actually used, after degradation. The renderer needs it
    /// to draw chrome that matches the geometry the content was laid out for.
    pub placement: super::Placement,
    /// Where the lines go: inside the chrome, above the hints.
    pub content: Rect,
    pub title: String,
    pub hints: String,
    pub lines: Vec<Line<'static>>,
    /// Caret position, absolute. Only ever set for the top surface.
    pub cursor: Option<(u16, u16)>,
}

/// An ordered set of open surfaces. The last is on top.
#[derive(Default)]
pub struct SurfaceStack {
    surfaces: Vec<Box<dyn Surface>>,
    /// Bumped on every push, pop, replacement or clear, so a caller can tell
    /// whether the surface it captured is still the one on top.
    generation: u64,
}

impl SurfaceStack {
    pub fn len(&self) -> usize {
        self.surfaces.len()
    }

    /// Identifies the current arrangement of surfaces. Any change to the stack
    /// produces a new value.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn is_empty(&self) -> bool {
        self.surfaces.is_empty()
    }

    pub fn top_title(&self) -> Option<String> {
        self.surfaces.last().map(|s| s.title())
    }

    pub fn top(&self) -> Option<&dyn Surface> {
        self.surfaces.last().map(|s| s.as_ref())
    }

    /// Whether any surface on the stack, covered or not, matches.
    pub fn any(&self, predicate: impl Fn(&dyn Surface) -> bool) -> bool {
        self.surfaces.iter().any(|s| predicate(s.as_ref()))
    }


    /// Opens a surface. Returns `false` when an exclusive surface refused it.
    ///
    /// The caller is told rather than silently ignored, so a command that
    /// cannot run while a prompt is up can say so instead of appearing to do
    /// nothing.
    pub fn push(&mut self, surface: Box<dyn Surface>) -> bool {
        if self.top_is_exclusive() {
            return false;
        }
        self.generation += 1;
        self.surfaces.push(surface);
        true
    }

    pub fn pop(&mut self) -> Option<Box<dyn Surface>> {
        self.generation += 1;
        self.surfaces.pop()
    }

    /// Swaps the topmost surface for `surface`, keeping the stack depth.
    ///
    /// Returns `false` when there is nothing to replace. Distinct from
    /// pop-then-push on purpose: an exclusive surface being *updated* — a live
    /// authentication challenge gaining its device code — must not have to
    /// re-earn a place it already holds, and a pop-then-push would let
    /// whatever sits underneath refuse the replacement and silently lose the
    /// challenge the user is looking at.
    pub fn replace_top(&mut self, surface: Box<dyn Surface>) -> bool {
        match self.surfaces.last_mut() {
            Some(top) => {
                *top = surface;
                self.generation += 1;
                true
            }
            None => false,
        }
    }

    /// Closes each surface that `predicate` names, wherever it is.
    pub fn close(&mut self, predicate: impl Fn(&dyn Surface) -> bool) {
        let before = self.surfaces.len();
        self.surfaces.retain(|surface| !predicate(surface.as_ref()));
        if self.surfaces.len() != before {
            self.generation += 1;
        }
    }

    pub fn clear(&mut self) {
        self.generation += 1;
        self.surfaces.clear();
    }

    /// Whether [`Self::push`] would open a surface now.
    pub fn takes_one_more(&self) -> bool {
        !self.top_is_exclusive()
    }

    fn top_is_exclusive(&self) -> bool {
        self.surfaces
            .last()
            .map(|s| s.modality() == Modality::Exclusive)
            .unwrap_or(false)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> StackOutcome {
        let Some(surface) = self.surfaces.last_mut() else {
            return StackOutcome::Ignored;
        };

        match surface.handle_key(key) {
            SurfaceOutcome::Handled => StackOutcome::Handled,
            SurfaceOutcome::Close => {
                self.generation += 1;
                self.surfaces.pop();
                StackOutcome::Handled
            }
            SurfaceOutcome::Emit(action) => StackOutcome::Action(action),
            SurfaceOutcome::Push(next) => {
                self.push(next);
                StackOutcome::Handled
            }
            SurfaceOutcome::Replace(next) => {
                self.generation += 1;
                self.surfaces.pop();
                self.surfaces.push(next);
                StackOutcome::Handled
            }
            // The surface passed. Esc is the stack's own key, but an exclusive
            // surface blocks the turn and must be answered, not dismissed.
            SurfaceOutcome::Ignored => {
                if key.code == KeyCode::Esc && !self.top_is_exclusive() {
                    self.generation += 1;
                    self.surfaces.pop();
                    StackOutcome::Handled
                } else {
                    StackOutcome::Ignored
                }
            }
        }
    }

    /// Routes a pointer event to the top surface, the counterpart to
    /// [`handle_key`](Self::handle_key).
    ///
    /// `content` is the top surface's own content rect, captured by the caller
    /// at draw time, so the surface hit-tests against exactly what was drawn.
    /// There is deliberately no Esc-style rule here: whether a click dismisses
    /// is a decision each surface makes for itself — a context menu closes on
    /// an outside click, a form does not — rather than a blanket stack policy.
    pub fn handle_mouse(&mut self, event: MouseEvent, content: Rect) -> StackOutcome {
        let Some(surface) = self.surfaces.last_mut() else {
            return StackOutcome::Ignored;
        };
        match surface.handle_mouse(event, content) {
            SurfaceOutcome::Handled => StackOutcome::Handled,
            SurfaceOutcome::Close => {
                self.generation += 1;
                self.surfaces.pop();
                StackOutcome::Handled
            }
            SurfaceOutcome::Emit(action) => StackOutcome::Action(action),
            SurfaceOutcome::Push(next) => {
                self.push(next);
                StackOutcome::Handled
            }
            SurfaceOutcome::Replace(next) => {
                self.generation += 1;
                self.surfaces.pop();
                self.surfaces.push(next);
                StackOutcome::Handled
            }
            SurfaceOutcome::Ignored => StackOutcome::Ignored,
        }
    }

    /// Routes bracketed-paste text to the top surface; `false` when nothing
    /// took it.
    pub fn handle_paste(&mut self, text: &str) -> bool {
        self.surfaces
            .last_mut()
            .is_some_and(|surface| surface.handle_paste(text))
    }

    /// See [`Surface::due`].
    pub fn due(&mut self) -> Option<SurfaceAction> {
        match self.surfaces.last_mut()?.due()? {
            SurfaceOutcome::Emit(action) => Some(action),
            _ => None,
        }
    }

    /// See [`Surface::held`].
    pub fn held(&self) -> String {
        self.surfaces.last().map(|surface| surface.held().to_owned()).unwrap_or_default()
    }

    pub fn holds_letters(&self) -> bool {
        !self.held().is_empty()
    }

    /// The question hosted by the top surface, if it hosts one.
    pub fn top_question_mut(&mut self) -> Option<&mut crate::surface::question::QuestionView> {
        self.surfaces.last_mut().and_then(|surface| surface.question_mut())
    }

    /// Renders every surface bottom-up.
    ///
    /// Each surface is given its *content* area, not its outer region: it
    /// scrolls itself, so telling it the wrong height would make it scroll
    /// against one figure while being drawn into another.
    pub fn render(&self, area: Rect, theme: &Theme) -> Vec<RenderedSurface> {
        self.render_below(area, theme, false)
    }

    /// The same. `is_covered`: something else is drawn over all of them.
    pub fn render_below(&self, area: Rect, theme: &Theme, is_covered: bool) -> Vec<RenderedSurface> {
        let top = self.surfaces.len().saturating_sub(1);
        self.surfaces
            .iter()
            .enumerate()
            .map(|(index, surface)| {
                let placement = surface.placement().resolve(area);
                let mut hints = surface.hints();
                let (mut region, mut content) = place(surface.as_ref(), placement, &hints, area, theme);
                if surface.has_hints_for_its_size() {
                    // Once without a reader, to know which hints it needs.
                    surface.is_drawn_over(true);
                    surface.render(content, theme);
                    hints = surface.hints();
                    (region, content) = place(surface.as_ref(), placement, &hints, area, theme);
                }
                surface.is_drawn_over(is_covered || index < top);

                // Only the top surface gets a caret: two visible carets would
                // be worse than none, and the terminal only has one.
                let cursor = (index == top)
                    .then(|| surface.cursor(content, theme))
                    .flatten()
                    .map(|(x, y)| (content.x + x, content.y + y));
                let lines = surface.render(content, theme);
                if surface.has_hints_for_its_size() {
                    // This frame can be the one that shows the end.
                    hints = surface.hints();
                }
                RenderedSurface { region, placement, content, title: surface.title(), hints, lines, cursor }
            })
            .collect()
    }
}

/// The box of a surface, and the part of it that the surface draws.
fn place(
    surface: &dyn Surface,
    placement: super::Placement,
    hints: &str,
    area: Rect,
    theme: &Theme,
) -> (Rect, Rect) {
    // FitContent is sized by the surface's own desired_size rather
    // than by a percentage of the terminal. The width used to measure
    // is always the width the surface renders at, so there is no
    // mismatch between the height computed for sizing and the height
    // the content is actually drawn into.
    let region = if let super::Placement::FitContent { preferred_width } = placement {
        let max_content_w = preferred_width
            .min(area.width.saturating_sub(super::chrome::BORDER_COLS * 2))
            .max(1);
        let size = surface.desired_size(max_content_w, theme);
        // Anchored beside the pointer when the surface asks (a
        // context menu), centred otherwise. Both size the box the
        // same way, so only its position differs.
        match surface.anchor() {
            Some(anchor) => super::chrome::anchored_region(size, hints, area, anchor),
            None => super::chrome::fit_content_region(size, hints, area),
        }
    } else {
        super::region_for(placement, area)
    };
    (region, super::chrome::content(region, hints, placement))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyModifiers};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// A surface whose behaviour the test dictates.
    struct Probe {
        name: &'static str,
        modality: Modality,
        action_on_enter: Option<SurfaceAction>,
    }

    impl Probe {
        fn normal(name: &'static str) -> Self {
            Self {
                name,
                modality: Modality::Normal,
                action_on_enter: None,
            }
        }
        fn exclusive(name: &'static str) -> Self {
            Self {
                name,
                modality: Modality::Exclusive,
                action_on_enter: None,
            }
        }
        fn emitting(name: &'static str, action: SurfaceAction) -> Self {
            Self {
                name,
                modality: Modality::Normal,
                action_on_enter: Some(action),
            }
        }
    }

    impl Surface for Probe {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        fn title(&self) -> String {
            self.name.into()
        }
        fn hints(&self) -> String {
            String::new()
        }
        fn modality(&self) -> Modality {
            self.modality
        }
        fn handle_key(&mut self, key: KeyEvent) -> SurfaceOutcome {
            match key.code {
                KeyCode::Enter => match self.action_on_enter.clone() {
                    Some(action) => SurfaceOutcome::Emit(action),
                    None => SurfaceOutcome::Handled,
                },
                KeyCode::Char('x') => SurfaceOutcome::Close,
                KeyCode::Char('d') => SurfaceOutcome::Push(Box::new(Probe::normal("detail"))),
                KeyCode::Char('r') => SurfaceOutcome::Replace(Box::new(Probe::normal("step2"))),
                // Anything else falls through, so the stack's own rules apply.
                _ => SurfaceOutcome::Ignored,
            }
        }
        fn render(&self, _area: Rect, _theme: &Theme) -> Vec<Line<'static>> {
            vec![Line::from(self.name)]
        }
    }

    #[test]
    fn keys_go_to_the_top_surface() {
        let mut stack = SurfaceStack::default();
        stack.push(Box::new(Probe::normal("under")));
        stack.push(Box::new(Probe::normal("over")));
        assert_eq!(stack.top_title().as_deref(), Some("over"));
        assert!(matches!(
            stack.handle_key(key(KeyCode::Enter)),
            StackOutcome::Handled
        ));
    }

    #[test]
    fn an_unhandled_key_falls_through_so_global_keys_keep_working() {
        // Without this, opening any surface would disable Ctrl+C.
        let mut stack = SurfaceStack::default();
        stack.push(Box::new(Probe::normal("only")));
        assert!(matches!(
            stack.handle_key(key(KeyCode::Char('q'))),
            StackOutcome::Ignored
        ));
    }

    #[test]
    fn an_empty_stack_ignores_everything() {
        let mut stack = SurfaceStack::default();
        assert!(matches!(
            stack.handle_key(key(KeyCode::Enter)),
            StackOutcome::Ignored
        ));
    }

    #[test]
    fn escape_pops_one_level() {
        let mut stack = SurfaceStack::default();
        stack.push(Box::new(Probe::normal("under")));
        stack.push(Box::new(Probe::normal("over")));
        stack.handle_key(key(KeyCode::Esc));
        assert_eq!(stack.top_title().as_deref(), Some("under"));
    }

    #[test]
    fn escape_cannot_dismiss_an_exclusive_surface() {
        // An engine prompt blocks the turn; letting Esc close it would leave
        // the engine waiting on an answer that never comes.
        let mut stack = SurfaceStack::default();
        stack.push(Box::new(Probe::exclusive("prompt")));
        assert!(matches!(
            stack.handle_key(key(KeyCode::Esc)),
            StackOutcome::Ignored
        ));
        assert_eq!(stack.top_title().as_deref(), Some("prompt"));
    }

    #[test]
    fn nothing_can_be_pushed_above_an_exclusive_surface() {
        let mut stack = SurfaceStack::default();
        stack.push(Box::new(Probe::exclusive("prompt")));
        let accepted = stack.push(Box::new(Probe::normal("browser")));
        assert!(!accepted, "a surface opened above an exclusive prompt");
        assert_eq!(stack.top_title().as_deref(), Some("prompt"));
        assert_eq!(stack.len(), 1);
    }

    #[test]
    fn an_exclusive_surface_cannot_push_one_over_itself_either() {
        // The guard lives in push(), so an outcome-driven push is covered too.
        let mut stack = SurfaceStack::default();
        stack.push(Box::new(Probe::exclusive("prompt")));
        stack.handle_key(key(KeyCode::Char('d')));
        assert_eq!(stack.len(), 1);
    }

    #[test]
    fn replacing_the_top_keeps_an_exclusive_surface_updatable_without_re_earning_its_place() {
        // A live challenge gaining its device code must not be refused by
        // whatever sits underneath it.
        let mut stack = SurfaceStack::default();
        stack.push(Box::new(Probe::exclusive("under")));
        assert!(stack.replace_top(Box::new(Probe::exclusive("challenge"))));
        assert_eq!(stack.len(), 1);
        assert_eq!(stack.top_title().as_deref(), Some("challenge"));
    }

    #[test]
    fn replacing_the_top_of_an_empty_stack_opens_nothing() {
        let mut stack = SurfaceStack::default();
        assert!(!stack.replace_top(Box::new(Probe::normal("orphan"))));
        assert!(stack.is_empty());
    }

    #[test]
    fn close_pops_the_surface_that_asked() {
        let mut stack = SurfaceStack::default();
        stack.push(Box::new(Probe::normal("only")));
        stack.handle_key(key(KeyCode::Char('x')));
        assert!(stack.is_empty());
    }

    #[test]
    fn push_opens_a_detail_over_its_list() {
        let mut stack = SurfaceStack::default();
        stack.push(Box::new(Probe::normal("list")));
        stack.handle_key(key(KeyCode::Char('d')));
        assert_eq!(stack.len(), 2);
        assert_eq!(stack.top_title().as_deref(), Some("detail"));
    }

    #[test]
    fn replace_advances_without_growing_the_stack() {
        let mut stack = SurfaceStack::default();
        stack.push(Box::new(Probe::normal("step1")));
        stack.handle_key(key(KeyCode::Char('r')));
        assert_eq!(stack.len(), 1);
        assert_eq!(stack.top_title().as_deref(), Some("step2"));
    }

    #[test]
    fn an_emitted_action_reaches_the_caller() {
        let mut stack = SurfaceStack::default();
        stack.push(Box::new(Probe::emitting(
            "settings",
            SurfaceAction::SaveSettings,
        )));
        match stack.handle_key(key(KeyCode::Enter)) {
            StackOutcome::Action(SurfaceAction::SaveSettings) => {}
            _ => panic!("the action did not reach the caller"),
        }
    }

    #[test]
    fn only_the_top_surface_gets_a_caret() {
        let mut stack = SurfaceStack::default();
        stack.push(Box::new(Probe::normal("under")));
        stack.push(Box::new(Probe::normal("over")));
        let rendered = stack.render(Rect::new(0, 0, 80, 24), &Theme::default());
        assert_eq!(rendered.len(), 2);
        assert!(rendered[0].cursor.is_none());
    }

    #[test]
    fn surfaces_render_bottom_up() {
        let mut stack = SurfaceStack::default();
        stack.push(Box::new(Probe::normal("under")));
        stack.push(Box::new(Probe::normal("over")));
        let rendered = stack.render(Rect::new(0, 0, 80, 24), &Theme::default());
        assert_eq!(rendered[0].title, "under");
        assert_eq!(rendered[1].title, "over");
    }
}
