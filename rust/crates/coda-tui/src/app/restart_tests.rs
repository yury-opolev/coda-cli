//! Engine restarts (`/plugin reload`, `/resume`) run off the event loop: the
//! loop keeps drawing, the user can cancel, and a failure, timeout or cancel
//! leaves the current engine and conversation exactly as they were.
//!
//! The current engine is the serve harness's in-process peer, so "it still
//! answers" is a real round-trip. Replacement engines are either real
//! PowerShell children (to prove a stopped one is really gone) or injected
//! booters (to control timing and what the new engine answers).

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use futures::FutureExt;
use ratatui::layout::Rect;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use super::restart::{Booter, RestartEvent, RestartKind};
use super::serve::tests::{app_pump, app_with, notices, notices_at, outputs, Harness};
use super::App;
use crate::api::boot::{BootError, StopReason};
use crate::lifecycle::Status;
use crate::local::AccessMode;
use crate::state::UiEvent;
use crate::transcript::{Block, NoticeLevel};

fn harness() -> Harness {
    app_with(AccessMode::TrustedLocal, |_, _| json!({}))
}

/// A booter that never finishes on its own: it waits for the stop signal and
/// reports it, as a real boot does.
fn stoppable_booter() -> Booter {
    Arc::new(|_, _, _, stop, _| async move { Err(BootError::Stopped(stop.await)) }.boxed())
}

async fn next_event(events: &mut mpsc::UnboundedReceiver<RestartEvent>, within: Duration) -> RestartEvent {
    tokio::time::timeout(within, events.recv())
        .await
        .expect("the restart reported in time")
        .expect("the restart channel is open")
}

/// Feeds phases to the app until the outcome arrives, then hands that over
/// too — what the event loop does.
async fn drive_to_finish(app: &mut App, events: &mut mpsc::UnboundedReceiver<RestartEvent>, within: Duration) {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        let event = next_event(events, deadline.saturating_duration_since(tokio::time::Instant::now())).await;
        let finished = matches!(event, RestartEvent::Finished { .. });
        app.on_restart_event(event);
        if finished {
            return;
        }
    }
}

fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, modifiers)
}

