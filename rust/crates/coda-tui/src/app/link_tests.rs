//! Plain URLs in the transcript, clicked through the real pointer routing.
//!
//! The browser and the clipboard are replaced by a recorder through the
//! [`LinkEffects`](super::link::LinkEffects) seam, so nothing here launches a
//! process or touches the system clipboard. Rows are mapped to screen cells
//! through a real frame (layout, then draw), exactly as `mouse_to_selection`
//! maps them back.

use std::sync::{Arc, Mutex};

use coda_boot::browser::{BrowserLaunchError, LinkOpenMode};
use coda_proto::Correlation;
use coda_render::tool::{CallStatus, ToolActivity, ToolCall, ToolDisplayMode};
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use serde_json::json;

use super::link::LinkEffects;
use super::serve::tests::{app_with, Harness};
use super::App;
use crate::input::InputAction;
use crate::local::AccessMode;
use crate::surface::context_menu::{LinkAction, LinkMenuSurface};
use crate::transcript::{ActivityKey, Block, NoticeLevel};

const URL: &str =
    "https://example.com/docs/a/very/long/path/to/some/resource/name?q=one%20two&lang=en#section-2";

#[derive(Debug, Clone, PartialEq, Eq)]
enum Effect {
    Open(String, LinkOpenMode),
    Copy(String),
}

#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Vec<Effect>>>);

impl Recorder {
    fn take(&self) -> Vec<Effect> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

impl LinkEffects for Recorder {
    fn open(&mut self, url: &str, mode: LinkOpenMode) -> Result<(), BrowserLaunchError> {
        self.0.lock().unwrap().push(Effect::Open(url.to_string(), mode));
        Ok(())
    }

    fn copy(&mut self, text: &str) -> Result<(), String> {
        self.0.lock().unwrap().push(Effect::Copy(text.to_string()));
        Ok(())
    }
}

fn harness() -> (Harness, Recorder) {
    let mut harness = app_with(AccessMode::TrustedLocal, |_, _| json!({}));
    let recorder = Recorder::default();
    harness.app.link_effects = Box::new(recorder.clone());
    harness.app.state.display_mode = ToolDisplayMode::Full;
    (harness, recorder)
}

fn tool_output(result: String) -> Block {
    let mut call = ToolCall::new("run_command", "{}");
    call.status = CallStatus::Succeeded;
    call.result = Some(result);
    Block::Tools {
        activity: ToolActivity { calls: vec![call], complete: true },
        key: ActivityKey::default(),
        calls: vec![Correlation::default()],
    }
}

/// Lays out and draws one frame, capturing the pointer geometry the way the
/// event loop's redraw does.
fn frame(app: &mut App, width: u16, height: u16) {
    let area = Rect::new(0, 0, width, height);
    let regions = app.layout_frame(area);
    app.capture_frame_geometry(&regions, width);
    let pin = app.compose_pin(regions.transcript.width as usize);
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
    let mut painted = (app.transcript_origin, app.surface_content);
    terminal
        .draw(|frame| painted = app.paint(frame, regions, pin.as_deref()))
        .unwrap();
    (app.transcript_origin, app.surface_content) = painted;
}

/// One visible URL fragment: its screen row and the columns it covers.
#[derive(Debug, Clone, Copy)]
struct Fragment {
    screen_row: u16,
    start: u16,
    end: u16,
    gutter: u16,
}

/// Every visible fragment of a link to [`URL`], top to bottom.
fn visible_fragments(app: &App) -> Vec<Fragment> {
    visible_fragments_of(app, URL)
}

/// Every visible fragment of a link to `url`, top to bottom.
fn visible_fragments_of(app: &App, url: &str) -> Vec<Fragment> {
    let (origin_row, height) = app.transcript_origin;
    let visible = app.viewport.visible_range();
    let mut out = Vec::new();
    for index in visible.clone() {
        let offset = index - visible.start;
        if offset >= height as usize {
            break;
        }
        let row = &app.rows[index];
        for link in row.links.iter().filter(|link| &*link.url == url) {
            out.push(Fragment {
                screen_row: origin_row + offset as u16,
                start: link.start as u16,
                end: link.end as u16,
                gutter: row.gutter.cells() as u16,
            });
        }
    }
    out
}

fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
    MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE }
}

