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
use super::serve::tests::{app_with, notices, notices_at, outputs, Harness};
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
    Arc::new(|_, _, _, stop| async move { Err(BootError::Stopped(stop.await)) }.boxed())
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
    std::fs::write(path, b"held").expect("seed the held file");
    let script = format!(
        "$f=[System.IO.File]::Open('{}','Open','Read','None'); Start-Sleep -Seconds 120",
        path.display()
    );
    coda_client::EngineCommand::new("powershell.exe")
        .arg("-NoProfile")
        .arg("-NonInteractive")
        .arg("-Command")
        .arg(script)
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

type Wire = Arc<Mutex<Vec<String>>>;

/// A started replacement: a real child (so ownership and shutdown are real)
/// and an in-process peer answering the post-boot reads.
#[cfg(windows)]
async fn fake_booted(command: coda_client::EngineCommand) -> (crate::api::boot::Booted, Wire) {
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
                    "model/reasoningCapability" => {
                        json!({ "supported": true, "levels": ["low", "high"], "current": "high" })
                    }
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
        },
        session_id: "s1".into(),
        forked_from: None,
        notices: Vec::new(),
    };
    (booted, asked)
}

#[cfg(windows)]
fn sleeping() -> coda_client::EngineCommand {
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
    Arc::new(move |_, _, mut observer, _stop| {
        let command = command.clone();
        let wire = Arc::clone(&wire);
        async move {
            observer(Status::new(crate::api::boot::PHASE_STARTING));
            tokio::time::sleep(Duration::from_millis(300)).await;
            observer(Status::new(crate::api::boot::PHASE_OPENING));
            let (booted, asked) = fake_booted(command).await;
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
    let generation_before = harness.app.restart.as_ref().map(|r| r.progress.started);

    for text in ["hello", "/resume 1", "/plugin reload", "/login", "!echo hi"] {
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
    assert!(!harness.app.shell_jobs.is_running(), "no shell command started");

    let before = notices(&harness.app).len();
    harness
        .app
        .surface_action(crate::surface::SurfaceAction::ResumeSession("x".into()))
        .await;
    assert_eq!(notices(&harness.app).len(), before + 1);
    assert_eq!(harness.app.restart.as_ref().map(|r| r.progress.started), generation_before);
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
}

#[cfg(windows)]
#[tokio::test]
async fn a_failed_resume_says_what_failed_and_that_nothing_changed() {
    let mut harness = harness();
    let app = &mut harness.app;
    let mut events = app.restarts.take_events();
    app.apply(UiEvent::Submitted { text: "keep me".into() });
    app.restart_boot =
        Arc::new(|_, _, _, _| async { Err(BootError::NotFound("gone".into())) }.boxed());
    app.resume_to_session("gone".into()).await;
    drive_to_finish(app, &mut events, Duration::from_secs(5)).await;
    let errors = notices_at(app, NoticeLevel::Error).join("\n");
    assert!(errors.contains("Could not resume the session: No session 'gone'"), "{errors}");
    assert!(errors.contains("Nothing was changed"), "{errors}");
    assert!(keeps(app, "keep me"));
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
async fn a_cancel_that_loses_the_race_to_success_still_changes_nothing() {
    let mut harness = harness();
    let app = &mut harness.app;
    let mut events = app.restarts.take_events();
    app.apply(UiEvent::Submitted { text: "keep me".into() });
    // A boot that ignores the stop signal and fails late, like one finishing
    // just as the key is pressed.
    app.restart_boot = Arc::new(|_, _, _, _| {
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