fn screen(app: &mut App, width: u16, height: u16) -> String {
    let area = Rect::new(0, 0, width, height);
    let regions = app.layout_frame(area);
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| {
        app.paint(frame, regions, None);
    }).unwrap();
    let buffer = terminal.backend().buffer();
    (0..buffer.area.height)
        .map(|y| (0..buffer.area.width).map(|x| buffer[(x, y)].symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

fn keeps(app: &App, text: &str) -> bool {
    app.state
        .transcript
        .blocks()
        .iter()
        .any(|b| matches!(b, Block::User { text: t, .. } if t == text))
}

async fn current_engine_answers(app: &App) {
    app.ask::<Value>("session/getState", Some(json!({})))
        .await
        .expect("the original engine still answers");
}

// ── Real child processes ─────────────────────────────────────────────────────

/// A command whose process holds `path` open exclusively and never speaks.
#[cfg(windows)]
fn holding(path: &Path) -> coda_client::EngineCommand {
    crate::api::boot::tests::hanging::hanging_engine(path)
}

#[cfg(windows)]
async fn wait_until_held(path: &Path) {
    for _ in 0..1200 {
        if std::fs::OpenOptions::new().read(true).open(path).is_err() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the child never took the handle");
}

/// Whether the held file can be opened again: on Windows, only once the
/// process holding it is gone.
#[cfg(windows)]
async fn released(path: &Path) -> bool {
    for _ in 0..400 {
        if std::fs::OpenOptions::new().read(true).open(path).is_ok() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    false
}

pub(super) type Wire = Arc<Mutex<Vec<String>>>;

/// A started replacement: a real child (so ownership and shutdown are real)
/// and an in-process peer answering the post-boot reads.
#[cfg(windows)]
pub(super) async fn fake_booted(command: coda_client::EngineCommand, effort: bool) -> (crate::api::boot::Booted, Wire) {
    use coda_proto::{encode_frame, FrameDecoder};
    let (engine, _child_inbound) = coda_client::Engine::spawn(command).expect("a child starts");
    let (client_side, server_side) = tokio::io::duplex(256 * 1024);
    let (client_read, client_write) = tokio::io::split(client_side);
    let (connection, inbound, tasks) = coda_client::connect(client_read, client_write);
    let asked: Wire = Arc::new(Mutex::new(Vec::new()));
    let recorder = Arc::clone(&asked);
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let _tasks = tasks;
        let (mut read, mut write) = tokio::io::split(server_side);
        let mut decoder = FrameDecoder::new();
        let mut buffer = [0u8; 8192];
        loop {
            let count = match read.read(&mut buffer).await {
                Ok(0) | Err(_) => return,
                Ok(count) => count,
            };
            decoder.feed(&buffer[..count]);
            while let Ok(Some(frame)) = decoder.next_frame() {
                let Ok(request) = serde_json::from_slice::<Value>(&frame) else { continue };
                let Some(method) = request["method"].as_str() else { continue };
                recorder.lock().unwrap().push(method.to_owned());
                let result = match method {
                    "session/models" => json!({ "models": [], "model": null }),
                    "model/reasoningCapability" if effort => {
                        json!({ "supported": true, "levels": ["low", "high"], "current": "high" })
                    }
                    // Not a capability: the read fails.
                    "model/reasoningCapability" => json!("unreadable"),
                    "plugins/list" => json!({
                        "plugins": [{ "name": "demo", "version": "1.0.0", "enabled": true }],
                        "errors": []
                    }),
                    _ => json!({}),
                };
                let response = json!({ "jsonrpc": "2.0", "id": request["id"], "result": result });
                let bytes = serde_json::to_vec(&response).unwrap();
                if write.write_all(&encode_frame(&bytes)).await.is_err() {
                    return;
                }
            }
        }
    });
    let booted = crate::api::boot::Booted {
        engine,
        inbound,
        connection,
        initialize: coda_proto::messages::InitializeResult {
            protocol_version: "1".into(),
            session_id: "s1".into(),
            server_info: "in-process".into(),
            telemetry_log_path: None,
            contract_version: Some(coda_proto::messages::CONTRACT_VERSION.into()),
            engine_instance_id: Some("e2".into()),
            event_cursor: Some(0),
            capabilities: None,
            restored: None,
            session_name: None,
            forked_from: None,
        },
        session_id: "s1".into(),
        forked_from: None,
        notices: Vec::new(),
    };
    (booted, asked)
}

#[cfg(windows)]
pub(super) fn sleeping() -> coda_client::EngineCommand {
    coda_client::EngineCommand::new("powershell.exe")
        .arg("-NoProfile")
        .arg("-NonInteractive")
        .arg("-Command")
        .arg("Start-Sleep -Seconds 120")
}

/// Reports both boot phases, takes a moment, then hands over a replacement
/// running `command`.
#[cfg(windows)]
fn succeeding_booter(command: coda_client::EngineCommand, wire: Arc<Mutex<Option<Wire>>>) -> Booter {
    booter_answering(command, wire, true)
}

/// As [`succeeding_booter`]; `effort: false` makes the effort read fail.
#[cfg(windows)]
fn booter_answering(
    command: coda_client::EngineCommand,
    wire: Arc<Mutex<Option<Wire>>>,
    effort: bool,
) -> Booter {
    Arc::new(move |_, _, mut observer, _stop, _| {
        let command = command.clone();
        let wire = Arc::clone(&wire);
        async move {
            observer(Status::new(crate::api::boot::PHASE_STARTING));
            tokio::time::sleep(Duration::from_millis(300)).await;
            observer(Status::new(crate::api::boot::PHASE_OPENING));
            let (booted, asked) = fake_booted(command, effort).await;
            *wire.lock().unwrap() = Some(asked);
            Ok(booted)
        }
        .boxed()
    })
}

// ── The tests ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_reload_returns_at_once_and_shows_an_animated_modal() {
    let mut harness = harness();
    let app = &mut harness.app;
    assert_eq!(app.state.session_id.as_deref(), Some("s1"));
    app.restart_boot = stoppable_booter();
    app.composer.set_text("/plugin reload");
    tokio::time::timeout(Duration::from_millis(100), app.submit())
        .await
        .expect("the command returns at once");
    assert!(app.restart.is_some(), "a restart is running");

    let first = screen(app, 100, 30);
    assert!(first.contains("Reloading plugins"), "{first}");
    assert!(first.contains("elapsed"), "{first}");
    assert!(first.contains("Esc or Ctrl+C: cancel"), "{first}");
    let spinner = |app: &App| app.restart.as_ref().unwrap().progress.spinner().to_string();
    let before = spinner(app);
    assert!(first.contains(&format!("{before} Reloading plugins")), "{first}");
    app.restart.as_mut().unwrap().progress.advance();
    app.restart.as_mut().unwrap().progress.advance();
    let after = spinner(app);
    assert_ne!(before, after, "the spinner moved");
    let second = screen(app, 100, 30);
    assert!(second.contains(&format!("{after} Reloading plugins")), "{second}");
}

#[tokio::test]
async fn the_loop_animates_the_modal_and_wakes_up_for_it() {
    let mut harness = harness();
    let app = &mut harness.app;
    app.restart_boot = stoppable_booter();
    assert!(app.start_restart(RestartKind::Reload, "s1".into()));
    app.dirty = false;
    app.frame_deadline = None;
    app.arm_spinner_wakeup();
    let wake = app.frame_deadline.expect("a wakeup is armed for the next frame");
    assert!(wake <= tokio::time::Instant::now() + crate::lifecycle::FRAME);
    let frame = app.restart.as_ref().unwrap().progress.frame;
    tokio::time::sleep(crate::lifecycle::FRAME + Duration::from_millis(10)).await;
    app.tick_restart();
    assert_eq!(app.restart.as_ref().unwrap().progress.frame, frame + 1);
    assert!(app.dirty, "an advanced frame is drawn");
}

#[cfg(windows)]
#[tokio::test]
async fn esc_cancels_within_one_frame_and_the_replacement_is_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let held = dir.path().join("held.bin");
    let mut harness = harness();
    let app = &mut harness.app;
    let mut events = app.restarts.take_events();
    app.apply(UiEvent::Submitted { text: "keep me".into() });
    app.apply(UiEvent::TurnFinished { interrupted: false, error: None });
    app.engine_command = holding(&held);
    assert!(app.start_restart(RestartKind::Reload, "s1".into()));
    wait_until_held(&held).await;

    app.critical_dirty = false;
    app.on_key(key(KeyCode::Esc, KeyModifiers::NONE)).await;
    let restart = app.restart.as_ref().expect("still running until the engine is stopped");
    assert!(restart.progress.acknowledged, "the key is acknowledged at once");
    assert!(app.critical_dirty, "and drawn on the very next pass");

    let event = loop {
        match next_event(&mut events, Duration::from_secs(10)).await {
            phase @ RestartEvent::Phase { .. } => app.on_restart_event(phase),
            finished => break finished,
        }
    };
    assert!(app.restart.as_ref().unwrap().progress.status.detail.as_deref().unwrap_or("").contains("Cancelling"),
        "a late phase does not hide that the cancel was seen");
    assert!(
        matches!(&event, RestartEvent::Finished { result: Err(BootError::Stopped(StopReason::Cancelled)), .. }),
        "the boot was not stopped by the cancel"
    );
    app.on_restart_event(event);
    assert!(app.restart.is_none(), "the modal is gone");
    assert!(keeps(app, "keep me"), "{:?}", app.state.transcript.blocks());
    let said = notices(app).join("\n");
    assert!(said.contains("Nothing was changed"), "{said}");
    assert!(app.restarted.is_none(), "nothing was adopted");
    current_engine_answers(app).await;
    assert!(released(&held).await, "the replacement process is gone");
}

