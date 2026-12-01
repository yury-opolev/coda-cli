//! Finishing a turn in bounded chunks: every frame queued ahead of the
//! outcome still lands in the reply, in order, before the turn ends.

use coda_client::Inbound;
use serde_json::json;
use tokio::sync::mpsc;

use super::serve::tests::app_with;
use super::turn_finish::DRAIN_BUDGET;
use super::{App, TurnOutcome};
use crate::local::AccessMode;
use crate::state::UiEvent;
use crate::transcript::Block;

fn delta(index: usize) -> Inbound {
    Inbound::Notification {
        method: "event/assistantText".into(),
        params: Some(json!({ "delta": format!("d{index} "), "seq": index, "engineInstanceId": "e1" })),
    }
}

fn expected(count: usize) -> String {
    (1..=count).map(|index| format!("d{index} ")).collect()
}

fn assistant_texts(app: &App) -> Vec<String> {
    app.state
        .transcript
        .blocks()
        .iter()
        .filter_map(|block| match block {
            Block::Assistant { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn queued(count: usize) -> (mpsc::UnboundedSender<Inbound>, mpsc::UnboundedReceiver<Inbound>) {
    let (queue, inbound) = mpsc::unbounded_channel();
    for index in 1..=count {
        queue.send(delta(index)).expect("queued");
    }
    (queue, inbound)
}

fn ok() -> TurnOutcome {
    TurnOutcome { result: Ok(json!({})) }
}

#[tokio::test]
async fn a_large_backlog_is_applied_in_bounded_chunks_before_the_turn_finishes() {
    let mut harness = app_with(AccessMode::TrustedLocal, |_, _| json!({}));
    let app = &mut harness.app;
    app.apply(UiEvent::Submitted { text: "go".into() });
    let (queue, mut inbound) = queued(1_000);

    app.finish_turn(&mut inbound, ok());

    assert_eq!(assistant_texts(app), [expected(DRAIN_BUDGET)], "one chunk per step");
    assert!(app.state.is_busy(), "the turn waits for the rest of its frames");
    assert!(app.pending_finish.is_some());

    // Arrived after the outcome: the drain must leave it to the loop.
    queue.send(delta(1_001)).expect("queued");
    let mut steps = 1;
    while app.pending_finish.is_some() {
        app.continue_finish(&mut inbound);
        steps += 1;
        assert!(steps <= 10, "the drain never finished");
    }

    assert_eq!(steps, 1_000usize.div_ceil(DRAIN_BUDGET));
    assert_eq!(assistant_texts(app), [expected(1_000)], "one reply, in order, complete");
    assert!(!app.state.is_busy(), "the turn finished");
    assert_eq!(inbound.len(), 1, "a frame queued after the outcome was not drained");
}

#[tokio::test]
async fn a_small_backlog_finishes_the_turn_in_one_step() {
    let mut harness = app_with(AccessMode::TrustedLocal, |_, _| json!({}));
    let app = &mut harness.app;
    app.apply(UiEvent::Submitted { text: "go".into() });
    let (_queue, mut inbound) = queued(10);

    app.finish_turn(&mut inbound, ok());

    assert!(app.pending_finish.is_none());
    assert!(!app.state.is_busy());
    assert_eq!(assistant_texts(app), [expected(10)]);
}

#[tokio::test]
async fn a_disconnection_mid_drain_still_finishes_the_turn() {
    let mut harness = app_with(AccessMode::TrustedLocal, |_, _| json!({}));
    let app = &mut harness.app;
    app.apply(UiEvent::Submitted { text: "go".into() });
    let (_queue, mut inbound) = queued(1_000);

    app.finish_turn(&mut inbound, ok());
    app.engine_connected = false;
    app.continue_finish(&mut inbound);

    assert!(app.pending_finish.is_none());
    assert!(!app.state.is_busy(), "the turn finished");
    assert_eq!(assistant_texts(app), [expected(DRAIN_BUDGET)]);
    assert_eq!(inbound.len(), 1_000 - DRAIN_BUDGET, "nothing was read after the disconnection");
}