async fn left_click(app: &mut App, column: u16, row: u16) {
    app.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), column, row)).await;
    app.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), column, row)).await;
}

/// Left-clicks the first, middle and final cell of every visible fragment,
/// asserting each opens exactly the full URL. Returns the fragment count.
async fn click_every_fragment(app: &mut App, recorder: &Recorder) -> usize {
    let fragments = visible_fragments(app);
    for fragment in &fragments {
        assert!(fragment.start >= fragment.gutter, "a link never covers the gutter: {fragment:?}");
        for column in [fragment.start, (fragment.start + fragment.end) / 2, fragment.end - 1] {
            left_click(app, column, fragment.screen_row).await;
            assert_eq!(
                recorder.take(),
                vec![Effect::Open(URL.into(), LinkOpenMode::Default)],
                "click at ({column}, {}) of {fragment:?}",
                fragment.screen_row
            );
            assert!(app.surfaces.is_empty());
        }
    }
    fragments.len()
}

#[tokio::test]
async fn every_cell_of_every_wrapped_fragment_opens_the_full_url() {
    let (mut harness, recorder) = harness();
    let app = &mut harness.app;
    app.state.transcript.push(Block::Assistant { text: format!("Read {URL} now."), complete: true });
    app.state.transcript.push(tool_output(format!("fetched {URL}")));
    frame(app, 40, 30);

    let fragments = visible_fragments(app);
    assert!(fragments.len() >= 6, "both blocks wrap over 3+ rows: {fragments:?}");
    assert_eq!(click_every_fragment(app, &recorder).await, fragments.len());
}

#[tokio::test]
async fn right_click_on_a_continuation_fragment_offers_the_full_url_and_copies_it_exactly() {
    let (mut harness, recorder) = harness();
    let app = &mut harness.app;
    app.state.transcript.push(Block::Assistant { text: format!("Read {URL} now."), complete: true });
    frame(app, 40, 30);
    let fragment = visible_fragments(app)[1];

    app.on_mouse(mouse(MouseEventKind::Down(MouseButton::Right), fragment.start + 1, fragment.screen_row))
        .await;
    let menu = app
        .surfaces
        .top()
        .and_then(|top| top.as_any().downcast_ref::<LinkMenuSurface>())
        .expect("the top surface is the link menu");
    assert_eq!(menu.url(), URL);
    assert!(recorder.take().is_empty(), "opening the menu acts on nothing");

    // Activate Copy through the menu's own pointer path, on the drawn geometry.
    frame(app, 40, 30);
    let content = app.surface_content;
    let copy_row = content.y + 3;
    app.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), content.x + 2, copy_row)).await;
    app.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), content.x + 2, copy_row)).await;

    assert_eq!(recorder.take(), vec![Effect::Copy(URL.into())]);
    assert!(app.surfaces.is_empty(), "choosing an entry closes the menu");
}

#[tokio::test]
async fn dragging_across_a_url_selects_and_never_opens_it() {
    let (mut harness, recorder) = harness();
    let app = &mut harness.app;
    app.state.transcript.push(Block::Assistant { text: format!("Read {URL} now."), complete: true });
    frame(app, 40, 30);
    let fragments = visible_fragments(app);
    let (first, last) = (fragments[0], fragments[fragments.len() - 1]);

    app.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), first.start + 2, first.screen_row)).await;
    app.on_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), first.end - 1, fragments[1].screen_row))
        .await;
    app.on_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), last.end - 1, last.screen_row)).await;
    app.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), last.end - 1, last.screen_row)).await;

    assert!(app.selection.has_selection(), "the drag selected text");
    assert!(recorder.take().is_empty(), "a drag must not open the link");
}