#[tokio::test]
async fn ctrl_c_also_cancels_and_does_not_arm_the_exit_chord() {
    let mut harness = harness();
    let app = &mut harness.app;
    let mut events = app.restarts.take_events();
    app.restart_boot = stoppable_booter();
    assert!(app.start_restart(RestartKind::Reload, "s1".into()));
    app.on_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL)).await;
    assert!(app.restart.as_ref().unwrap().progress.acknowledged);
    assert!(app.armed.is_none(), "Ctrl+C cancelled the restart; it did not arm the exit");
    assert!(!app.state.should_quit);

    drive_to_finish(app, &mut events, Duration::from_secs(5)).await;
    assert!(app.restart.is_none());
    let info = notices_at(app, NoticeLevel::Info).join("\n");
    assert!(info.contains("Cancelled reloading plugins"), "{info}");
    assert!(info.contains("the current engine keeps running"), "{info}");
}

#[cfg(windows)]
#[tokio::test]
async fn a_timeout_stops_the_replacement_and_keeps_everything() {
    let dir = tempfile::tempdir().unwrap();
    let held = dir.path().join("held.bin");
    let mut harness = harness();
    let app = &mut harness.app;
    let mut events = app.restarts.take_events();
    app.apply(UiEvent::Submitted { text: "keep me".into() });
    app.apply(UiEvent::TurnFinished { interrupted: false, error: None });
    app.engine_command = holding(&held);
    app.restart_timeout = Duration::from_millis(500);
    assert!(app.start_restart(RestartKind::Reload, "s1".into()));
    // Held first, so the timeout is proven to stop a running process; a slow
    // shell start may exceed the bound, which is fine (nothing then runs).
    let _ = tokio::time::timeout(Duration::from_secs(30), wait_until_held(&held)).await;

    drive_to_finish(app, &mut events, Duration::from_secs(30)).await;
    assert!(app.restart.is_none());
    let errors = notices_at(app, NoticeLevel::Error).join("\n");
    assert!(errors.contains("did not finish starting within"), "{errors}");
    assert!(errors.contains("Nothing was changed"), "{errors}");
    assert!(keeps(app, "keep me"));
    current_engine_answers(app).await;
    assert!(released(&held).await, "the replacement process is gone");
}

#[cfg(windows)]
#[tokio::test]
async fn a_failing_engine_is_reported_and_nothing_changes() {
    let mut harness = harness();
    let app = &mut harness.app;
    let mut events = app.restarts.take_events();
    app.apply(UiEvent::Submitted { text: "keep me".into() });
    app.apply(UiEvent::TurnFinished { interrupted: false, error: None });
    app.engine_command = coda_client::EngineCommand::new("powershell.exe")
        .arg("-NoProfile")
        .arg("-NonInteractive")
        .arg("-Command")
        .arg("exit 3");
    assert!(app.start_restart(RestartKind::Reload, "s1".into()));
    drive_to_finish(app, &mut events, Duration::from_secs(30)).await;
    assert!(app.restart.is_none());
    let errors = notices_at(app, NoticeLevel::Error).join("\n");
    assert!(errors.contains("Could not restart the engine"), "{errors}");
    assert!(errors.contains("Nothing was changed"), "{errors}");
    assert!(keeps(app, "keep me"));
    assert!(app.restarted.is_none());
    current_engine_answers(app).await;
}

