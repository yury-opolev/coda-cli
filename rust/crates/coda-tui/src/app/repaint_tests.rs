//! Ctrl+L: a real repaint that changes nothing but the screen.
//!
//! The physical-cell half — foreign text on the screen is gone after Ctrl+L —
//! needs a real console host and lives in `crates/coda/tests/console_isolation.rs`.
//! This half checks that asking for the repaint mutates no application state.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::json;

use super::serve::tests::app_with;
use crate::input::InputAction;
use crate::local::AccessMode;
use crate::state::PendingPrompt;
use crate::surface::prompt::PromptSurface;

fn ctrl_l() -> InputAction {
    InputAction::Key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL))
}

#[tokio::test]
async fn ctrl_l_requests_a_full_clear_and_leaves_every_piece_of_state_alone() {
    let mut harness = app_with(AccessMode::TrustedLocal, |_, _| json!({}));
    let app = &mut harness.app;
    app.composer.set_text("a draft that must survive ");
    app.stage_image_bytes("image/png", b"png-bytes");
    app.composer.move_left();
    app.viewport.update(200, 10);
    app.viewport.scroll_up(7);
    app.surfaces.push(Box::new(PromptSurface::new(PendingPrompt::Permission {
        tool: "run_command".into(),
        preview: "echo hi".into(),
    })));
    harness.settle_wire().await;
    let sent_before = harness.frames().len();

    let snapshot = |app: &super::App| {
        (
            app.composer.text().to_owned(),
            app.composer.cursor(),
            app.staged_images.len(),
            app.viewport.offset(),
            app.viewport.is_following(),
            app.surfaces.len(),
            app.state.transcript.blocks().len(),
            app.state.is_busy(),
        )
    };
    let before = snapshot(&harness.app);
    assert!(!harness.app.repaint_pending);

    harness.app.apply_input(ctrl_l()).await;

    assert!(harness.app.repaint_pending, "Ctrl+L must ask for the terminal to be cleared before the next frame");
    assert_eq!(snapshot(&harness.app), before, "Ctrl+L changed application state");
    harness.settle_wire().await;
    assert_eq!(harness.frames().len(), sent_before, "Ctrl+L sent something to the engine");
}

#[tokio::test]
async fn ctrl_l_in_the_composer_requests_an_immediate_full_repaint() {
    let mut harness = app_with(AccessMode::TrustedLocal, |_, _| json!({}));
    harness.app.composer.set_text("draft");
    harness.app.laid_out_width = 80;
    harness.app.critical_dirty = false;

    harness.app.apply_input(ctrl_l()).await;

    assert!(harness.app.repaint_pending);
    assert!(harness.app.critical_dirty, "the repaint is drawn at once, not throttled");
    assert_eq!(harness.app.laid_out_width, 0, "the transcript is laid out again");
    assert_eq!(harness.app.composer.text(), "draft");
}