#[tokio::test]
async fn clicks_beside_the_url_or_on_the_gutter_do_nothing() {
    let (mut harness, recorder) = harness();
    let app = &mut harness.app;
    app.state.transcript.push(Block::Assistant { text: format!("Read {URL} now."), complete: true });
    frame(app, 40, 30);
    let fragments = visible_fragments(app);
    assert!(fragments.len() >= 3);

    // Every cell of every visible row that is not inside the link: the
    // gutter, "Read" before the URL, "now." after it, and the blank padding.
    let (origin_row, height) = app.transcript_origin;
    let visible = app.viewport.visible_range();
    let mut misses = Vec::new();
    let mut plain_text = String::new();
    for index in visible.start..visible.end.min(visible.start + height as usize) {
        let row = &app.rows[index];
        let chars: Vec<char> = row.text.chars().collect();
        for column in 0..40u16 {
            if row.link_at(column as usize).is_none() {
                misses.push((column, origin_row + (index - visible.start) as u16));
                if column as usize >= row.gutter.cells() {
                    plain_text.extend(chars.get(column as usize));
                }
            }
        }
    }
    assert!(plain_text.contains("Read") && plain_text.contains("now."), "{plain_text:?}");
    for (column, row) in misses {
        left_click(app, column, row).await;
        assert!(recorder.take().is_empty(), "click at ({column}, {row}) acted");
        assert!(app.surfaces.is_empty());
    }
}

#[tokio::test]
async fn a_scrolled_viewport_still_resolves_the_full_url() {
    let (mut harness, recorder) = harness();
    let app = &mut harness.app;
    for i in 0..30 {
        app.state.transcript.push(Block::Notice { text: format!("filler {i}"), level: NoticeLevel::Info });
    }
    app.state.transcript.push(tool_output(format!("fetched {URL}")));
    for i in 0..30 {
        app.state.transcript.push(Block::Notice { text: format!("tail {i}"), level: NoticeLevel::Info });
    }
    frame(app, 40, 20);
    assert!(visible_fragments(app).is_empty(), "the URL starts scrolled out of view");

    let (origin_row, _) = app.transcript_origin;
    for _ in 0..40 {
        if visible_fragments(app).len() >= 3 {
            break;
        }
        app.on_mouse(mouse(MouseEventKind::ScrollUp, 5, origin_row + 1)).await;
        frame(app, 40, 20);
    }
    assert!(!app.viewport.is_following(), "the viewport was scrolled");
    assert!(app.viewport.visible_range().start > 0);
    assert!(click_every_fragment(app, &recorder).await >= 3);
}

#[tokio::test]
async fn after_a_resize_every_fragment_still_opens_the_full_url() {
    let (mut harness, recorder) = harness();
    let app = &mut harness.app;
    app.state.transcript.push(Block::Assistant { text: format!("Read {URL} now."), complete: true });
    app.state.transcript.push(tool_output(format!("fetched {URL}")));
    frame(app, 40, 30);
    let narrow = visible_fragments(app).len();

    frame(app, 72, 30);
    let wide = visible_fragments(app).len();
    assert!(wide < narrow, "a wider frame re-wraps the URL into fewer rows");
    assert_eq!(click_every_fragment(app, &recorder).await, wide);

    frame(app, 33, 30);
    assert!(click_every_fragment(app, &recorder).await > narrow);
}

// --- One click, one launch -------------------------------------------------
//
// A link opens only when a left press and its release both reach Coda on the
// same link. Windows Terminal (URL detection on) owns a Ctrl+click on a URL:
// it launches the browser itself and forwards only the release, so a release
// on its own must open nothing.

const OTHER_URL: &str = "https://other.example/path";