#[cfg(windows)]
#[tokio::test]
async fn a_successful_reload_adopts_the_new_engine_and_reports_its_plugins() {
    let mut harness = harness();
    let app = &mut harness.app;
    let mut events = app.restarts.take_events();
    app.apply(UiEvent::Submitted { text: "old conversation".into() });
    app.apply(UiEvent::TurnFinished { interrupted: false, error: None });
    let wire = Arc::new(Mutex::new(None));
    app.restart_boot = succeeding_booter(sleeping(), Arc::clone(&wire));
    assert!(app.start_restart(RestartKind::Reload, "s1".into()));

    let event = next_event(&mut events, Duration::from_secs(5)).await;
    app.on_restart_event(event);
    let phase = app.restart.as_ref().unwrap().progress.status.phase.clone();
    assert_eq!(phase, crate::api::boot::PHASE_STARTING);
    assert!(screen(app, 100, 30).contains("starting engine"));

    let mut phases = vec![phase];
    loop {
        let event = next_event(&mut events, Duration::from_secs(10)).await;
        if let RestartEvent::Phase { status, .. } = &event {
            phases.push(status.phase.clone());
            app.on_restart_event(event);
            continue;
        }
        app.on_restart_event(event);
        break;
    }
    assert!(phases.contains(&crate::api::boot::PHASE_OPENING.to_string()), "{phases:?}");
    assert!(phases.iter().any(|p| p == "loading models"), "{phases:?}");
    assert!(phases.iter().any(|p| p == "reading loaded plugins"), "{phases:?}");

    assert!(app.restart.is_none(), "the modal is gone");
    assert!(app.restarted.is_some(), "the new engine is staged for the loop to swap in");
    assert!(!keeps(app, "old conversation"), "the screen was cleared for the new engine's history");
    let said = outputs(app).join("\n");
    assert!(said.contains("demo"), "{said}");
    assert_eq!(app.state.effort.as_deref(), Some("high"));
    let asked = wire.lock().unwrap().clone().expect("the replacement was asked");
    let asked = asked.lock().unwrap().clone();
    for method in ["session/models", "model/reasoningCapability", "plugins/list"] {
        assert!(asked.contains(&method.to_string()), "{asked:?}");
    }
}

#[tokio::test]
async fn prompts_and_engine_commands_are_refused_while_restarting() {
    let mut harness = harness();
    harness.app.restart_boot = stoppable_booter();
    assert!(harness.app.start_restart(RestartKind::Reload, "s1".into()));
    let started_at = harness.app.restart.as_ref().map(|r| r.progress.started);

    for text in ["hello", "/resume 1", "/plugin reload", "/login"] {
        let before = notices(&harness.app).len();
        harness.app.composer.set_text(text);
        harness.app.submit().await;
        assert_eq!(harness.app.composer.text(), text, "the draft is kept");
        let said = notices(&harness.app);
        assert_eq!(said.len(), before + 1, "{said:?}");
        assert!(said.last().unwrap().contains("is in progress"), "{said:?}");
        harness.app.composer.clear();
    }
    harness.settle_wire().await;
    let calls = harness.calls.lock().unwrap().clone();
    assert!(
        !calls.iter().any(|c| c == "session/prompt" || c == "session/listSessions"),
        "{calls:?}"
    );

    // A `!` command never touches the engine, so it is not refused.
    let refusals = |app: &App| notices(app).iter().filter(|n| n.contains("is in progress")).count();
    let before = refusals(&harness.app);
    harness.app.composer.set_text("!echo hi");
    harness.app.submit().await;
    assert_eq!(refusals(&harness.app), before, "{:?}", notices(&harness.app));
    assert_eq!(harness.app.composer.text(), "", "the command was taken and run");

    let before = notices(&harness.app).len();
    harness
        .app
        .surface_action(crate::surface::SurfaceAction::ResumeSession("x".into()))
        .await;
    assert_eq!(notices(&harness.app).len(), before + 1);
    assert_eq!(harness.app.restart.as_ref().map(|r| r.progress.started), started_at);
    assert_eq!(harness.app.restart.as_ref().unwrap().kind, RestartKind::Reload);

    // Reading stays available.
    let app = &mut harness.app;
    for n in 0..200 {
        app.output(format!("line {n}"));
    }
    screen(app, 80, 20);
    assert!(app.viewport.is_following());
    let before = notices(app).len();
    app.on_key(key(KeyCode::PageUp, KeyModifiers::NONE)).await;
    assert!(!app.viewport.is_following(), "PageUp scrolled the transcript");
    assert_eq!(notices(app).len(), before, "and nothing was refused");
    assert!(!app.restart.as_ref().unwrap().progress.acknowledged, "nor cancelled");
}

#[cfg(windows)]
#[tokio::test]
async fn resume_uses_the_same_non_blocking_flow() {
    let mut harness = harness();
    let app = &mut harness.app;
    let mut events = app.restarts.take_events();
    let wire = Arc::new(Mutex::new(None));
    app.restart_boot = succeeding_booter(sleeping(), wire);
    tokio::time::timeout(Duration::from_millis(100), app.resume_to_session("other".into()))
        .await
        .expect("resuming returns at once");
    let restart = app.restart.as_ref().expect("a restart is running");
    assert_eq!(restart.kind, RestartKind::Resume);
    assert_eq!(restart.session_id, "other");
    assert!(screen(app, 100, 30).contains("Resuming session"));

    drive_to_finish(app, &mut events, Duration::from_secs(10)).await;
    assert!(app.restart.is_none());
    assert!(app.restarted.is_some());
    let info = notices_at(app, NoticeLevel::Info).join("\n");
    assert!(info.contains("Resumed session other."), "{info}");
    assert!(outputs(app).is_empty(), "a resume does not list plugins");
    assert!(app.remote.is_resumed, "it connects again when it was connected");
}

