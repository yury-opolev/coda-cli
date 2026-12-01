//! Reconciliation reads in flight: the loop keeps serving the keyboard while
//! the engine is silent, and nothing engine-bound overtakes the read.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::json;

use super::serve::tests::{app_pump, notices, snapshot_value, Harness};
use super::settle::{SettleContext, SettleReply};
use super::App;
use crate::input::InputAction;
use crate::local::AccessMode;

/// A fake engine that never answers `silent` and answers everything else
/// with an empty object.
fn silent_on(silent: &'static str) -> Harness {
    app_pump(AccessMode::TrustedLocal, move |method, _| {
        (method != silent).then(|| Ok(json!({})))
    })
}

fn key(code: KeyCode) -> InputAction {
    InputAction::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

/// Fails the test when a step holds the UI owner for longer than a frame or two.
async fn promptly<T>(what: &str, step: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_millis(200), step)
        .await
        .unwrap_or_else(|_| panic!("{what} waited on the engine"))
}

/// Waits for the read in flight to resolve, the way the loop's select does.
async fn reply(app: &mut App) -> SettleReply {
    let op = app.settle_op.as_mut().expect("a read is in flight");
    tokio::time::timeout(Duration::from_secs(5), op.future.as_mut())
        .await
        .expect("the read resolves within its own bound")
}

fn only(app: &mut App, read: &str) {
    // The handshake owes a snapshot; one is taken so only `read` is owed.
    let snapshot = serde_json::from_value(snapshot_value(0, 0, 100)).expect("a snapshot");
    app.view.apply_snapshot(&snapshot);
    app.needs_resync = false;
    app.needs_rehydrate = false;
    app.needs_pending_messages = false;
    match read {
        "state" => app.needs_resync = true,
        "history" => app.needs_rehydrate = true,
        _ => unreachable!(),
    }
}

#[tokio::test]
async fn a_silent_history_read_does_not_block_local_input() {
    let mut harness = silent_on("session/getHistory");
    let app = &mut harness.app;
    app.metadata_timeout = Duration::from_secs(5);
    only(app, "history");

    promptly("issuing the read", app.start_settle(Instant::now())).await;
    assert!(
        matches!(app.settle_op.as_ref().map(|op| &op.context), Some(SettleContext::History { .. })),
        "the conversation read is tracked, not awaited"
    );

    for c in "hello".chars() {
        promptly("typing", app.apply_input(key(KeyCode::Char(c)))).await;
    }
    promptly("moving the caret", app.apply_input(key(KeyCode::Left))).await;
    assert_eq!(app.composer.cursor_position(), (0, 4));
    promptly("moving the caret", app.apply_input(key(KeyCode::Home))).await;
    assert_eq!(app.composer.text(), "hello");
    assert_eq!(app.composer.cursor_position(), (0, 0));
    promptly("scrolling", app.apply_input(key(KeyCode::PageUp))).await;

    app.open_link_menu("https://example.com/".into(), (1, 1));
    assert!(!app.surfaces.is_empty(), "the menu is open");
    promptly("dismissing a menu", app.apply_input(key(KeyCode::Esc))).await;
    assert!(app.surfaces.is_empty(), "Esc closed the menu");

    assert!(app.settle_op.is_some(), "the read is still in flight");
}

#[tokio::test]
async fn the_timeout_failure_is_still_reported_and_backed_off() {
    let mut harness = silent_on("session/getState");
    let app = &mut harness.app;
    app.metadata_timeout = Duration::from_millis(100);
    only(app, "state");
    let start = Instant::now();

    app.start_settle(start).await;
    assert!(app.view.is_resyncing(), "the fence is held while the snapshot is coming");
    let answer = reply(app).await;
    app.on_settle_reply(answer);

    assert!(!app.view.is_resyncing(), "a failed read releases the fence");
    assert_eq!(app.resync_recovery.failures(), 1);
    let notices = notices(app);
    assert!(
        notices.iter().any(|n| n.contains("Could not read the engine's state")),
        "the failure is visible: {notices:?}"
    );

    app.start_settle(start).await;
    assert!(app.settle_op.is_none(), "no retry before the backoff");
    let asked = harness.calls.lock().unwrap().iter().filter(|m| *m == "session/getState").count();
    assert_eq!(asked, 1);
}

#[tokio::test]
async fn engine_events_wait_for_the_in_flight_read() {
    let mut harness = silent_on("session/getHistory");
    let app = &mut harness.app;
    app.metadata_timeout = Duration::from_millis(100);
    only(app, "history");
    assert!(app.accepts_engine_input());

    app.start_settle(Instant::now()).await;
    assert!(!app.accepts_engine_input(), "frames queue behind the read");

    let answer = reply(app).await;
    app.on_settle_reply(answer);
    assert!(app.accepts_engine_input());
}

#[tokio::test]
async fn a_stale_read_is_dropped_on_engine_replacement() {
    let mut harness = silent_on("session/getHistory");
    let app = &mut harness.app;
    only(app, "history");
    app.start_settle(Instant::now()).await;
    assert!(!app.needs_rehydrate, "issuing the read consumed the need");

    app.set_engine_connected(false);
    assert!(app.settle_op.is_none(), "the old engine's answer is never applied");
    assert!(app.needs_rehydrate, "the next engine is read instead");

    let mut harness = silent_on("session/getState");
    let app = &mut harness.app;
    only(app, "state");
    app.start_settle(Instant::now()).await;
    app.set_engine_connected(false);
    assert!(app.settle_op.is_none());
    assert!(!app.view.is_resyncing(), "the fence is not left held");
    assert!(app.view.needs_snapshot(), "the snapshot is still owed");
}
