//! Headless rendering checks.
//!
//! These drive the real draw path through ratatui's test backend, so they catch
//! layout and styling regressions that unit tests on individual rows cannot:
//! anything that panics, overflows the buffer, or writes to the wrong region
//! shows up here.

coda_test_home::guard!();

use coda_proto::events::ToolCallStatus;
use coda_proto::{Correlation, Event};
use coda_render::theme::{ColorDepth, Theme};
use coda_render::RenderLine;
use coda_tui::composer::Composer;
use coda_tui::draw;
use coda_tui::state::{PendingPrompt, UiEvent, UiState};
use coda_tui::viewport::Viewport;
use ratatui::backend::TestBackend;
use ratatui::Terminal;

/// Renders a state to a fixed-size buffer and returns the visible text rows.
fn render(state: &UiState, composer: &Composer, width: u16, height: u16) -> Vec<String> {
    let theme = Theme::warm_ember().with_depth(ColorDepth::TrueColor);
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");

    let mut viewport = Viewport::new();
    let regions = draw::layout_with_pending(
        ratatui::layout::Rect::new(0, 0, width, height),
        composer.line_count(),
        false,
        state.is_busy(),
        state.queued.len() + state.unsent.len(),
    );
    let rows = state
        .transcript
        .render(regions.transcript.width as usize, state.display_mode);
    viewport.update(rows.len(), regions.transcript.height as usize);

    terminal
        .draw(|frame| draw::draw(frame, state, composer, &viewport, &rows, &theme, std::time::Instant::now()))
        .expect("draw");

    let buffer = terminal.backend().buffer().clone();
    (0..height)
        .map(|y| {
            (0..width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect()
}

/// Renders through `draw_with_pin` directly, so a test can supply a
/// fabricated `now` (e.g. minutes in the future) without actually sleeping —
/// needed to exercise the pinned activity row's elapsed clock and phase
/// truthfully across a long silence.
fn draw_at(
    state: &UiState,
    composer: &Composer,
    width: u16,
    height: u16,
    header_id_selected: bool,
    now: std::time::Instant,
) -> Vec<String> {
    let theme = Theme::warm_ember().with_depth(ColorDepth::TrueColor);
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    let mut viewport = Viewport::new();
    let regions = draw::layout_with_pending(
        ratatui::layout::Rect::new(0, 0, width, height),
        composer.line_count(),
        false,
        state.is_busy(),
        state.queued.len() + state.unsent.len(),
    );
    let rows = state
        .transcript
        .render(regions.transcript.width as usize, state.display_mode);
    viewport.update(rows.len(), regions.transcript.height as usize);

    terminal
        .draw(|frame| {
            draw::draw_with_pin(
                frame, state, composer, &viewport, &rows, &theme, None, None, None,
                header_id_selected, now,
            );
        })
        .expect("draw");

    let buffer = terminal.backend().buffer().clone();
    (0..height)
        .map(|y| {
            (0..width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect()
}

fn fixed_clock() -> String {
    "09:41".to_string()
}

fn session() -> UiState {
    let mut state = UiState::with_clock(fixed_clock);
    state.apply(UiEvent::Connected {
        session_id: "test-session".into(),
    });
    state
}

fn correlation(id: &str) -> Correlation {
    Correlation {
        root_turn_id: Some("t1".into()),
        activity_id: Some("a1".into()),
        call_id: Some(id.into()),
        source_id: Some("root:t1".into()),
        ..Default::default()
    }
}

#[test]
fn renders_an_empty_session_without_panicking() {
    let rows = render(&session(), &Composer::new(), 80, 24);
    assert_eq!(rows.len(), 24);
    // The status bar names the current activity.
    assert!(rows[23].contains("ready"), "status bar: {:?}", rows[23]);
}

#[test]
fn renders_a_user_message_with_its_marker() {
    let mut state = session();
    state.apply(UiEvent::Submitted {
        text: "fix the build".into(),
    });

    let rows = render(&state, &Composer::new(), 80, 24);
    assert!(
        rows.iter().any(|r| r.contains("\u{276F} fix the build")),
        "no user row in {rows:?}"
    );
}

#[test]
fn renders_a_streamed_assistant_reply() {
    let mut state = session();
    state.apply(UiEvent::Submitted { text: "hello".into() });
    for delta in ["I will ", "look ", "into it."] {
        state.apply(UiEvent::Engine(Event::AssistantText {
            delta: delta.into(),
        }));
    }

    let rows = render(&state, &Composer::new(), 80, 24);
    assert!(
        rows.iter().any(|r| r.contains("I will look into it.")),
        "assistant text missing from {rows:?}"
    );
}

#[test]
fn renders_markdown_structure_in_an_assistant_reply() {
    let mut state = session();
    state.apply(UiEvent::Engine(Event::AssistantText {
        delta: "# Plan\n\n- first step\n- second step\n".into(),
    }));

    let rows = render(&state, &Composer::new(), 80, 24);
    assert!(rows.iter().any(|r| r.contains("Plan")));
    assert!(
        rows.iter().any(|r| r.contains("\u{2022} first step")),
        "bullets missing from {rows:?}"
    );
    assert!(
        !rows.iter().any(|r| r.contains("# Plan")),
        "heading marker leaked into output"
    );
}

#[test]
fn renders_a_tool_batch_summary() {
    let mut state = session();
    for (name, id) in [("read_file", "c1"), ("grep", "c2")] {
        state.apply(UiEvent::Engine(Event::ToolCall {
            tool_name: name.into(),
            input_json: "{}".into(),
            correlation: correlation(id),
        }));
        state.apply(UiEvent::Engine(Event::ToolResult {
            tool_name: name.into(),
            content: "done".into(),
            is_error: false,
            status: Some(ToolCallStatus::Succeeded),
            correlation: correlation(id),
        }));
    }
    state.apply(UiEvent::Engine(Event::TurnComplete {
        stop_reason: Some("end_turn".into()),
        interrupted: false,
        root_turn_id: None,
        activity_id: None,
    }));

    let rows = render(&state, &Composer::new(), 80, 24);
    assert!(
        rows.iter().any(|r| r.contains("Ran 2 tools")),
        "tool summary missing from {rows:?}"
    );
}

#[test]
fn renders_composer_text_with_its_prompt_glyph() {
    let mut composer = Composer::new();
    composer.set_text("what I am typing");

    let rows = render(&session(), &composer, 80, 24);
    assert!(
        rows.iter().any(|r| r.contains("\u{276F} what I am typing")),
        "composer text missing from {rows:?}"
    );
}

#[test]
fn renders_a_multiline_composer() {
    let mut composer = Composer::new();
    composer.set_text("first line\nsecond line\nthird line");

    let rows = render(&session(), &composer, 80, 24);
    assert!(rows.iter().any(|r| r.contains("first line")));
    assert!(rows.iter().any(|r| r.contains("second line")));
    assert!(rows.iter().any(|r| r.contains("third line")));
}

#[test]
fn renders_a_permission_prompt_over_the_transcript() {
    // Prompts are surfaces now, so this drives the stack the way the app does.
    let rows = render_surface(
        Box::new(coda_tui::surface::prompt::PromptSurface::new(
            PendingPrompt::Permission {
                tool: "run_command".into(),
                preview: "rm -rf build".into(),
            },
        )),
        80,
        24,
    );
    assert!(
        rows.iter().any(|r| r.contains("Permission required")),
        "prompt title missing from {rows:?}"
    );
    assert!(rows.iter().any(|r| r.contains("run_command")));
    assert!(
        rows.iter().any(|r| r.contains("y: allow")),
        "prompt hint missing from {rows:?}"
    );
}

#[test]
fn renders_a_question_prompt_with_numbered_options() {
    let rows = render_surface(
        Box::new(coda_tui::surface::prompt::PromptSurface::new(
            PendingPrompt::Question {
                question: "Which approach?".into(),
                options: vec!["rewrite".into(), "patch".into()],
                multi_select: false,
                allow_free_text: true,
                accepts_images: false,
            },
        )),
        80,
        24,
    );
    assert!(rows.iter().any(|r| r.contains("Which approach?")));
    assert!(rows.iter().any(|r| r.contains("1. rewrite")));
    assert!(rows.iter().any(|r| r.contains("2. patch")));
}

/// Selecting a span must actually change what is rendered.
///
/// The selection module was fully implemented and unit-tested, but nothing
/// drove it: mouse events only handled scroll, so `TranscriptSelection` was
/// never constructed and drag-selection silently did nothing. A test that
/// exercises the *drawing path* with a selection is what catches that, since
/// the module's own tests pass either way.
#[test]
fn a_selected_span_is_rendered_differently_from_an_unselected_one() {
    use coda_tui::selection::{SelectionPos, TranscriptSelection};

    let width = 40u16;
    let height = 10u16;
    let rows = vec![RenderLine::new("hello selectable world", coda_render::Role::Assistant)];

    let render = |selection: Option<&TranscriptSelection>| {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
        let state = session();
        let composer = Composer::new();
        let mut viewport = Viewport::new();
        viewport.update(rows.len(), height as usize);
        terminal
            .draw(|frame| {
                draw::draw_with_pin(
                    frame,
                    &state,
                    &composer,
                    &viewport,
                    &rows,
                    &Theme::default(),
                    None,
                    selection,
                    None,
                    false,
                    std::time::Instant::now(),
                );
            })
            .expect("draw");
        terminal.backend().buffer().clone()
    };

    let plain = render(None);

    let mut selection = TranscriptSelection::new();
    selection.begin(SelectionPos { row: 0, col: 0 });
    selection.update(SelectionPos { row: 0, col: 5 });
    assert!(selection.has_selection(), "the test selection must be non-empty");
    let selected = render(Some(&selection));

    assert_ne!(
        plain, selected,
        "a selection must be visible on screen; if these match, nothing drove the highlight"
    );
}

// ── Link hover ───────────────────────────────────────────────────────────────

/// Renders `rows` with `hovered` applied and returns the drawn buffer.
///
/// Goes through `draw_with_pin` — the real path — so the hover underline is
/// exercised end to end rather than by poking at an internal helper.
fn hover_buffer(
    rows: &[RenderLine],
    hovered: Option<draw::HoveredLink>,
    width: u16,
    height: u16,
) -> ratatui::buffer::Buffer {
    let theme = Theme::warm_ember().with_depth(ColorDepth::TrueColor);
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    let state = session();
    let composer = Composer::new();
    let mut viewport = Viewport::new();
    viewport.update(rows.len(), height as usize);
    terminal
        .draw(|frame| {
            draw::draw_with_pin(
                frame, &state, &composer, &viewport, rows, &theme, None, None, hovered, false,
                std::time::Instant::now(),
            );
        })
        .expect("draw");
    terminal.backend().buffer().clone()
}

/// Whether the cells spelling `needle` are underlined on the row that holds it.
///
/// Locates the run by its text so the check does not hinge on which buffer row
/// the transcript happens to start at, then reports the underline flag of each
/// of the run's cells.
fn needle_underline(buffer: &ratatui::buffer::Buffer, needle: &str, width: u16, height: u16) -> Vec<bool> {
    use ratatui::style::Modifier;
    for y in 0..height {
        let line: String = (0..width).map(|x| buffer[(x, y)].symbol()).collect();
        if let Some(byte) = line.find(needle) {
            // The transcript text here is ASCII, so a byte offset is a column.
            let start = byte as u16;
            return (start..start + needle.len() as u16)
                .map(|x| buffer[(x, y)].modifier.contains(Modifier::UNDERLINED))
                .collect();
        }
    }
    panic!("the row containing {needle:?} was not drawn");
}

/// Hovering a link underlines exactly its own cells, and moving off clears it.
///
/// This is the browser-like affordance the user asked for: the link reads as a
/// link under the pointer. The underline is applied at draw time, so a test
/// through the real draw path is what proves it actually reaches the screen.
#[test]
fn a_hovered_link_is_underlined_and_moving_off_it_removes_the_underline() {
    use coda_render::LinkSpan;

    let (width, height) = (40u16, 10u16);
    // Cells 4..8 ("docs") are the link, in the middle of ordinary prose.
    let rows = vec![RenderLine::new("see docs here", coda_render::Role::Assistant)
        .with_links(vec![LinkSpan::new(4, 8, "https://example.com/docs")])];

    let hovered = hover_buffer(&rows, Some(draw::HoveredLink { row: 0, start: 4, end: 8 }), width, height);
    assert!(
        needle_underline(&hovered, "docs", width, height).iter().all(|&u| u),
        "every cell of the hovered link must be underlined"
    );
    // The surrounding prose must not pick up the underline.
    assert!(
        needle_underline(&hovered, "see ", width, height).iter().all(|&u| !u),
        "text before the link must not be underlined"
    );

    let off = hover_buffer(&rows, None, width, height);
    assert!(
        needle_underline(&off, "docs", width, height).iter().all(|&u| !u),
        "with nothing hovered the link is not underlined"
    );
}

/// Hover is scoped to the row under the pointer, not to every matching link.
///
/// Two separate links, only one hovered: underlining both would be worse than
/// none, since it would stop the cue meaning "this is what you are about to
/// click".
#[test]
fn hovering_a_link_on_one_row_does_not_underline_another() {
    use coda_render::LinkSpan;

    let (width, height) = (40u16, 10u16);
    let rows = vec![
        RenderLine::new("go here now", coda_render::Role::Assistant)
            .with_links(vec![LinkSpan::new(3, 7, "https://a.example")]),
        RenderLine::new("or here too", coda_render::Role::Assistant)
            .with_links(vec![LinkSpan::new(3, 7, "https://b.example")]),
    ];

    // Hover the first row's link only.
    let buffer = hover_buffer(&rows, Some(draw::HoveredLink { row: 0, start: 3, end: 7 }), width, height);
    assert!(
        needle_underline(&buffer, "here", width, height).iter().all(|&u| u),
        "the hovered row's link must be underlined"
    );
    // "here too" belongs to the second row; its link cells must stay plain.
    assert!(
        needle_underline(&buffer, "here too", width, height)[..4]
            .iter()
            .all(|&u| !u),
        "an un-hovered link on another row must not be underlined"
    );
}

/// The message timestamp must never sit flush against the scrollbar, or the
/// two read as one smear of glyphs down the right edge.
#[test]
fn a_message_timestamp_keeps_a_blank_cell_clear_of_the_scrollbar() {
    let width = 60u16;
    let height = 14u16;

    let mut state = session();
    // Enough traffic to overflow the transcript, so a scrollbar is drawn.
    for i in 0..20 {
        state.apply(UiEvent::Submitted {
            text: format!("message {i}"),
        });
    }

    let theme = Theme::warm_ember().with_depth(ColorDepth::TrueColor);
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    let composer = Composer::new();

    // Laid out exactly as `draw` will, scrollbar included, so the rows are
    // wrapped to the width they are actually painted at.
    let mut viewport = Viewport::new();
    let regions = draw::layout_with_pending(
        ratatui::layout::Rect::new(0, 0, width, height),
        composer.line_count(),
        true,
        state.is_busy(),
        0,
    );
    let rows = state
        .transcript
        .render(regions.transcript.width as usize, state.display_mode);
    viewport.update(rows.len(), regions.transcript.height as usize);
    assert!(viewport.is_scrollable(), "the fixture must overflow the viewport");

    terminal
        .draw(|frame| {
            draw::draw(
                frame,
                &state,
                &composer,
                &viewport,
                &rows,
                &theme,
                std::time::Instant::now(),
            )
        })
        .expect("draw");

    let buffer = terminal.backend().buffer().clone();
    let stamped: Vec<u16> = (0..height)
        .filter(|&y| {
            (0..width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .contains("09:41")
        })
        .collect();
    assert!(!stamped.is_empty(), "no timestamped row was drawn");

    for y in stamped {
        let row: String = (0..width).map(|x| buffer[(x, y)].symbol()).collect();
        let last = buffer[(width - 1, y)].symbol().to_string();
        assert!(
            last == "\u{2588}" || last == "\u{2502}",
            "row {y} should end in the scrollbar, got {last:?} in {row:?}",
        );
        assert_eq!(
            buffer[(width - 2, y)].symbol(),
            " ",
            "row {y} must keep a blank cell between the stamp and the scrollbar: {row:?}",
        );
        assert!(
            row.ends_with("09:41 \u{2588}") || row.ends_with("09:41 \u{2502}"),
            "the stamp must sit one cell off the scrollbar: {row:?}",
        );
    }
}

/// A drawn frame must report where the transcript actually is, or a click
/// cannot be translated into a transcript row.
#[test]
fn drawing_reports_the_transcript_origin_for_mouse_mapping() {
    let width = 40u16;
    let height = 12u16;
    let rows = vec![RenderLine::new("one", coda_render::Role::Assistant), RenderLine::new("two", coda_render::Role::Assistant)];

    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    let state = session();
    let composer = Composer::new();
    let mut viewport = Viewport::new();
    viewport.update(rows.len(), height as usize);

    let mut origin = (0u16, 0u16);
    terminal
        .draw(|frame| {
            origin = draw::draw_with_pin(
                frame,
                &state,
                &composer,
                &viewport,
                &rows,
                &Theme::default(),
                None,
                None,
                None,
                false,
                std::time::Instant::now(),
            );
        })
        .expect("draw");

    assert!(origin.1 > 0, "the transcript must have a non-zero height: {origin:?}");
    assert!(
        origin.0 + origin.1 <= height,
        "the transcript must fit on screen: {origin:?} in {height}"
    );
}

#[test]
fn the_status_bar_shows_the_model_and_context_usage() {
    let mut state = session();
    state.apply(UiEvent::ModelChanged {
        id: "claude-opus-5".into(),
        context_limit: Some(200_000),
    });
    state.apply(UiEvent::Engine(Event::Usage(coda_proto::state::UsagePair::from_counts(
        2_000, 48_000, 0, 0, 1_000,
    ))));

    let rows = render(&state, &Composer::new(), 80, 24);
    let status = rows.last().expect("a status bar");
    assert!(status.contains("claude-opus-5"), "status: {status:?}");
    assert!(status.contains("context 25%"), "cached input counts: {status:?}");
}

/// The reported bug: a wholly-cached request must still fill the gauge, and
/// the counters are the session's cumulative traffic, cache included.
#[test]
fn the_status_bar_counts_cached_input_and_marks_partial_totals() {
    use coda_proto::state::{CostEstimate, UsageCoverage, UsagePair, UsageState};
    let mut state = session();
    state.apply(UiEvent::ModelChanged { id: "claude-opus-5".into(), context_limit: Some(1_000_000) });
    let last = UsagePair::from_counts(0, 200_000, 0, 0, 75);
    state.apply(UiEvent::UsageTotals(UsageState {
        last_response: Some(last),
        session: Some(UsagePair::from_counts(10, 565_000, 20_000, 0, 624)),
        session_coverage: Some(UsageCoverage::Complete),
        cost: Some(CostEstimate { total_usd: 0.5, complete: true, ..Default::default() }),
        ..Default::default()
    }));
    let rows = render(&state, &Composer::new(), 120, 24);
    let status = rows.last().expect("a status bar");
    assert!(status.contains("context 20%"), "status: {status:?}");
    assert!(status.contains("585k in"), "status: {status:?}");
    assert!(status.contains("624 out"), "status: {status:?}");
    assert!(status.contains("$0.50"), "status: {status:?}");

    state.apply(UiEvent::UsageTotals(UsageState {
        last_response: Some(last),
        last_response_stale: true,
        session: Some(UsagePair::from_counts(10, 565_000, 20_000, 0, 624)),
        session_coverage: Some(UsageCoverage::Partial),
        cost: Some(CostEstimate { total_usd: 0.5, complete: false, ..Default::default() }),
        ..Default::default()
    }));
    let rows = render(&state, &Composer::new(), 120, 24);
    let status = rows.last().expect("a status bar");
    assert!(status.contains("context ~20%"), "a past measurement is marked: {status:?}");
    assert!(status.contains("585k+ in"), "partial totals are a lower bound: {status:?}");
    assert!(status.contains("$0.50+"), "status: {status:?}");
}

#[test]
fn the_status_bar_reports_queued_messages() {
    let mut state = session();
    state.apply(UiEvent::Submitted { text: "go".into() });
    state.apply(UiEvent::Queued {
        text: "and then this".into(),
        id: Some("s1".into()),
        images: Vec::new(),
    });

    let rows = render(&state, &Composer::new(), 80, 24);
    assert!(
        rows.last().expect("status").contains("1 queued"),
        "status: {:?}",
        rows.last()
    );
}

#[test]
fn a_queued_message_with_images_shows_their_count_and_markers() {
    let mut state = session();
    state.apply(UiEvent::Submitted { text: "go".into() });
    let png = coda_proto::messages::WireImage { media_type: "image/png".into(), base64: "AAAA".into() };
    state.apply(UiEvent::Queued {
        text: "the failing screen [\u{1F4F7} coda-image-abc.png]".into(),
        id: Some("s1".into()),
        images: vec![png.clone(), png],
    });

    let rows = render(&state, &Composer::new(), 100, 24);
    let pending = rows.iter().find(|r| r.contains("[pending")).expect("a pending row");
    assert!(pending.contains("[pending · 2 images]"), "{pending:?}");
    assert!(pending.contains("coda-image-abc.png"), "the marker stays recognisable: {pending:?}");
}

#[test]
fn renders_an_error_notice() {
    let mut state = session();
    state.apply(UiEvent::Engine(Event::Error {
        message: "provider returned 400".into(),
    }));

    let rows = render(&state, &Composer::new(), 80, 24);
    assert!(rows.iter().any(|r| r.contains("provider returned 400")));
}

#[test]
fn renders_at_every_reasonable_terminal_size() {
    let mut state = session();
    state.apply(UiEvent::Submitted {
        text: "a message long enough to need wrapping in a narrow terminal".into(),
    });
    state.apply(UiEvent::Engine(Event::AssistantText {
        delta: "# Heading\n\nSome body text.\n\n```rust\nlet x = 1;\n```\n".into(),
    }));
    state.apply(UiEvent::Engine(Event::ToolCall {
        tool_name: "run_command".into(),
        input_json: r#"{"command":"cargo test --all-features"}"#.into(),
        correlation: correlation("c1"),
    }));

    let mut composer = Composer::new();
    composer.set_text("draft\nsecond line");

    // A terminal can be resized to anything; none of these may panic or
    // produce a buffer of the wrong shape.
    for width in [20u16, 40, 80, 200] {
        for height in [6u16, 10, 24, 60] {
            let rows = render(&state, &composer, width, height);
            assert_eq!(rows.len(), height as usize, "wrong row count at {width}x{height}");
            for row in &rows {
                assert!(
                    row.chars().count() <= width as usize,
                    "row overflows at {width}x{height}: {row:?}"
                );
            }
        }
    }
}

#[test]
fn renders_a_diff_tool_result_in_full_mode() {
    let mut state = session();
    state.apply(UiEvent::DisplayModeChanged(
        coda_render::tool::ToolDisplayMode::Full,
    ));
    state.apply(UiEvent::Engine(Event::ToolCall {
        tool_name: "edit".into(),
        input_json: r#"{"path":"src/main.rs"}"#.into(),
        correlation: correlation("c1"),
    }));
    state.apply(UiEvent::Engine(Event::ToolResult {
        tool_name: "edit".into(),
        content: "--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1 +1 @@\n-old line\n+new line\n"
            .into(),
        is_error: false,
        status: Some(ToolCallStatus::Succeeded),
        correlation: correlation("c1"),
    }));

    let rows = render(&state, &Composer::new(), 80, 30);
    assert!(
        rows.iter().any(|r| r.contains("Update(src/main.rs)")),
        "diff header missing from {rows:?}"
    );
    assert!(rows.iter().any(|r| r.contains("+ new line")));
    assert!(rows.iter().any(|r| r.contains("- old line")));
}

/// Renders an overlay over a session, returning the visible rows.
fn render_with_browser(browser: &coda_tui::overlay::Browser, width: u16, height: u16) -> Vec<String> {
    let theme = Theme::warm_ember().with_depth(ColorDepth::TrueColor);
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    let state = session();
    let composer = Composer::new();
    let mut viewport = Viewport::new();
    viewport.update(0, 1);

    terminal
        .draw(|frame| {
            draw::draw(frame, &state, &composer, &viewport, &[], &theme, std::time::Instant::now());
            // Browsers are surfaces now; drive the stack the way the app does.
            let mut stack = coda_tui::surface::stack::SurfaceStack::default();
            stack.push(Box::new(coda_tui::surface::browser::BrowserSurface::new(
                coda_tui::surface::browser::BrowserKind::Models,
                browser.clone(),
            )));
            for rendered in stack.render(frame.area(), &theme) {
                draw::draw_surface(frame, &rendered, &theme);
            }
        })
        .expect("draw");

    let buffer = terminal.backend().buffer().clone();
    (0..height)
        .map(|y| {
            (0..width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect()
}

#[test]
fn renders_a_model_browser_overlay() {
    let models: Vec<coda_proto::messages::WireModel> = serde_json::from_value(serde_json::json!([
        { "id": "claude-opus-5", "displayName": "Claude Opus 5", "contextLimit": 200000 },
        { "id": "gpt-5.6-sol", "displayName": "GPT-5.6 Sol", "contextLimit": 400000 }
    ]))
    .expect("models");

    let browser = coda_tui::browsers::models(&models, Some("claude-opus-5"), "live");
    let rows = render_with_browser(&browser, 90, 20);
    let screen = rows.join("\n");

    assert!(screen.contains("Models"), "no title in\n{screen}");
    assert!(screen.contains("claude-opus-5"), "no rows in\n{screen}");
    assert!(screen.contains("200K"), "no context size in\n{screen}");
    assert!(screen.contains("Esc q close"), "no footer in\n{screen}");
}

#[test]
fn renders_a_browser_detail_pane() {
    let skills: Vec<coda_proto::messages::WireSkill> = serde_json::from_value(serde_json::json!([
        { "name": "pdf", "description": "PDF tools", "enabled": true, "userInvocable": true }
    ]))
    .expect("skills");

    let mut browser = coda_tui::browsers::skills(&skills);
    browser.handle(crossterm::event::KeyEvent::new(
        crossterm::event::KeyCode::Enter,
        crossterm::event::KeyModifiers::NONE,
    ));

    let screen = render_with_browser(&browser, 90, 20).join("\n");
    assert!(screen.contains("user-invocable yes"), "no detail in\n{screen}");
}

#[test]
fn an_overlay_renders_at_every_reasonable_size() {
    let skills: Vec<coda_proto::messages::WireSkill> = serde_json::from_value(serde_json::json!([
        { "name": "a", "description": "first", "enabled": true },
        { "name": "b", "description": "second", "enabled": false }
    ]))
    .expect("skills");
    let browser = coda_tui::browsers::skills(&skills);

    for width in [20u16, 40, 90, 200] {
        for height in [6u16, 12, 40] {
            let rows = render_with_browser(&browser, width, height);
            assert_eq!(rows.len(), height as usize);
            for row in &rows {
                assert!(
                    row.chars().count() <= width as usize,
                    "overlay row overflows at {width}x{height}: {row:?}"
                );
            }
        }
    }
}

#[test]
fn the_composer_panel_is_edged_with_half_blocks() {
    let state = session();
    let composer = Composer::new();
    let lines = render(&state, &composer, 40, 12);

    // The panel sits above the one-row status bar: bottom edge at height - 2,
    // top edge two rows above that for a single-line composer.
    let bottom_edge = &lines[lines.len() - 2];
    let top_edge = &lines[lines.len() - 4];

    assert!(
        top_edge.chars().all(|c| c == '\u{2584}') && !top_edge.is_empty(),
        "top edge should be lower half blocks, got {top_edge:?}"
    );
    assert!(
        bottom_edge.chars().all(|c| c == '\u{2580}') && !bottom_edge.is_empty(),
        "bottom edge should be upper half blocks, got {bottom_edge:?}"
    );
}

#[test]
fn the_startup_banner_renders_in_the_transcript() {
    let mut state = session();
    state.transcript.push(coda_tui::transcript::Block::Banner {
        wordmark: vec!["WORDMARK".to_string()],
        details: vec![String::new(), "cwd: /tmp/project".to_string()],
    });

    let composer = Composer::new();
    let lines = render(&state, &composer, 60, 16).join("\n");

    assert!(lines.contains("WORDMARK"), "wordmark missing from {lines:?}");
    assert!(lines.contains("cwd: /tmp/project"), "details missing from {lines:?}");
}

#[test]
fn the_composer_prompt_is_inset_from_the_edge() {
    let state = session();
    let mut composer = Composer::new();
    composer.insert("hi");
    let lines = render(&state, &composer, 40, 12);

    // The prompt row sits between the two half-block edges.
    let prompt_row = &lines[lines.len() - 3];
    assert_eq!(
        prompt_row, " \u{276F} hi",
        "prompt should be inset by one space, got {prompt_row:?}"
    );
}

/// Renders a surface through the real stack, exactly as the app does.
///
/// Driving the stack rather than calling the draw helper directly is what
/// makes this an integration test: a surface that is never reached by the
/// stack would still pass a test that rendered it by hand.
fn render_surface(
    surface: Box<dyn coda_tui::surface::Surface>,
    width: u16,
    height: u16,
) -> Vec<String> {
    let theme = Theme::warm_ember().with_depth(ColorDepth::TrueColor);
    let mut stack = coda_tui::surface::stack::SurfaceStack::default();
    stack.push(surface);

    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    terminal
        .draw(|frame| {
            for rendered in stack.render(frame.area(), &theme) {
                draw::draw_surface(frame, &rendered, &theme);
            }
        })
        .expect("draw");

    let buffer = terminal.backend().buffer().clone();
    (0..height)
        .map(|y| {
            (0..width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect()
}

fn settings_surface() -> coda_tui::surface::settings::SettingsSurface {
    coda_tui::surface::settings::SettingsSurface::new(&coda_tui::config::Settings::empty_at(
        std::env::temp_dir().join("coda-render-surface-test.json"),
    ))
}

#[test]
fn a_surface_renders_its_controls_inside_a_padded_modal() {
    let lines = render_surface(Box::new(settings_surface()), 70, 34);
    let joined = lines.join("\n");

    assert!(joined.contains("Settings"), "title missing");
    assert!(joined.contains("Permission mode"), "radio group missing");
    assert!(joined.contains("Theme"), "select missing");
    assert!(joined.contains("Telemetry"), "switch missing");
    assert!(joined.contains('\u{276F}'), "focus marker missing");

    // Border column, one padding column, then content: no control may start
    // flush against the border.
    let content_row = lines
        .iter()
        .find(|row| row.contains("Permission mode"))
        .expect("the radio group row");
    // Char-wise, not byte-wise: the border glyph is three bytes wide.
    let after_border: String = content_row
        .chars()
        .skip_while(|c| *c != '\u{2502}')
        .skip(1)
        .collect();
    assert!(
        after_border.starts_with(' '),
        "no padding between border and content in {content_row:?}"
    );
}

#[test]
fn a_surface_shows_exactly_one_focus_marker() {
    let markers = render_surface(Box::new(settings_surface()), 70, 34)
        .iter()
        .filter(|row| row.contains('\u{276F}'))
        .count();
    assert_eq!(markers, 1, "expected one focused control, found {markers}");
}

#[test]
fn a_surface_keeps_a_focused_caretless_control_on_screen() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use coda_tui::surface::Surface;

    let mut surface = settings_surface();
    // Tab to the telemetry switch: the last control, and the one with no
    // caret. A caret-based scroll would lose it exactly when focused.
    while surface.form().focused_index() + 1 < surface.form().len() {
        surface.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    }

    let joined = render_surface(Box::new(surface), 70, 20).join("\n");
    assert!(
        joined.contains("Telemetry"),
        "the focused switch was scrolled out of sight:\n{joined}"
    );
}

#[test]
fn a_surface_shows_its_own_hints() {
    // The footer comes from the surface, so a new surface cannot forget it.
    let joined = render_surface(Box::new(settings_surface()), 70, 34).join("\n");
    assert!(joined.contains("Esc: cancel"), "hints missing:\n{joined}");
}
/// The completion popup must actually reach the screen.
///
/// It was fully implemented in `composer` and driven by `refresh_completions`,
/// but nothing drew it — so it was invisible *and* it swallowed Enter, which
/// made every slash command appear to do nothing. The module's own tests
/// passed throughout. Only a test that exercises the drawing path catches it.
#[test]
fn the_completion_popup_is_drawn_above_the_composer() {
    use coda_tui::composer::Completion;

    let state = session();
    let mut composer = Composer::new();
    composer.insert("/yo");
    composer.set_completions(
        vec![
            Completion::new("/yolo", Some("Skip permission prompts.".into())),
            Completion::new("/yank", Some("Copy the transcript.".into())),
        ],
        (0, 3),
    );

    let joined = render(&state, &composer, 80, 24).join("\n");
    assert!(joined.contains("/yolo"), "the popup never reached the screen:\n{joined}");
    assert!(joined.contains("/yank"), "only one candidate was drawn:\n{joined}");
    assert!(
        joined.contains("Skip permission prompts."),
        "the description was dropped:\n{joined}"
    );
}

#[test]
fn the_completion_popup_moves_its_mark_with_the_selection() {
    use coda_tui::composer::Completion;

    let state = session();
    let mut composer = Composer::new();
    composer.insert("/y");
    let candidates = vec![
        Completion::new("/yolo", None),
        Completion::new("/yank", None),
    ];
    composer.set_completions(candidates.clone(), (0, 2));

    // Marked on open, on the first candidate: Tab and Enter both act on it
    // straight away, so a list with nothing marked gives no sign of what
    // they will take.
    let opened = render(&state, &composer, 80, 24);
    let marked = |screen: &[String]| -> String {
        screen
            .iter()
            .find(|row| row.contains('\u{203A}'))
            .unwrap_or_else(|| panic!("nothing was marked:\n{}", screen.join("\n")))
            .clone()
    };
    assert!(marked(&opened).contains("/yolo"), "{:?}", marked(&opened));

    composer.completion_next();
    let moved = render(&state, &composer, 80, 24);
    assert!(marked(&moved).contains("/yank"), "{:?}", marked(&moved));
}

#[test]
fn the_pinned_activity_row_animates_while_the_status_bar_no_longer_does() {
    // The composer used to swap its prompt marker for an ellipsis, which said
    // "busy" in the one place the user is being invited to type -- and said it
    // without moving, so it read as a disabled input rather than as progress.
    // Progress now belongs to the pinned activity row above the composer; the
    // status bar keeps naming the activity but must never animate a second
    // spinner alongside it.
    use coda_tui::render::glyphs;

    let mut state = session();
    state.apply(UiEvent::Submitted { text: "go".into() });
    assert!(state.is_busy(), "submitting should start a turn");

    let composer = Composer::new();
    let activity_row = |state: &UiState| {
        render(state, &composer, 80, 10)
            .into_iter()
            .find(|row| row.contains("Working"))
            .expect("no pinned activity row said 'Working'")
    };

    let mut seen = std::collections::HashSet::new();
    for frame in 0..glyphs::SPINNER.len() {
        state.spinner = frame;
        let row = activity_row(&state);
        let glyph = glyphs::SPINNER[frame];
        assert!(
            row.contains(glyph),
            "frame {frame} did not draw {glyph:?} on the activity row: {row:?}"
        );
        seen.insert(glyph);
    }
    assert!(seen.len() > 1, "a spinner that never changes is not animated");

    let screen = render(&state, &composer, 80, 10);
    let status_row = screen
        .iter()
        .rev()
        .find(|row| row.contains("working"))
        .expect("no status row said 'working'");
    for glyph in glyphs::SPINNER {
        assert!(
            !status_row.contains(glyph),
            "the status bar drew a second spinner: {status_row:?}"
        );
    }

    // The composer keeps its prompt marker throughout: it still accepts
    // typing while a turn runs, and the queue counter proves it.
    assert!(
        screen.iter().any(|row| row.contains(glyphs::PROMPT)),
        "the composer lost its prompt marker while busy: {screen:?}"
    );
}

#[test]
fn the_status_bar_is_still_while_waiting_on_the_user() {
    // A spinner means "I am working on it". Spinning while blocked on a
    // permission prompt claims progress that is not happening, and invites
    // the user to wait for something only they can unblock.
    use coda_tui::render::glyphs;

    let mut state = session();
    let composer = Composer::new();

    for frame in 0..glyphs::SPINNER.len() {
        state.spinner = frame;
        let screen = render(&state, &composer, 80, 10).join("\n");
        for glyph in glyphs::SPINNER {
            assert!(
                !screen.contains(glyph),
                "an idle session drew the spinner frame {glyph:?}"
            );
        }
    }
}

#[test]
fn the_completion_popup_highlights_a_candidate_as_soon_as_it_opens() {
    // The popup used to show nothing highlighted until the selection was
    // moved, so on opening there was no sign of what Tab would take or what
    // Enter would run -- both act on the first candidate from the moment the
    // list appears.
    use coda_tui::composer::Completion;
    use coda_tui::render::glyphs;

    let state = session();
    let mut composer = Composer::new();
    composer.insert("/mo");
    composer.set_completions(
        vec![
            Completion::new("/model", Some("Switch the model.".into())),
            Completion::new("/models", Some("List the models.".into())),
        ],
        (0, 3),
    );

    let screen = render(&state, &composer, 80, 14);
    let marked: Vec<&String> = screen
        .iter()
        .filter(|row| row.contains(glyphs::OPTION_MARKER.trim_end()))
        .collect();

    assert_eq!(
        marked.len(),
        1,
        "exactly one candidate should be marked on open: {screen:?}"
    );
    assert!(
        marked[0].contains("/model"),
        "the first candidate should be the marked one: {:?}",
        marked[0]
    );
}

#[test]
fn the_header_names_the_session_so_resume_can_be_typed_from_it() {
    // The exit summary prints `coda --resume <id>`, but only on the way out.
    // During the session the id was nowhere on screen, so getting back to a
    // conversation meant hunting through scrollback for it.
    let state = session();
    let composer = Composer::new();
    let screen = render(&state, &composer, 100, 24);

    let header = &screen[0];
    assert!(
        header.contains("test-session"),
        "the header does not name the session: {header:?}"
    );
    assert!(
        header.contains(coda_tui::branding::version()),
        "the header does not give the version: {header:?}"
    );
}

#[test]
fn the_hint_line_reports_what_arrived_while_scrolled_away() {
    // The whole point of holding position: say what was missed, and how to
    // catch up, rather than yanking the reader to the bottom.
    use coda_render::theme::{ColorDepth, Theme};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let mut state = session();
    for i in 0..200 {
        state.apply(UiEvent::Engine(Event::AssistantText {
            delta: format!("line {i}\n"),
        }));
    }

    let composer = Composer::new();
    let theme = Theme::warm_ember().with_depth(ColorDepth::TrueColor);
    let mut terminal = Terminal::new(TestBackend::new(100, 24)).expect("terminal");

    let regions = draw::layout(ratatui::layout::Rect::new(0, 0, 100, 24), 1, true, state.is_busy());
    let rows = state
        .transcript
        .render(regions.transcript.width as usize, state.display_mode);

    let mut viewport = Viewport::new();
    viewport.update(rows.len(), regions.transcript.height as usize);
    viewport.scroll_up(30);
    assert!(!viewport.is_following(), "scrolling up must detach");

    // More arrives while the reader is away.
    let anchor = viewport.offset();
    viewport.update_with_anchor(rows.len() + 12, regions.transcript.height as usize, anchor);

    terminal
        .draw(|frame| draw::draw(frame, &state, &composer, &viewport, &rows, &theme, std::time::Instant::now()))
        .expect("draw");

    let buffer = terminal.backend().buffer().clone();
    let screen: Vec<String> = (0..24)
        .map(|y| {
            (0..100)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect();

    let hint = screen
        .iter()
        .find(|row| row.contains("new lines below"))
        .unwrap_or_else(|| panic!("nothing told the reader anything arrived:\n{}", screen.join("\n")));
    assert!(hint.contains("12"), "the count is wrong: {hint:?}");
    assert!(hint.contains("Ctrl+End"), "no way to catch up was offered: {hint:?}");
}

#[test]
fn the_way_back_stays_offered_while_scrolled_away() {
    // Not only while something is arriving. A reader who has stopped
    // following has no other sign that the view is frozen, so the way back
    // has to stay on screen for as long as it applies.
    use coda_render::theme::{ColorDepth, Theme};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let mut state = session();
    for i in 0..200 {
        state.apply(UiEvent::Engine(Event::AssistantText { delta: format!("line {i}\n") }));
    }

    let composer = Composer::new();
    let theme = Theme::warm_ember().with_depth(ColorDepth::TrueColor);
    let mut terminal = Terminal::new(TestBackend::new(100, 24)).expect("terminal");
    let regions = draw::layout(ratatui::layout::Rect::new(0, 0, 100, 24), 1, true, state.is_busy());
    let rows = state
        .transcript
        .render(regions.transcript.width as usize, state.display_mode);

    let mut viewport = Viewport::new();
    viewport.update(rows.len(), regions.transcript.height as usize);
    viewport.scroll_up(30);
    assert_eq!(viewport.unread(), 0, "nothing has arrived yet");

    terminal
        .draw(|frame| draw::draw(frame, &state, &composer, &viewport, &rows, &theme, std::time::Instant::now()))
        .expect("draw");

    let buffer = terminal.backend().buffer().clone();
    let screen: Vec<String> = (0..24)
        .map(|y| (0..100).map(|x| buffer[(x, y)].symbol()).collect::<String>())
        .collect();

    let hint = screen
        .iter()
        .find(|row| row.contains("Ctrl+End"))
        .unwrap_or_else(|| panic!("no way back was offered:\n{}", screen.join("\n")));
    assert!(!hint.contains("new lines below"), "claimed arrivals that did not happen: {hint:?}");

    // Centred: it belongs to the screen, not to the column of text below it.
    let left = hint.len() - hint.trim_start().len();
    let right = hint.len() - hint.trim_end().len();
    assert!(
        left.abs_diff(right) <= 1,
        "the hint is not centred (left {left}, right {right})"
    );
}

// -- Pinned activity row (B) -------------------------------------------------

#[test]
fn submitted_shows_the_pinned_activity_row_at_zero_seconds_before_any_engine_event() {
    let mut state = session();
    let now = std::time::Instant::now();
    state.apply(UiEvent::Submitted { text: "go".into() });
    let composer = Composer::new();

    let screen = draw_at(&state, &composer, 80, 24, false, now);
    let row = screen
        .iter()
        .find(|r| r.contains("Working"))
        .unwrap_or_else(|| panic!("no pinned activity row above the composer:\n{}", screen.join("\n")));
    assert!(row.contains('0'), "expected a zero-second reading: {row:?}");
    assert!(!row.contains("tok"), "no Usage event has arrived yet: {row:?}");
}

#[test]
fn the_pinned_activity_row_survives_a_detached_viewport() {
    // Scrolled away from the bottom must not hide live progress: the row is
    // drawn independently of the transcript's own scroll position.
    let mut state = session();
    for i in 0..200 {
        state.apply(UiEvent::Engine(Event::AssistantText { delta: format!("line {i}\n") }));
    }
    state.apply(UiEvent::Submitted { text: "go".into() });
    let composer = Composer::new();

    let theme = Theme::warm_ember().with_depth(ColorDepth::TrueColor);
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
    let regions = draw::layout(ratatui::layout::Rect::new(0, 0, 80, 24), 1, false, state.is_busy());
    let rows = state.transcript.render(regions.transcript.width as usize, state.display_mode);
    let mut viewport = Viewport::new();
    viewport.update(rows.len(), regions.transcript.height as usize);
    viewport.scroll_up(30);
    assert!(!viewport.is_following(), "the viewport must have detached");

    terminal
        .draw(|frame| {
            draw::draw_with_pin(
                frame, &state, &composer, &viewport, &rows, &theme, None, None, None, false,
                std::time::Instant::now(),
            );
        })
        .expect("draw");
    let buffer = terminal.backend().buffer().clone();
    let screen: Vec<String> = (0..24)
        .map(|y| (0..80).map(|x| buffer[(x, y)].symbol()).collect::<String>())
        .collect();

    assert!(
        screen.iter().any(|r| r.contains("Working")),
        "the pinned row must show even while the viewport is detached:\n{}",
        screen.join("\n")
    );
}

#[test]
fn a_long_silence_advances_the_pinned_elapsed_clock_then_late_thinking_changes_the_phase() {
    let mut state = session();
    let before = std::time::Instant::now();
    state.apply(UiEvent::Submitted { text: "go".into() });
    let composer = Composer::new();

    let later = before + std::time::Duration::from_secs(65);
    let screen = draw_at(&state, &composer, 80, 24, false, later);
    let row = screen
        .iter()
        .find(|r| r.contains("Working"))
        .unwrap_or_else(|| panic!("no pinned row:\n{}", screen.join("\n")));
    // "1:0x": tolerant of a few milliseconds of scheduling skew between
    // capturing `before` and the state's own `Instant::now()` on Submitted.
    assert!(row.contains("1:0"), "expected a minute:second reading: {row:?}");

    // Late `Thinking` after the long silence must still flip the truthful phase.
    state.apply(UiEvent::Engine(Event::Thinking { delta: "hmm".into() }));
    let screen = draw_at(&state, &composer, 80, 24, false, later + std::time::Duration::from_secs(1));
    assert!(
        screen.iter().any(|r| r.contains("Thinking")),
        "late Thinking did not change the pinned phase:\n{}",
        screen.join("\n")
    );
}

#[test]
fn the_pinned_row_names_the_queue_instead_of_a_transcript_bubble() {
    let mut state = session();
    state.apply(UiEvent::Submitted { text: "go".into() });
    state.apply(UiEvent::Queued { text: "steer this in".into(), id: Some("s1".into()), images: Vec::new() });
    let composer = Composer::new();

    let screen = draw_at(&state, &composer, 80, 24, false, std::time::Instant::now());
    let row = screen
        .iter()
        .find(|r| r.contains("Working"))
        .expect("pinned row");
    assert!(row.contains("1 queued"), "{row:?}");
    let regions = draw::layout_with_pending(
        ratatui::layout::Rect::new(0, 0, 80, 24), composer.line_count(), false,
        state.is_busy(), state.queued.len(),
    );
    assert!(
        !screen[regions.transcript.y as usize..regions.transcript.bottom() as usize]
            .iter().any(|r| r.contains("steer this in")),
        "a queued message must never appear as a transcript bubble:\n{}",
        screen.join("\n")
    );
    assert!(screen.iter().any(|r| r.contains("[pending] steer this in")));
}

#[test]
fn a_delayed_delivery_mid_stream_renders_as_one_assistant_block_then_the_delivered_message() {
    let mut state = session();
    state.apply(UiEvent::Submitted { text: "go".into() });
    state.apply(UiEvent::Engine(Event::AssistantText { delta: "a".into() }));
    state.apply(UiEvent::Queued { text: "steered".into(), id: Some("s1".into()), images: Vec::new() });
    state.apply(UiEvent::Engine(Event::SteeringDelivered { message_ids: vec!["s1".into()] }));
    state.apply(UiEvent::Engine(Event::AssistantText { delta: "b".into() }));
    state.apply(UiEvent::Engine(Event::TurnComplete {
        stop_reason: Some("end_turn".into()),
        interrupted: false,
        root_turn_id: None,
        activity_id: None,
    }));

    let rows = render(&state, &Composer::new(), 80, 40);
    assert!(rows.iter().any(|r| r.contains("ab")), "the reply must merge into one block: {rows:?}");
    assert!(rows.iter().any(|r| r.contains("steered")), "the delivered message must still appear: {rows:?}");
}

#[test]
fn no_panic_at_extreme_terminal_sizes_while_busy() {
    let mut state = session();
    state.apply(UiEvent::Submitted { text: "go".into() });
    let composer = Composer::new();
    for (w, h) in [(1u16, 1u16), (40, 8), (80, 24)] {
        let _ = draw_at(&state, &composer, w, h, false, std::time::Instant::now());
    }
}

// -- Header session-id selection (E) -----------------------------------------

/// Like `draw_at`, but returns the raw styled buffer rather than plain text,
/// so a selection that only changes styling (not glyphs) is still visible to
/// the comparison.
fn draw_at_buffer(
    state: &UiState,
    composer: &Composer,
    width: u16,
    height: u16,
    header_id_selected: bool,
) -> ratatui::buffer::Buffer {
    let theme = Theme::warm_ember().with_depth(ColorDepth::TrueColor);
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    let mut viewport = Viewport::new();
    let regions = draw::layout(
        ratatui::layout::Rect::new(0, 0, width, height),
        composer.line_count(),
        false,
        state.is_busy(),
    );
    let rows = state
        .transcript
        .render(regions.transcript.width as usize, state.display_mode);
    viewport.update(rows.len(), regions.transcript.height as usize);
    terminal
        .draw(|frame| {
            draw::draw_with_pin(
                frame, state, composer, &viewport, &rows, &theme, None, None, None,
                header_id_selected, std::time::Instant::now(),
            );
        })
        .expect("draw");
    terminal.backend().buffer().clone()
}

#[test]
fn a_selected_header_id_is_rendered_differently_from_an_unselected_one() {
    let state = session();
    let composer = Composer::new();

    let plain = draw_at_buffer(&state, &composer, 80, 24, false);
    let selected = draw_at_buffer(&state, &composer, 80, 24, true);

    assert_ne!(
        plain, selected,
        "a header selection must be visible on screen; if these match, nothing drew the highlight"
    );
}

#[test]
fn a_narrow_header_with_no_room_for_the_id_has_no_selection_effect() {
    // Below MIN_ROWS_FOR_CHROME the header disappears entirely, so selecting
    // it can draw nothing — there is nothing to select.
    let state = session();
    let composer = Composer::new();
    let plain = draw_at_buffer(&state, &composer, 80, 8, false);
    let selected = draw_at_buffer(&state, &composer, 80, 8, true);
    assert_eq!(plain, selected, "no header row exists at this height to highlight");
}

// -- Cards presentation (C), through the real draw path ----------------------

#[test]
fn completed_tool_runs_render_one_expandable_summary() {
    let mut state = session();
    state.apply(UiEvent::Submitted { text: "inspect files".into() });
    for (index, name) in ["read_file", "grep", "glob"].into_iter().enumerate() {
        let correlation = Correlation {
            root_turn_id: Some(format!("batch-root-{index}")),
            activity_id: Some(format!("activity-{index}")),
            // Current Rust engine metadata uses a fresh root per batch and
            // carries the call ID in source_id (call_id is absent).
            source_id: Some(format!("call-{index}")),
            ..Default::default()
        };
        state.apply(UiEvent::Engine(Event::ToolCall {
            tool_name: name.into(), input_json: "{}".into(), correlation: correlation.clone(),
        }));
        state.apply(UiEvent::Engine(Event::ToolResult {
            tool_name: name.into(), content: format!("result-{index}"), is_error: false,
            status: Some(ToolCallStatus::Succeeded), correlation,
        }));
    }
    state.apply(UiEvent::TurnFinished { interrupted: false, error: None });
    let screen = render(&state, &Composer::new(), 80, 30);
    assert_eq!(screen.iter().filter(|row| row.contains("Ran 3 tools")).count(), 1);
    assert!(!screen.iter().any(|row| row.contains("Ran 1 tool")));
    assert!(!screen.iter().any(|row| row.contains("result-0")));
    state.apply(UiEvent::ToolGroupFoldToggled { block: 3 });
    let screen = render(&state, &Composer::new(), 80, 30);
    for index in 0..3 {
        assert!(screen.iter().any(|row| row.contains(&format!("result-{index}"))));
    }
}

#[test]
fn pending_text_is_visible_without_splitting_streaming_reply() {
    let mut state = session();
    state.apply(UiEvent::Submitted { text: "question".into() });
    state.apply(UiEvent::Engine(Event::AssistantText { delta: "first ".into() }));
    state.apply(UiEvent::Queued { text: "please adjust the title".into(), id: Some("q1".into()), images: Vec::new() });
    state.apply(UiEvent::Engine(Event::AssistantText { delta: "second".into() }));
    let screen = render(&state, &Composer::new(), 80, 24);
    assert!(screen.iter().any(|line| line.contains("[pending] please adjust the title")), "{}", screen.join("\n"));
    assert!(screen.iter().any(|line| line.contains("first second")));
    assert!(!screen.iter().any(|line| line.contains("Up on empty input")));
    assert!(screen.iter().any(|line| line.contains("Responding")));
}

#[test]
fn pending_queue_sits_below_activity_with_one_blank_line_above_and_below() {
    for count in [1, 8] {
        for (label, event) in [
            ("Working", None),
            ("Thinking", Some(Event::Thinking { delta: "considering".into() })),
            ("Responding", Some(Event::AssistantText { delta: "answering".into() })),
        ] {
            let mut state = session();
            state.apply(UiEvent::Submitted { text: "question".into() });
            if let Some(event) = event {
                state.apply(UiEvent::Engine(event));
            }
            for index in 0..count {
                state.apply(UiEvent::Queued {
                    text: format!("follow up {index}"),
                    id: Some(format!("q{index}")),
                    images: Vec::new(),
                });
            }
            let screen = render(&state, &Composer::new(), 80, 24);
            let regions = draw::layout_with_pending(
                ratatui::layout::Rect::new(0, 0, 80, 24), 1, false, true, count,
            );
            let activity = regions.activity.unwrap();
            let pending = regions.pending.unwrap();
            assert!(screen[activity.y as usize].contains(label));
            assert_eq!(pending.y, activity.bottom() + 1);
            assert!(screen[(pending.y - 1) as usize].trim().is_empty());
            assert!(screen[pending.bottom() as usize].trim().is_empty());
            assert_eq!(regions.composer.y, pending.bottom() + 1);
            assert!(screen[pending.y as usize].contains("[pending] follow up 0"));
        }
    }
}

#[test]
fn recovery_previews_do_not_claim_an_unknown_delivery_was_not_sent() {
    let mut state = session();
    state.apply(UiEvent::Submitted { text: "question".into() });
    state.apply(UiEvent::Queued { text: "recover this".into(), id: Some("q1".into()), images: Vec::new() });
    state.apply(UiEvent::TurnFinished { interrupted: true, error: None });
    let screen = render(&state, &Composer::new(), 80, 24);
    assert!(screen.iter().any(|line| line.contains("[recoverable] recover this")));
}

#[test]
fn pending_previews_are_bounded_and_keep_activity_visible() {
    let mut state = session();
    state.apply(UiEvent::Submitted { text: "question".into() });
    for n in 0..8 {
        state.apply(UiEvent::Queued {
            text: format!("message {n}\nwith a second line and 日本語"),
            id: Some(format!("q{n}")),
            images: Vec::new(),
        });
    }
    let screen = render(&state, &Composer::new(), 80, 24);
    assert_eq!(screen.iter().filter(|line| line.contains("[pending]")).count(), 3);
    assert!(screen.iter().any(|line| line.contains("+5 more")));
    assert!(screen.iter().any(|line| line.contains("Working")));
    for (width, height) in [(40, 8), (1, 1)] {
        let screen = render(&state, &Composer::new(), width, height);
        assert_eq!(screen.len(), height as usize);
    }
}

#[test]
fn cards_style_uses_blank_spacing_between_conversation_turns() {
    use coda_tui::transcript::TranscriptStyle;

    let mut state = session();
    state.apply(UiEvent::Submitted { text: "first question".into() });
    state.apply(UiEvent::Engine(Event::AssistantText { delta: "first answer".into() }));
    state.apply(UiEvent::Engine(Event::TurnComplete {
        stop_reason: Some("end_turn".into()),
        interrupted: false,
        root_turn_id: None,
        activity_id: None,
    }));
    state.apply(UiEvent::Submitted { text: "second question".into() });
    state.apply(UiEvent::Engine(Event::AssistantText { delta: "second answer".into() }));
    state.apply(UiEvent::Engine(Event::TurnComplete {
        stop_reason: Some("end_turn".into()),
        interrupted: false,
        root_turn_id: None,
        activity_id: None,
    }));

    let width = 80u16;
    let height = 30u16;
    let theme = Theme::warm_ember().with_depth(ColorDepth::TrueColor);
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    let composer = Composer::new();
    let regions = draw::layout(
        ratatui::layout::Rect::new(0, 0, width, height),
        composer.line_count(),
        false,
        state.is_busy(),
    );
    let (rows, _) = state.transcript.render_with_block_starts_styled(
        regions.transcript.width as usize,
        state.display_mode,
        TranscriptStyle::Cards,
    );
    let mut viewport = Viewport::new();
    viewport.update(rows.len(), regions.transcript.height as usize);

    terminal
        .draw(|frame| {
            draw::draw_with_pin(
                frame, &state, &composer, &viewport, &rows, &theme, None, None, None, false,
                std::time::Instant::now(),
            );
        })
        .expect("draw");

    let buffer = terminal.backend().buffer().clone();
    let screen: Vec<String> = (0..height)
        .map(|y| (0..width).map(|x| buffer[(x, y)].symbol()).collect::<String>().trim_end().to_string())
        .collect();

    let border_rows = screen
        .iter()
        .filter(|r| !r.is_empty() && r.chars().all(|c| c == '\u{2500}'))
        .count();
    assert_eq!(border_rows, 0, "card dividers should be blank:\n{}", screen.join("\n"));
    let answer = screen.iter().position(|r| r.contains("first answer")).unwrap();
    let next_question = screen.iter().position(|r| r.contains("second question")).unwrap();
    assert!(next_question > answer + 1);
    assert!(screen[answer + 1..next_question].iter().all(|r| r.trim().is_empty()));
}