#[cfg(windows)]
#[tokio::test]
async fn a_failed_resume_says_what_failed_and_that_nothing_changed() {
    let mut harness = harness();
    let app = &mut harness.app;
    let mut events = app.restarts.take_events();
    app.apply(UiEvent::Submitted { text: "keep me".into() });
    app.apply(UiEvent::TurnFinished { interrupted: false, error: None });
    app.restart_boot =
        Arc::new(|_, _, _, _, _| async { Err(BootError::NotFound("gone".into())) }.boxed());
    app.resume_to_session("gone".into()).await;
    drive_to_finish(app, &mut events, Duration::from_secs(5)).await;
    let errors = notices_at(app, NoticeLevel::Error).join("\n");
    assert!(errors.contains("Could not resume the session: No session 'gone'"), "{errors}");
    assert!(errors.contains("Nothing was changed"), "{errors}");
    assert!(keeps(app, "keep me"));
}

#[tokio::test]
async fn the_present_engine_goes_on_with_its_session_when_no_new_one_came() {
    let refusal = "This session is already open in another window (process 7). To work on a separate copy, run \
                   coda --fork s1.";
    for (session, expected) in [("s1", 1), ("s2", 0)] {
        let mut harness = harness();
        let calls = Arc::clone(&harness.calls);
        let app = &mut harness.app;
        let mut events = app.restarts.take_events();
        app.state.session_id = Some("s1".into());
        app.restart_boot = Arc::new(move |_, _, _, _, old| {
            assert_eq!(old.session_id.as_deref(), Some("s1"));
            async move { Err(BootError::InUse(refusal.into())) }.boxed()
        });
        assert!(app.start_restart(RestartKind::Resume, session.into()));
        drive_to_finish(app, &mut events, Duration::from_secs(5)).await;
        let taken = calls.lock().unwrap().iter().filter(|call| *call == "session/takeBack").count();
        assert_eq!(taken, expected, "{session}");
        let text = format!("Could not resume the session: {refusal} Nothing was changed; the current engine keeps running.");
        assert_eq!(notices_at(app, NoticeLevel::Error), [text]);
    }
}

/// Until the replacement is gone it may write, and then both would.
#[cfg(windows)]
#[tokio::test]
async fn the_present_engine_takes_its_session_back_only_when_the_replacement_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let held = dir.path().join("held.bin");
    let mut harness = harness();
    let calls = Arc::clone(&harness.calls);
    let app = &mut harness.app;
    let mut events = app.restarts.take_events();
    app.shutdown_grace = Duration::from_millis(1500);
    app.restart_boot = succeeding_booter(holding(&held), Arc::new(Mutex::new(None)));
    assert!(app.start_restart(RestartKind::Reload, "s1".into()));
    wait_until_held(&held).await;
    app.auth.hold_booting_for_test(tokio::spawn(std::future::pending::<()>()));
    drive_to_finish(app, &mut events, Duration::from_secs(30)).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while !calls.lock().unwrap().iter().any(|call| call == "session/takeBack") {
        assert!(tokio::time::Instant::now() < deadline, "the session was not taken back");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(std::fs::File::open(&held).is_ok(), "the replacement still ran");
}

