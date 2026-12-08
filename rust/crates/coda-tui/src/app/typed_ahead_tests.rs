//! Input typed behind the startup progress screen is replayed one action per
//! event-loop iteration, through the same path as live input.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::json;

use super::serve::tests::app_with;
use crate::input::InputAction;
use crate::local::AccessMode;

fn key(c: char) -> InputAction {
    InputAction::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
}

fn ctrl(c: char) -> InputAction {
    InputAction::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
}

#[tokio::test]
async fn queued_input_is_replayed_in_order() {
    let mut harness = app_with(AccessMode::TrustedLocal, |_, _| json!({}));
    let app = &mut harness.app;
    app.queue_input(vec![key('h'), InputAction::FocusLost, InputAction::FocusGained, key('i')]);
    while let Some(action) = app.next_queued_input() {
        app.apply_input(action).await;
    }
    assert_eq!(app.composer.text(), "hi");
}

#[tokio::test]
async fn a_queued_quit_stops_the_rest_of_the_queued_input() {
    let mut harness = app_with(AccessMode::TrustedLocal, |_, _| json!({}));
    let app = &mut harness.app;
    app.queue_input(vec![ctrl('c'), ctrl('c'), key('x'), key('y')]);
    let mut applied = 0;
    while let Some(action) = app.next_queued_input() {
        app.apply_input(action).await;
        applied += 1;
    }
    assert!(app.state.should_quit, "the replayed quit did not quit");
    assert_eq!(applied, 2, "input after the quit was still applied");
    assert_eq!(app.composer.text(), "");
    assert!(app.next_queued_input().is_none());
}
