//! Opt-in timing of the transcript layout path and of the event loop's
//! longest stalls (turn completion, `!` commands, engine reads), for
//! before/after comparisons.
//!
//! Ignored by default; run in release:
//! `cargo test --release -p coda-tui --lib perf_bench -- --ignored --nocapture`
//! `CODA_BENCH_PAIRS` overrides the number of user/assistant pairs (default 200).

use std::time::{Duration, Instant};

use coda_proto::state::{UsagePair, UsageState};
use coda_proto::{Correlation, Event};
use coda_render::tool::{CallStatus, ToolActivity, ToolCall};
use coda_render::{LinkSpan, RenderLine, Span};
use ratatui::layout::Rect;
use serde_json::json;

use super::serve::tests::{app_with, Harness};
use super::App;
use crate::local::AccessMode;
use crate::state::UiEvent;
use crate::transcript::{ActivityKey, Block};

const ITERATIONS: usize = 300;
const WIDTH: u16 = 120;
const HEIGHT: u16 = 40;

fn pairs() -> usize {
    std::env::var("CODA_BENCH_PAIRS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(200)
}

fn area(width: u16) -> Rect {
    Rect::new(0, 0, width, HEIGHT)
}

fn assistant_markdown(index: usize) -> String {
    let prose = "The quick brown fox jumps over the lazy dog while the renderer wraps \
        this sentence across several rows so that the layout path has real work to do. "
        .repeat(3);
    let bullets: String = (1..=5)
        .map(|item| format!("- bullet item {item} describing a step of the synthetic plan\n"))
        .collect();
    let mut table = String::from("| Name | Kind | Size | Owner | State | Notes |\n");
    table.push_str("|---|---|---|---|---|---|\n");
    for row in 1..=4 {
        table.push_str(&format!(
            "| item{row} | module | {} KB | team-{row} | active | synthetic row {row} |\n",
            row * 12
        ));
    }
    let code: String = (1..=20)
        .map(|line| format!("    let value_{line} = compute({line}, \"argument number {line}\");\n"))
        .collect();
    // Wide CJK and emoji, spelled as code points: raw glyphs are kept out of source.
    let wide: String = [0x6DF7, 0x5408, 0x6587, 0x5B57, 0x306E, 0x30C6, 0x30B9, 0x30C8, 0x3067, 0x3059, 0x20, 0x6F22, 0x5B57, 0x3068, 0x304B, 0x306A, 0x20, 0x1F680, 0x2728, 0x1F389, 0x20, 0x7ED8, 0x5236, 0x5BBD, 0x5B57, 0x7B26]
        .into_iter()
        .filter_map(char::from_u32)
        .collect();
    let url = format!("https://example.com/{}", "segment/".repeat(23));
    format!(
        "## Section {index}\n\n{prose}\n\n{prose}\n\n{bullets}\n{table}\n```rust\n{code}```\n\n\
         See [the reference documentation]({url}) for details.\n\n\
         {wide}\n"
    )
}

fn completed_tool(name: &str, root: &str) -> Block {
    let mut call = ToolCall::new(name, "{}");
    call.status = CallStatus::Succeeded;
    call.result = Some(format!("{name} result"));
    Block::Tools {
        activity: ToolActivity { calls: vec![call], complete: true },
        key: ActivityKey { root_turn_id: Some(root.into()), activity_id: Some(name.into()) },
        calls: vec![Correlation { root_turn_id: Some(root.into()), ..Default::default() }],
    }
}

/// Builds an app over a synthetic conversation; returns it with the index of
/// one completed thinking block.
fn build(pairs: usize) -> (Harness, usize) {
    let mut harness = app_with(AccessMode::TrustedLocal, |_, _| json!({}));
    let transcript = &mut harness.app.state.transcript;
    let mut thinking = None;
    for index in 0..pairs {
        transcript.push(Block::User {
            text: format!("Question number {index}: please explain the synthetic module layout."),
            timestamp: "12:00".into(),
            pending: false,
            queue_id: None,
        });
        if index % 5 == 0 {
            thinking.get_or_insert(transcript.len());
            transcript.push(Block::Thinking {
                text: "Considering the request.\nChecking the module layout.\nDrafting an answer."
                    .into(),
                elapsed_ms: 1500,
                tokens: Some(42),
                complete: true,
                expanded: false,
                done_at: Some("12:00".into()),
            });
            transcript.push(completed_tool("read_file", &format!("turn-{index}")));
        }
        transcript.push(Block::Assistant { text: assistant_markdown(index), complete: true });
    }
    transcript.push(Block::Assistant {
        text: "Streaming answer in progress:\n\n- first point\n- second point\n\nSo far ".into(),
        complete: false,
    });
    let thinking = thinking.expect("at least one thinking block");
    harness.app.layout_frame(area(WIDTH));
    (harness, thinking)
}

fn rows_bytes(app: &App) -> usize {
    let heap: usize = app
        .rows
        .iter()
        .map(|row| {
            row.text.capacity()
                + row.spans.capacity() * std::mem::size_of::<Span>()
                + row.links.capacity() * std::mem::size_of::<LinkSpan>()
                + row.right_text.as_ref().map_or(0, String::capacity)
        })
        .sum();
    heap + app.rows.capacity() * std::mem::size_of::<RenderLine>()
}

fn report(name: &str, mut samples: Vec<Duration>) {
    samples.sort_unstable();
    let pct = |p: f64| {
        let index = ((samples.len() as f64 * p).ceil() as usize).clamp(1, samples.len()) - 1;
        samples[index].as_micros()
    };
    eprintln!(
        "BENCH {name} iters={} p50_us={} p95_us={} p99_us={} max_us={}",
        samples.len(),
        pct(0.50),
        pct(0.95),
        pct(0.99),
        samples.last().map_or(0, Duration::as_micros),
    );
}

/// Times `ITERATIONS` of `step` + `layout_frame` on a freshly built app.
/// `step` gets the app, a thinking block index and the iteration number, and
/// returns the area to lay out.
fn measure(name: &str, pairs: usize, mut step: impl FnMut(&mut App, usize, usize) -> Rect) {
    let (mut harness, thinking) = build(pairs);
    let app = &mut harness.app;
    let samples = (0..ITERATIONS)
        .map(|iteration| {
            let start = Instant::now();
            let area = step(app, thinking, iteration);
            app.layout_frame(area);
            start.elapsed()
        })
        .collect();
    report(name, samples);
}

#[tokio::test]
#[ignore = "benchmark; run in release with --ignored --nocapture"]
async fn transcript_layout_benchmark() {
    let pairs = pairs();
    {
        let (harness, _) = build(pairs);
        let app = &harness.app;
        eprintln!(
            "BENCH env pairs={pairs} blocks={} rows={} width={WIDTH} height={HEIGHT} \
             debug_assertions={} os={} arch={} cpus={}",
            app.state.transcript.len(),
            app.rows.len(),
            cfg!(debug_assertions),
            std::env::consts::OS,
            std::env::consts::ARCH,
            std::thread::available_parallelism().map_or(0, usize::from),
        );
        eprintln!("BENCH rows_bytes={}", rows_bytes(app));
    }

    measure("status_only", pairs, |app, _, iteration| {
        let tokens = 1_000 + iteration as i64;
        app.apply(UiEvent::UsageTotals(UsageState {
            session: Some(UsagePair { input_tokens: tokens, output_tokens: tokens / 2, ..Default::default() }),
            ..Default::default()
        }));
        area(WIDTH)
    });

    measure("stream_delta", pairs, |app, _, _| {
        app.apply(UiEvent::Engine(Event::AssistantText { delta: "token ".into() }));
        area(WIDTH)
    });

    measure("resize", pairs, |_, _, iteration| {
        area(if iteration % 2 == 0 { WIDTH - 1 } else { WIDTH })
    });

    // The same event a header click sends (see `toggle_fold_at_click`).
    measure("fold_toggle", pairs, |app, thinking, _| {
        app.apply(UiEvent::ThinkingFoldToggled { block: thinking });
        area(WIDTH)
    });

    measure("idle_redraw", pairs, |_, _, _| area(WIDTH));
}

/// Frames queued behind a turn's outcome in the stall benchmark.
const STALL_FRAMES: usize = 5_000;

/// Runs the turn-completion path the way the event loop does, one loop step
/// at a time, and returns how long each step held the UI owner.
fn turn_finish_steps(
    app: &mut App,
    inbound: &mut tokio::sync::mpsc::UnboundedReceiver<coda_client::Inbound>,
) -> Vec<Duration> {
    let outcome = super::TurnOutcome { result: Ok(json!({})) };
    let start = Instant::now();
    app.finish_turn(inbound, outcome);
    let mut steps = vec![start.elapsed()];
    while app.pending_finish.is_some() {
        let start = Instant::now();
        app.continue_finish(inbound);
        steps.push(start.elapsed());
    }
    steps
}

/// The longest single step the event loop spends finishing a turn whose
/// outcome arrived behind a large backlog of stream frames: for that long the
/// loop reads no input and draws nothing.
#[tokio::test]
#[ignore = "benchmark; run in release with --ignored --nocapture"]
async fn turn_finish_stall() {
    let mut harness = app_with(AccessMode::TrustedLocal, |_, _| json!({}));
    let app = &mut harness.app;
    app.apply(UiEvent::Submitted { text: "go".into() });
    let (queue, mut inbound) = tokio::sync::mpsc::unbounded_channel();
    for seq in 1..=STALL_FRAMES {
        queue
            .send(coda_client::Inbound::Notification {
                method: "event/assistantText".into(),
                params: Some(json!({ "delta": "tok ", "seq": seq, "engineInstanceId": "e1" })),
            })
            .expect("queued");
    }

    let total = Instant::now();
    let steps = turn_finish_steps(app, &mut inbound);
    let total = total.elapsed();

    assert!(!app.state.is_busy(), "the turn finished");
    eprintln!(
        "BENCH turn_finish_stall frames={STALL_FRAMES} longest_step_us={} total_us={} steps={}",
        steps.iter().max().map_or(0, Duration::as_micros),
        total.as_micros(),
        steps.len(),
    );
}

/// How long submitting a `!` command keeps the caller — the event loop —
/// from reading input or drawing.
#[tokio::test]
#[ignore = "benchmark; run in release with --ignored --nocapture"]
async fn shell_escape_stall() {
    let mut harness = app_with(AccessMode::TrustedLocal, |_, _| json!({}));
    let app = &mut harness.app;
    let command = if cfg!(windows) {
        "!Start-Sleep -Milliseconds 1500; echo done"
    } else {
        "!sleep 1.5; echo done"
    };
    app.composer.set_text(command.to_owned());

    let start = Instant::now();
    app.submit().await;
    let blocked = start.elapsed();

    eprintln!("BENCH shell_escape_stall blocked_ms={}", blocked.as_millis());
}

/// The engine-read bound used by the settle stall benchmark.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(2);

/// How long one loop step keeps the UI owner from reading input when the
/// engine never answers `session/getHistory`: issuing the read the loop owes
/// at the end of an iteration, then handling a keystroke while it is in
/// flight. The read itself is never awaited by the loop.
#[tokio::test]
#[ignore = "benchmark; run in release with --ignored --nocapture"]
async fn settle_stall() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let mut harness = super::serve::tests::app_pump(AccessMode::TrustedLocal, |method, _| {
        (method != "session/getHistory").then(|| Ok(json!({})))
    });
    let app = &mut harness.app;
    app.metadata_timeout = SETTLE_TIMEOUT;
    let snapshot = serde_json::from_value(super::serve::tests::snapshot_value(0, 0, 100))
        .expect("a snapshot");
    app.view.apply_snapshot(&snapshot);
    app.needs_resync = false;
    app.needs_pending_messages = false;
    app.needs_rehydrate = true;

    let start = Instant::now();
    app.start_settle(Instant::now()).await;
    let issued = start.elapsed();
    let key = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);
    let typed = Instant::now();
    app.apply_input(crate::input::InputAction::Key(key)).await;
    let typed = typed.elapsed();
    let blocked = issued + typed;

    assert!(app.settle_op.is_some(), "the read is still in flight");
    assert_eq!(app.composer.text(), "x");
    eprintln!(
        "BENCH settle_stall blocked_ms={} blocked_us={} issue_us={} key_us={} timeout_ms={}",
        blocked.as_millis(),
        blocked.as_micros(),
        issued.as_micros(),
        typed.as_micros(),
        SETTLE_TIMEOUT.as_millis()
    );
}