fn ctrl_mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
    MouseEvent { kind, column, row, modifiers: KeyModifiers::CONTROL }
}

fn press() -> MouseEventKind {
    MouseEventKind::Down(MouseButton::Left)
}

fn release() -> MouseEventKind {
    MouseEventKind::Up(MouseButton::Left)
}

fn opened() -> Vec<Effect> {
    vec![Effect::Open(URL.into(), LinkOpenMode::Default)]
}

/// A harness with one assistant block holding [`URL`], drawn, and the cell
/// a click on the link's first fragment lands on.
fn link_app() -> (Harness, Recorder, (u16, u16)) {
    let (mut harness, recorder) = harness();
    let app = &mut harness.app;
    app.state.transcript.push(Block::Assistant { text: format!("Read {URL} now."), complete: true });
    frame(app, 40, 30);
    let fragment = visible_fragments(app)[0];
    (harness, recorder, (fragment.start + 1, fragment.screen_row))
}

#[tokio::test]
async fn a_plain_click_on_a_link_opens_it_once() {
    let (mut harness, recorder, (column, row)) = link_app();
    left_click(&mut harness.app, column, row).await;
    assert_eq!(recorder.take(), opened());
}

#[tokio::test]
async fn a_ctrl_click_whose_press_and_release_reach_coda_opens_it_once() {
    let (mut harness, recorder, (column, row)) = link_app();
    let app = &mut harness.app;
    app.on_mouse(ctrl_mouse(press(), column, row)).await;
    app.on_mouse(ctrl_mouse(release(), column, row)).await;
    assert_eq!(recorder.take(), opened());
}

#[tokio::test]
async fn a_lone_release_on_a_link_opens_nothing() {
    let (mut harness, recorder, (column, row)) = link_app();
    harness.app.on_mouse(mouse(release(), column, row)).await;
    assert!(recorder.take().is_empty());
}

#[tokio::test]
async fn a_host_owned_ctrl_click_opens_nothing_and_does_not_swallow_the_next_click() {
    let (mut harness, recorder, (column, row)) = link_app();
    let app = &mut harness.app;
    // The terminal launched the browser itself; only the release arrives.
    app.on_mouse(ctrl_mouse(release(), column, row)).await;
    assert!(recorder.take().is_empty(), "the forwarded release must not launch again");

    left_click(app, column, row).await;
    assert_eq!(recorder.take(), opened(), "a later real click still opens");
}

#[tokio::test]
async fn a_duplicated_release_after_a_click_opens_once() {
    let (mut harness, recorder, (column, row)) = link_app();
    let app = &mut harness.app;
    app.on_mouse(mouse(press(), column, row)).await;
    app.on_mouse(mouse(release(), column, row)).await;
    app.on_mouse(mouse(release(), column, row)).await;
    assert_eq!(recorder.take(), opened());
}

#[tokio::test]
async fn a_duplicated_press_and_release_open_once() {
    let (mut harness, recorder, (column, row)) = link_app();
    let app = &mut harness.app;
    app.on_mouse(mouse(press(), column, row)).await;
    app.on_mouse(mouse(press(), column, row)).await;
    app.on_mouse(mouse(release(), column, row)).await;
    app.on_mouse(mouse(release(), column, row)).await;
    assert_eq!(recorder.take(), opened());
}

#[tokio::test]
async fn two_separate_clicks_open_twice() {
    let (mut harness, recorder, (column, row)) = link_app();
    let app = &mut harness.app;
    left_click(app, column, row).await;
    left_click(app, column, row).await;
    assert_eq!(recorder.take(), [opened(), opened()].concat());
}