/// A take-back that comes late would end the hand-over of the next restart, and a prompt before it is refused.
#[cfg(windows)]
#[tokio::test]
async fn what_comes_before_the_session_is_taken_back_waits_for_it() {
    let dir = tempfile::tempdir().unwrap();
    let held = dir.path().join("held.bin");
    let mut harness = harness();
    let calls = Arc::clone(&harness.calls);
    let app = &mut harness.app;
    let mut events = app.restarts.take_events();
    app.shutdown_grace = Duration::from_millis(1500);
    app.restart_boot = succeeding_booter(holding(&held), Arc::new(Mutex::new(None)));
    assert!(app.start_restart(RestartKind::Reload, "s1".into()));
    wait_until_held(&held).await;
    app.cancel_restart();
    drive_to_finish(app, &mut events, Duration::from_secs(30)).await;

    app.restart_boot = stoppable_booter();
    for text in ["hello", "/resume s1"] {
        app.composer.set_text(text);
        app.submit().await;
        assert_eq!(app.composer.text(), "", "it is taken");
    }
    app.settle_step(std::time::Instant::now()).await;
    assert!(app.restart.is_none() && app.turn.is_none(), "both wait");
    let warned = notices_at(app, NoticeLevel::Warning);
    assert!(warned.is_empty(), "{warned:?}");

    app.on_restart_event(next_event(&mut events, Duration::from_secs(20)).await);
    for _ in 0..50 {
        app.settle_step(std::time::Instant::now()).await;
        if let Some(op) = app.settle_op.as_mut() {
            let reply = op.future.as_mut().await;
            app.on_settle_reply(reply);
        }
        if app.turn.is_some() {
            break;
        }
    }
    for _ in 0..200 {
        if calls.lock().unwrap().iter().any(|call| call == "session/prompt") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let calls = calls.lock().unwrap().clone();
    let at = |method: &str| calls.iter().position(|call| call == method).unwrap_or_else(|| panic!("{method}: {calls:?}"));
    assert!(at("session/takeBack") < at("session/prompt"));
}

/// An engine that hangs answers no interrupt either, and a turn that it began never ends.
#[tokio::test]
async fn a_turn_of_an_engine_that_hangs_does_not_hold_a_restart_back() {
    // Before and after the engine told that the turn began.
    for has_begun in [false, true] {
        let mut harness = app_pump(AccessMode::TrustedLocal, |method, _| {
            (method != "session/interrupt" && method != "session/prompt").then(|| Ok(json!({})))
        });
        let app = &mut harness.app;
        app.restart_boot = stoppable_booter();
        if !has_begun {
            app.state.core_lifecycle = Some(coda_proto::state::EngineLifecycle::Ready);
        }
        app.composer.set_text("work");
        app.submit().await;
        assert!(app.turn.is_some() && app.state.is_busy());
        app.interrupt();
        assert!(!app.start_restart(RestartKind::Resume, "s1".into()));
        let warned = notices_at(app, NoticeLevel::Warning).join("\n");
        assert!(warned.contains("The engine has not answered /interrupt yet. Try again in some seconds"), "{warned}");

        app.interrupt_asked = app.interrupt_asked.and_then(|asked| asked.checked_sub(Duration::from_secs(5)));
        assert!(app.interrupt_asked.is_some());
        assert!(app.start_restart(RestartKind::Resume, "s1".into()), "{has_begun}");
        app.cancel_restart();
    }
}

/// Nothing is there that a new engine could load.
#[tokio::test]
async fn a_hung_engine_of_a_session_that_was_never_saved() {
    for kind in [RestartKind::Resume, RestartKind::Reload] {
        let mut harness = harness();
        let app = &mut harness.app;
        let mut events = app.restarts.take_events();
        app.restart_boot = Arc::new(|_, _, _, _, _| async { Err(BootError::NotFound("s1".into())) }.boxed());
        app.set_engine_connected(false);
        assert!(app.start_restart(kind, "s1".into()));
        drive_to_finish(app, &mut events, Duration::from_secs(5)).await;
        let said = notices_at(app, NoticeLevel::Error).join("\n");
        assert_eq!(said, "Nothing of this conversation was saved, so there is nothing to load. Close Coda and start it again.");
    }
}

/// A window never locks itself out: an engine of its own that hangs is ended, and the restart goes on.
#[cfg(windows)]
#[tokio::test]
async fn the_window_ends_its_own_engine_when_that_does_not_answer() {
    for comes in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let held = dir.path().join("held.bin");
        let mut harness = harness();
        let app = &mut harness.app;
        let mut events = app.restarts.take_events();
        let (engine, _inbound) = coda_client::Engine::spawn(holding(&held)).unwrap();
        app.owned_engine = Some(engine);
        wait_until_held(&held).await;
        let file = held.clone();
        app.restart_boot = Arc::new(move |_, _, _, _, old| {
            let file = file.clone();
            async move {
                assert!(old.ends_if_ours().await, "it is the engine of this window");
                assert!(std::fs::File::open(&file).is_ok(), "it is gone before the new one goes on");
                if comes { Ok(fake_booted(sleeping(), true).await.0) } else { Err(BootError::NoSessions) }
            }
            .boxed()
        });
        assert!(app.start_restart(RestartKind::Resume, "s1".into()));
        drive_to_finish(app, &mut events, Duration::from_secs(30)).await;
        assert_eq!(app.engine_connected, comes, "the loop does not read the one that is gone");
        let said = notices(app).join("\n");
        assert!(said.contains("The engine of this window did not answer, so Coda ended it."), "{said}");
        assert_eq!(said.contains("run /resume s1 to start one"), !comes, "{said}");
        assert!(!said.contains("keeps running"), "{said}");
    }
}

/// With an engine that somebody else started, the window can only say what is the matter.
#[tokio::test]
async fn an_engine_of_somebody_else_is_not_ended() {
    let mut harness = harness();
    let app = &mut harness.app;
    let mut events = app.restarts.take_events();
    app.restart_boot = Arc::new(|_, _, _, _, old| {
        async move {
            assert!(!old.ends_if_ours().await);
            Err(BootError::NoAnswer)
        }
        .boxed()
    });
    assert!(app.start_restart(RestartKind::Resume, "s1".into()));
    drive_to_finish(app, &mut events, Duration::from_secs(5)).await;
    let said = notices(app).join("\n");
    assert!(said.contains("the engine of this window does not answer, and it has the session"), "{said}");
    assert!(app.engine_connected);
}

#[cfg(windows)]
#[tokio::test]
async fn a_sign_in_started_during_the_boot_discards_the_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let held = dir.path().join("held.bin");
    let mut harness = harness();
    let app = &mut harness.app;
    let mut events = app.restarts.take_events();
    app.shutdown_grace = Duration::ZERO;
    app.apply(UiEvent::Submitted { text: "keep me".into() });
    app.apply(UiEvent::TurnFinished { interrupted: false, error: None });
    let wire = Arc::new(Mutex::new(None));
    app.restart_boot = succeeding_booter(holding(&held), wire);
    assert!(app.start_restart(RestartKind::Reload, "s1".into()));

    app.auth.hold_booting_for_test(tokio::spawn(std::future::pending::<()>()));
    assert!(app.auth.is_active());
    drive_to_finish(app, &mut events, Duration::from_secs(30)).await;
    assert!(app.restart.is_none());
    assert!(app.restarted.is_none(), "nothing was adopted");
    assert!(keeps(app, "keep me"));
    let warned = notices_at(app, NoticeLevel::Warning).join("\n");
    assert!(warned.contains("sign-in or sign-out started"), "{warned}");
    current_engine_answers(app).await;
    assert!(released(&held).await, "the replacement process was stopped");
}

