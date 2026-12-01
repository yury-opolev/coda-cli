//! What makes the transcript lay out again, and what it costs when it does.

use coda_proto::state::{UsagePair, UsageState};
use coda_proto::Event;
use ratatui::layout::Rect;
use serde_json::json;

use super::serve::tests::{app_with, Harness};
use crate::local::AccessMode;
use crate::state::UiEvent;
use crate::transcript::Block;

const AREA: Rect = Rect { x: 0, y: 0, width: 80, height: 40 };

fn harness() -> Harness {
    let mut harness = app_with(AccessMode::ApiOnly, |_, _| json!({}));
    let transcript = &mut harness.app.state.transcript;
    transcript.push(Block::User {
        text: "explain".into(),
        timestamp: "09:41".into(),
        pending: false,
        queue_id: None,
    });
    transcript.push(Block::Assistant { text: "## Answer\n\nSome *markdown*.".into(), complete: true });
    harness
}

fn texts(harness: &Harness) -> Vec<String> {
    harness.app.rows.iter().map(|row| row.text.clone()).collect()
}

#[tokio::test]
async fn status_only_event_does_not_relayout() {
    let mut harness = harness();
    harness.app.layout_frame(AREA);
    let rows = texts(&harness);
    let passes = harness.app.state.transcript.render_passes();
    let rendered = harness.app.state.transcript.rendered_segments();

    harness.app.apply(UiEvent::UsageTotals(UsageState {
        session: Some(UsagePair { input_tokens: 1_000, output_tokens: 500, ..Default::default() }),
        ..Default::default()
    }));
    harness.app.layout_frame(AREA);

    let transcript = &harness.app.state.transcript;
    assert_eq!(transcript.render_passes(), passes, "a usage update laid the transcript out again");
    assert_eq!(transcript.rendered_segments(), rendered);
    assert_eq!(texts(&harness), rows);
}

#[tokio::test]
async fn streaming_delta_rerenders_only_the_tail() {
    let mut harness = harness();
    harness.app.apply(UiEvent::Engine(Event::AssistantText { delta: "Streaming ".into() }));
    harness.app.layout_frame(AREA);
    let passes = harness.app.state.transcript.render_passes();
    let rendered = harness.app.state.transcript.rendered_segments();

    harness.app.apply(UiEvent::Engine(Event::AssistantText { delta: "tokenful".into() }));
    harness.app.layout_frame(AREA);

    let transcript = &harness.app.state.transcript;
    let passes = transcript.render_passes() - passes;
    assert!(passes > 0, "the delta was never laid out");
    assert_eq!(
        transcript.rendered_segments() - rendered,
        passes as usize,
        "each pass re-renders the streaming tail and nothing else"
    );
    assert!(texts(&harness).iter().any(|row| row.contains("Streaming tokenful")), "{:?}", texts(&harness));
}

#[tokio::test]
async fn thinking_tick_still_updates_elapsed_row() {
    let mut harness = harness();
    harness.app.apply(UiEvent::Engine(Event::Thinking { delta: "Considering.".into() }));
    harness.app.layout_frame(AREA);
    assert!(texts(&harness).iter().any(|row| row.contains("Thinking... 0s")), "{:?}", texts(&harness));

    let later = std::time::Instant::now() + std::time::Duration::from_millis(2_500);
    assert!(harness.app.state.tick_thinking(later));
    harness.app.layout_frame(AREA);

    let rows = texts(&harness);
    assert!(rows.iter().any(|row| row.contains("Thinking... 2s")), "the live clock froze: {rows:?}");
    assert!(!rows.iter().any(|row| row.contains("Thinking... 0s")), "a stale row survived: {rows:?}");
}

#[tokio::test]
async fn a_status_only_event_keeps_a_detached_reader_on_their_anchor() {
    let mut harness = harness();
    for index in 0..40 {
        harness.app.state.transcript.push(Block::Assistant {
            text: format!("Paragraph {index} with enough words to stand on its own row."),
            complete: true,
        });
    }
    harness.app.layout_frame(AREA);
    harness.app.viewport.scroll_up(20);
    let anchor = crate::viewport::ViewportAnchor { block_index: 10, row_within_block: 0 };
    harness.app.detached_anchor = Some(anchor);
    let anchored = harness.app.block_starts[10];
    assert_ne!(harness.app.viewport.offset(), anchored, "the fixture must start away from the anchor");

    harness.app.apply(UiEvent::UsageTotals(UsageState::default()));
    harness.app.layout_frame(AREA);

    assert_eq!(harness.app.viewport.offset(), anchored, "a detached reader drifted off their anchor");
}

#[tokio::test]
async fn ctrl_l_renders_every_segment_afresh() {
    let mut harness = harness();
    harness.app.layout_frame(AREA);
    let rendered = harness.app.state.transcript.rendered_segments();

    harness.app.request_repaint();
    harness.app.layout_frame(AREA);

    assert!(
        harness.app.state.transcript.rendered_segments() >= rendered + 2,
        "Ctrl+L replayed cached rows instead of rendering them again"
    );
}