#[tokio::test]
async fn a_press_on_one_link_and_a_release_on_another_opens_nothing() {
    let (mut harness, recorder, _) = link_app();
    let app = &mut harness.app;
    app.state
        .transcript
        .push(Block::Assistant { text: format!("See {OTHER_URL} too."), complete: true });
    frame(app, 40, 30);
    let first = visible_fragments(app)[0];
    let other = visible_fragments_of(app, OTHER_URL)[0];

    app.on_mouse(mouse(press(), first.start + 1, first.screen_row)).await;
    app.on_mouse(mouse(release(), other.start + 1, other.screen_row)).await;
    assert!(recorder.take().is_empty());
}

#[tokio::test]
async fn losing_focus_between_press_and_release_cancels_the_click() {
    let (mut harness, recorder, (column, row)) = link_app();
    let app = &mut harness.app;
    app.on_mouse(mouse(press(), column, row)).await;
    app.apply_input(InputAction::FocusLost).await;
    app.on_mouse(mouse(release(), column, row)).await;
    assert!(recorder.take().is_empty());
}

#[tokio::test]
async fn a_resize_between_press_and_release_cancels_the_click() {
    let (mut harness, recorder, (column, row)) = link_app();
    let app = &mut harness.app;
    app.on_mouse(mouse(press(), column, row)).await;
    app.apply_input(InputAction::Resize(40, 30)).await;
    frame(app, 40, 30);
    app.on_mouse(mouse(release(), column, row)).await;
    assert!(recorder.take().is_empty());
}

#[tokio::test]
async fn a_surface_opening_between_press_and_release_cancels_the_click() {
    let (mut harness, recorder, (column, row)) = link_app();
    let app = &mut harness.app;
    app.on_mouse(mouse(press(), column, row)).await;
    app.open_link_menu(URL.into(), (0, 0));
    // A key release reaches `apply_input` but the bindings ignore it, so only
    // the open-surface guard there can cancel the press.
    let key =
        KeyEvent::new_with_kind(KeyCode::Char('x'), KeyModifiers::NONE, KeyEventKind::Release);
    app.apply_input(InputAction::Key(key)).await;
    app.surfaces.pop();
    app.on_mouse(mouse(release(), column, row)).await;
    assert!(recorder.take().is_empty());
}

#[tokio::test]
async fn a_release_on_the_link_while_a_surface_is_open_opens_nothing() {
    let (mut harness, recorder, (column, row)) = link_app();
    let app = &mut harness.app;
    app.on_mouse(mouse(press(), column, row)).await;
    app.open_link_menu(URL.into(), (0, 0));
    // Driven past `on_mouse`: the menu would take this release itself (it
    // dismisses on a release outside it) and cancel the press there, so only
    // the transcript path can reach the guard in `release_link_press`.
    app.decide_pointer_action(mouse(release(), column, row));
    assert!(recorder.take().is_empty());
}

#[tokio::test]
async fn a_buttonless_move_between_press_and_release_cancels_the_click() {
    let (mut harness, recorder, (column, row)) = link_app();
    let app = &mut harness.app;
    app.on_mouse(mouse(press(), column, row)).await;
    app.on_mouse(mouse(MouseEventKind::Moved, column, row)).await;
    app.on_mouse(mouse(release(), column, row)).await;
    assert!(recorder.take().is_empty());
}

#[tokio::test]
async fn each_context_menu_action_acts_exactly_once() {
    let (mut harness, recorder, (column, row)) = link_app();
    let app = &mut harness.app;
    let cases = [
        (LinkAction::Open, vec![Effect::Open(URL.into(), LinkOpenMode::Default)]),
        (LinkAction::OpenPrivate, vec![Effect::Open(URL.into(), LinkOpenMode::Private)]),
        (LinkAction::Copy, vec![Effect::Copy(URL.into())]),
    ];
    for (action, expected) in cases {
        app.on_mouse(mouse(MouseEventKind::Down(MouseButton::Right), column, row)).await;
        assert!(!app.surfaces.is_empty(), "the right-click opened the menu");
        app.perform_link_action(URL.into(), action);
        assert_eq!(recorder.take(), expected);
        assert!(app.surfaces.is_empty());
    }
}