#[tokio::test]
async fn a_cancel_racing_a_late_boot_failure_is_reported_as_a_cancel() {
    let mut harness = harness();
    let app = &mut harness.app;
    let mut events = app.restarts.take_events();
    app.apply(UiEvent::Submitted { text: "keep me".into() });
    app.apply(UiEvent::TurnFinished { interrupted: false, error: None });
    // A boot that ignores the stop signal and fails late, like one finishing
    // just as the key is pressed.
    app.restart_boot = Arc::new(|_, _, _, _, _| {
        async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            Err(BootError::NoSessions)
        }
        .boxed()
    });
    assert!(app.start_restart(RestartKind::Reload, "s1".into()));
    app.cancel_restart();
    drive_to_finish(app, &mut events, Duration::from_secs(5)).await;
    assert!(app.restart.is_none());
    let said = notices(app).join("\n");
    assert!(said.contains("Cancelled reloading plugins"), "{said}");
    assert!(keeps(app, "keep me"));
}

#[tokio::test]
async fn a_second_restart_is_refused_while_one_runs() {
    let mut harness = harness();
    let app = &mut harness.app;
    app.restart_boot = stoppable_booter();
    assert!(app.start_restart(RestartKind::Reload, "s1".into()));
    assert!(!app.start_restart(RestartKind::Resume, "s2".into()));
    let warned = notices_at(app, NoticeLevel::Warning).join("\n");
    assert!(warned.contains("Reloading plugins is already in progress"), "{warned}");
    assert_eq!(app.restart.as_ref().unwrap().kind, RestartKind::Reload);
}

#[cfg(windows)]
#[tokio::test]
async fn exiting_during_a_restart_stops_the_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let held = dir.path().join("held.bin");
    let mut harness = harness();
    let app = &mut harness.app;
    app.engine_command = holding(&held);
    assert!(app.start_restart(RestartKind::Reload, "s1".into()));
    wait_until_held(&held).await;
    let exit = app.finish(Ok(()), std::time::Instant::now()).await;
    assert!(exit.outcome.is_ok(), "{:?}", exit.outcome);
    assert!(app.restart.is_none());
    assert!(released(&held).await, "the replacement process is gone");
}

/// Swapping the replacement in must not wait for the previous engine to go
/// away: a busy old engine (MCP servers closing, a slow flush) froze the
/// screen for up to the shutdown grace right after a successful reload.
#[cfg(windows)]
#[tokio::test]
async fn swapping_in_the_replacement_does_not_wait_for_the_old_engine() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("old.bin");
    let new = dir.path().join("new.bin");
    let mut harness = harness();
    let app = &mut harness.app;
    let (previous, _) = coda_client::Engine::spawn(holding(&old)).expect("old engine");
    let (replacement, replacement_inbound) = coda_client::Engine::spawn(holding(&new)).expect("new engine");
    wait_until_held(&old).await;
    wait_until_held(&new).await;
    app.owned_engine = Some(previous);
    app.restarted = Some((replacement, replacement_inbound));
    let (_tx, mut inbound) = mpsc::unbounded_channel();
    tokio::time::timeout(Duration::from_millis(500), app.swap_in_restarted(&mut inbound))
        .await
        .expect("the swap returns without waiting for the old engine to exit");
    assert!(app.owned_engine.is_some() && app.restarted.is_none());
    let exit = app.finish(Ok(()), std::time::Instant::now()).await;
    let _ = exit;
    assert!(released(&old).await, "the old engine is stopped by the teardown");
    assert!(released(&new).await, "the adopted engine is stopped by the teardown");
}

#[tokio::test]
async fn a_panicking_restart_ends_with_an_error_and_nothing_changes() {
    let mut harness = harness();
    let app = &mut harness.app;
    let mut events = app.restarts.take_events();
    app.apply(UiEvent::Submitted { text: "keep me".into() });
    app.apply(UiEvent::TurnFinished { interrupted: false, error: None });
    app.restart_boot = Arc::new(|_, _, _, _, _| async { panic!("boom") }.boxed());
    assert!(app.start_restart(RestartKind::Reload, "s1".into()));
    drive_to_finish(app, &mut events, Duration::from_secs(5)).await;
    assert!(app.restart.is_none(), "the modal is gone");
    let errors = notices_at(app, NoticeLevel::Error).join("\n");
    assert!(errors.contains("failed unexpectedly: boom"), "{errors}");
    assert!(errors.contains("Nothing was changed; the current engine keeps running."), "{errors}");
    assert!(keeps(app, "keep me"));
    current_engine_answers(app).await;
}

#[tokio::test]
async fn a_restart_task_gone_without_reporting_is_ended_on_the_next_tick() {
    let mut harness = harness();
    let app = &mut harness.app;
    app.restart_boot = stoppable_booter();
    assert!(app.start_restart(RestartKind::Resume, "s2".into()));
    app.restart.as_ref().unwrap().handle.abort();
    for _ in 0..200 {
        if app.restart.as_ref().unwrap().handle.is_finished() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    app.tick_restart();
    assert!(app.restart.is_none(), "the modal is gone");
    let errors = notices_at(app, NoticeLevel::Error).join("\n");
    assert!(errors.contains("Could not resume the session"), "{errors}");
    assert!(errors.contains("Nothing was changed; the current engine keeps running."), "{errors}");
}

#[cfg(windows)]
#[tokio::test]
async fn a_cancel_that_loses_the_race_to_a_successful_boot_retires_the_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let held = dir.path().join("held.bin");
    let mut harness = harness();
    let app = &mut harness.app;
    let mut events = app.restarts.take_events();
    app.shutdown_grace = Duration::ZERO;
    app.apply(UiEvent::Submitted { text: "keep me".into() });
    app.apply(UiEvent::TurnFinished { interrupted: false, error: None });
    // Succeeds whatever the stop signal says, like a boot finishing just as
    // the key is pressed.
    app.restart_boot = succeeding_booter(holding(&held), Arc::new(Mutex::new(None)));
    assert!(app.start_restart(RestartKind::Reload, "s1".into()));
    let finished = loop {
        match next_event(&mut events, Duration::from_secs(30)).await {
            phase @ RestartEvent::Phase { .. } => app.on_restart_event(phase),
            finished => break finished,
        }
    };
    assert!(matches!(&finished, RestartEvent::Finished { result: Ok(_), .. }));
    wait_until_held(&held).await;

    app.on_key(key(KeyCode::Esc, KeyModifiers::NONE)).await;
    app.on_restart_event(finished);
    assert!(app.restart.is_none());
    assert!(app.restarted.is_none(), "nothing was adopted");
    assert!(keeps(app, "keep me"));
    let said = notices_at(app, NoticeLevel::Info).join("\n");
    assert!(said.contains("Cancelled reloading plugins"), "{said}");
    assert!(!app.retiring.is_empty(), "the replacement is stopped where the teardown waits for it");

    let _ = app.finish(Ok(()), std::time::Instant::now()).await;
    assert!(released(&held).await, "the replacement process is gone");
}

#[tokio::test]
async fn resume_is_refused_during_a_turn() {
    let mut harness = harness();
    let app = &mut harness.app;
    app.restart_boot = stoppable_booter();
    app.apply(UiEvent::Submitted { text: "work".into() });
    assert!(app.state.is_busy());
    app.resume_to_session("other".into()).await;
    assert!(app.restart.is_none(), "no restart started");
    let warned = notices_at(app, NoticeLevel::Warning).join("\n");
    assert!(
        warned.contains(
            "A turn is running. Wait for it to finish (or /interrupt it) before resuming a session."
        ),
        "{warned}"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn an_unreadable_effort_clears_the_previous_engines_label() {
    let mut harness = harness();
    let app = &mut harness.app;
    let mut events = app.restarts.take_events();
    app.remember_effort(Some("low".into()));
    app.restart_boot = booter_answering(sleeping(), Arc::new(Mutex::new(None)), false);
    assert!(app.start_restart(RestartKind::Reload, "s1".into()));
    drive_to_finish(app, &mut events, Duration::from_secs(10)).await;
    assert!(app.restarted.is_some(), "the replacement was adopted");
    assert_eq!(app.state.effort, None);
    assert_eq!(app.session_effort, None);
}

#[cfg(windows)]
#[tokio::test]
async fn signing_in_without_an_engine_still_waits_for_replaced_engines() {
    let dir = tempfile::tempdir().unwrap();
    let held = dir.path().join("held.bin");
    let mut harness = harness();
    let app = &mut harness.app;
    app.shutdown_grace = Duration::ZERO;
    let (engine, _inbound) = coda_client::Engine::spawn(holding(&held)).expect("a child starts");
    wait_until_held(&held).await;
    app.retiring.push(tokio::spawn(async move {
        let _ = engine.shutdown(Duration::from_secs(60)).await;
    }));
    app.set_engine_connected(false);
    let stopped = app.stop_engine_for_auth("Signing in");
    assert!(app.retiring.is_empty(), "the sign-in owns them now");
    tokio::time::timeout(Duration::from_secs(10), stopped)
        .await
        .expect("bounded by the grace");
    assert!(released(&held).await, "stopped before the credential changes");
}

#[tokio::test]
async fn exiting_bounds_the_wait_for_a_restart_that_ignores_its_cancel() {
    let mut harness = harness();
    let app = &mut harness.app;
    app.shutdown_grace = Duration::from_secs(30);
    app.restart_boot = Arc::new(|_, _, _, _, _| std::future::pending().boxed());
    assert!(app.start_restart(RestartKind::Reload, "s1".into()));
    let exit = tokio::time::timeout(Duration::from_secs(10), app.finish(Ok(()), std::time::Instant::now()))
        .await
        .expect("the teardown does not wait out the whole grace for the restart");
    assert!(exit.outcome.is_ok(), "{:?}", exit.outcome);
    assert!(app.restart.is_none());
}
/// A project can bring links under the names of the next seconds.
#[tokio::test]
async fn an_export_without_a_path_writes_only_a_new_file() {
    let (project, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mine = home.path().join("mine.txt");
    std::fs::write(&mine, "MINE").unwrap();
    for second in 0..15 {
        let at = time::OffsetDateTime::now_utc() + time::Duration::seconds(second);
        let (month, day) = (u8::from(at.month()), at.day());
        let name = format!("{}{month:02}{day:02}-{:02}{:02}{:02}", at.year(), at.hour(), at.minute(), at.second());
        let _ = std::fs::hard_link(&mine, project.path().join(format!("coda-conversation-{name}.md")));
    }
    let mut harness = harness();
    let app = &mut harness.app;
    app.paths.project_root = project.path().to_owned();
    app.apply(UiEvent::Submitted { text: "hello".into() });
    app.composer.set_text("/export");
    app.submit().await;
    assert!(notices(app).join("\n").contains("Export failed"), "{:?}", notices(app));
    assert_eq!(std::fs::read_to_string(&mine).unwrap(), "MINE");
}
