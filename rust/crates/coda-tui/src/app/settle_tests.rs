//! Reconciliation reads in flight: the loop keeps serving the keyboard while
//! the engine is silent, and nothing engine-bound overtakes the read.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::{json, Value};

use super::serve::tests::{
    app_pump, client_answers, notices, permission_request, snapshot_listing, snapshot_value,
    warnings, Harness,
};
use super::settle::{SettleContext, SettleReply, MAX_DEFERRED};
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

fn prompts(harness: &Harness) -> Vec<Value> {
    harness
        .frames()
        .into_iter()
        .filter(|frame| frame["method"] == "session/prompt")
        .collect()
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
    assert!(app.deferred.is_empty(), "nothing local was deferred");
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

#[tokio::test]
async fn a_submission_during_an_in_flight_read_is_deferred_then_sent_once() {
    let mut harness = silent_on("session/getHistory");
    harness.app.metadata_timeout = Duration::from_millis(300);
    only(&mut harness.app, "history");
    harness.app.start_settle(Instant::now()).await;

    harness.app.composer.set_text("hi");
    promptly("submitting", harness.app.apply_input(key(KeyCode::Enter))).await;
    harness.settle_wire().await;

    assert!(prompts(&harness).is_empty(), "nothing is sent alongside the read");
    assert_eq!(harness.app.deferred.len(), 1);
    assert!(harness.app.composer.is_empty(), "the draft was taken, as on any submission");
    let hint = harness.app.state.hints.current(Instant::now()).unwrap_or_default().to_owned();
    assert!(hint.contains("Waiting for the engine"), "the wait is visible: {hint:?}");

    let answer = reply(&mut harness.app).await;
    harness.app.on_settle_reply(answer);
    harness.app.settle_step(Instant::now()).await;
    harness.app.settle_step(Instant::now()).await;
    harness.settle_wire().await;

    let sent = prompts(&harness);
    assert_eq!(sent.len(), 1, "sent exactly once: {sent:?}");
    assert_eq!(sent[0]["params"]["text"], "hi");
    assert!(harness.app.deferred.is_empty());
}

#[tokio::test]
async fn deferred_queue_is_bounded() {
    let mut harness = silent_on("session/getHistory");
    let app = &mut harness.app;
    app.metadata_timeout = Duration::from_secs(5);
    only(app, "history");
    app.start_settle(Instant::now()).await;

    for index in 0..MAX_DEFERRED {
        app.composer.set_text(format!("message {index}"));
        app.apply_input(key(KeyCode::Enter)).await;
    }
    assert_eq!(app.deferred.len(), MAX_DEFERRED);

    app.composer.set_text("one too many");
    app.apply_input(key(KeyCode::Enter)).await;
    assert_eq!(app.deferred.len(), MAX_DEFERRED, "the queue does not grow");
    assert_eq!(app.composer.text(), "one too many", "the draft is put back");
    let warnings = warnings(app);
    assert!(
        warnings.iter().any(|w| w.contains("still waiting for the engine")),
        "the refusal is visible: {warnings:?}"
    );
}

#[tokio::test]
async fn engine_bound_surface_actions_wait_and_local_ones_do_not() {
    use crate::surface::SurfaceAction;
    let mut harness = silent_on("session/getHistory");
    let app = &mut harness.app;
    app.metadata_timeout = Duration::from_secs(5);
    only(app, "history");
    app.start_settle(Instant::now()).await;

    promptly("a local action", app.surface_action(SurfaceAction::ExplainSkillToggle)).await;
    assert!(app.deferred.is_empty(), "a notice does not wait for the engine");
    assert!(notices(app).iter().any(|n| n.contains("SKILL.md")));

    let delete = SurfaceAction::DeleteSchedule("nightly".into());
    promptly("an engine action", app.surface_action(delete.clone())).await;
    promptly("the same action again", app.surface_action(delete)).await;
    assert_eq!(app.deferred.len(), 1, "an equivalent request is held once");

    let answer = |allowed| SurfaceAction::AnswerPrompt { allowed, answer: None };
    promptly("an answer", app.surface_action(answer(true))).await;
    promptly("a second answer", app.surface_action(answer(false))).await;
    assert_eq!(app.deferred.len(), 2, "one decision per prompt");

    promptly("Ctrl+B", app.request_background_now()).await;
    assert_eq!(app.deferred.len(), 3);
}
#[tokio::test]
async fn a_failed_deferred_submission_never_overwrites_a_newer_draft() {
    let mut harness = silent_on("session/getHistory");
    harness.app.metadata_timeout = Duration::from_millis(300);
    only(&mut harness.app, "history");
    harness.app.start_settle(Instant::now()).await;
    harness.app.composer.set_text("first message");
    harness.app.apply_input(key(KeyCode::Enter)).await;
    harness.app.composer.set_text("newer draft");

    let answer = reply(&mut harness.app).await;
    harness.app.on_settle_reply(answer);
    // Sending now fails: the draft it restores must not replace the newer one.
    harness.app.engine_connected = false;
    harness.app.settle_step(Instant::now()).await;

    let text = harness.app.composer.text().to_owned();
    assert!(text.contains("first message"), "the failed submission was lost: {text:?}");
    assert!(text.contains("newer draft"), "the newer draft was overwritten: {text:?}");
}

#[tokio::test]
async fn a_staged_restart_holds_reads_and_deferred_actions() {
    let command = if cfg!(windows) {
        coda_client::EngineCommand::new("powershell.exe").args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Start-Sleep -Seconds 30",
        ])
    } else {
        coda_client::EngineCommand::new("sleep").arg("30")
    };
    let (staged, staged_inbound) = coda_client::Engine::spawn(command).expect("staged engine");
    let mut harness = silent_on("session/getHistory");
    let app = &mut harness.app;
    only(app, "state");
    app.defer_submission("after the restart".into(), 0);
    app.restarted = Some((staged, staged_inbound));

    app.settle_step(Instant::now()).await;
    assert!(app.settle_op.is_none(), "a read was issued on the connection being replaced");
    assert_eq!(app.deferred.len(), 1, "a held action ran before the restart was swapped in");

    let (_old_tx, mut inbound) = tokio::sync::mpsc::unbounded_channel();
    app.swap_in_restarted(&mut inbound).await;
    assert!(app.restarted.is_none(), "the restart was swapped in");
    if let Some(engine) = app.owned_engine.take() {
        let _ = engine.shutdown(Duration::from_millis(100)).await;
    }
}

fn methods(harness: &Harness) -> Vec<String> {
    harness.calls.lock().unwrap().clone()
}

fn position(calls: &[String], method: &str) -> Option<usize> {
    calls.iter().position(|call| call == method)
}

/// Completes reads and replays what was held, the way successive loop
/// iterations do, until nothing is in flight or held.
async fn settle_fully(app: &mut App) {
    for _ in 0..20 {
        app.settle_step(Instant::now()).await;
        if app.settle_op.is_some() {
            let answer = reply(app).await;
            app.on_settle_reply(answer);
        } else if app.deferred.is_empty() {
            return;
        }
    }
    panic!("the client never settled: {:?}", app.deferred);
}

#[tokio::test]
async fn a_deferred_submission_waits_for_the_reads_the_snapshot_left_owed() {
    let mut harness = app_pump(AccessMode::TrustedLocal, |method, _| match method {
        "session/getState" => Some(Ok(snapshot_value(0, 0, 100))),
        _ => Some(Ok(json!({}))),
    });
    harness.app.metadata_timeout = Duration::from_millis(300);
    only(&mut harness.app, "state");
    // Owed behind the snapshot, as a gap or a reset leaves it.
    harness.app.needs_rehydrate = true;
    harness.app.start_settle(Instant::now()).await;
    harness.app.composer.set_text("hi");
    harness.app.apply_input(key(KeyCode::Enter)).await;
    assert_eq!(harness.app.deferred.len(), 1);

    let answer = reply(&mut harness.app).await;
    harness.app.on_settle_reply(answer);
    harness.app.settle_step(Instant::now()).await;
    harness.settle_wire().await;
    assert!(
        position(&methods(&harness), "session/getHistory").is_some(),
        "the owed history read was not issued next: {:?}",
        methods(&harness)
    );
    assert!(prompts(&harness).is_empty(), "the submission overtook the history read");

    settle_fully(&mut harness.app).await;
    harness.settle_wire().await;
    let calls = methods(&harness);
    let history = position(&calls, "session/getHistory").expect("history read");
    let prompt = position(&calls, "session/prompt").expect("the prompt went out");
    assert!(history < prompt, "{calls:?}");
}

#[tokio::test]
async fn a_deferred_answer_never_lands_on_the_prompt_that_replaced_it() {
    use crate::surface::SurfaceAction;
    let mut harness = app_pump(AccessMode::TrustedLocal, |method, _| match method {
        // Still waiting for B; A is over.
        "session/getState" => Some(Ok(snapshot_listing(&["req-e1-62"]))),
        _ => Some(Ok(json!({}))),
    });
    harness.push(permission_request(61, "req-e1-61"));
    let message = harness.next_inbound().await;
    harness.app.on_inbound(message);
    harness.push(permission_request(62, "req-e1-62"));
    let message = harness.next_inbound().await;
    harness.app.on_inbound(message);
    assert_eq!(harness.app.pending.current().map(|e| e.key()).as_deref(), Some("req-e1-61"));
    assert!(harness.app.state.prompt.is_some(), "A is on screen");

    only(&mut harness.app, "state");
    harness.app.start_settle(Instant::now()).await;
    let allow = SurfaceAction::AnswerPrompt { allowed: true, answer: None };
    promptly("answering A", harness.app.surface_action(allow)).await;
    assert_eq!(harness.app.deferred.len(), 1, "the answer waits for the read");

    let answer = reply(&mut harness.app).await;
    harness.app.on_settle_reply(answer);
    assert_eq!(harness.app.pending.keys(), ["req-e1-62"], "the snapshot retired A");
    assert!(harness.app.state.prompt.is_some(), "B took the screen");

    harness.app.metadata_timeout = Duration::from_millis(300);
    settle_fully(&mut harness.app).await;
    harness.settle_wire().await;

    assert!(
        client_answers(&harness.frames()).is_empty(),
        "the answer given to A was sent to B: {:?}",
        harness.frames()
    );
    assert_eq!(harness.app.pending.keys(), ["req-e1-62"], "B is still unanswered");
    assert!(harness.app.state.prompt.is_some(), "B is still on screen");
    let warnings = warnings(&harness.app);
    assert!(
        warnings.iter().any(|w| w.contains("taken down before your answer could be sent")),
        "the dropped answer is visible: {warnings:?}"
    );
}

#[tokio::test]
async fn a_deferred_answer_reaches_the_prompt_it_was_given_for() {
    use crate::surface::SurfaceAction;
    let mut harness = silent_on("session/getHistory");
    harness.app.metadata_timeout = Duration::from_millis(300);
    harness.push(permission_request(61, "req-e1-61"));
    let message = harness.next_inbound().await;
    harness.app.on_inbound(message);
    only(&mut harness.app, "history");
    harness.app.start_settle(Instant::now()).await;
    let allow = SurfaceAction::AnswerPrompt { allowed: true, answer: None };
    harness.app.surface_action(allow).await;
    assert_eq!(harness.app.deferred.len(), 1);

    settle_fully(&mut harness.app).await;
    harness.settle_wire().await;
    let answers = client_answers(&harness.frames()).into_iter().cloned().collect::<Vec<_>>();
    assert_eq!(answers.len(), 1, "{answers:?}");
    assert_eq!(answers[0]["id"], 61);
    assert!(harness.app.state.prompt.is_none());
}

/// A turn whose outcome arrived with a long backlog still to apply.
fn finishing(app: &mut App) -> tokio::sync::mpsc::UnboundedReceiver<coda_client::Inbound> {
    let (queue, mut inbound) = tokio::sync::mpsc::unbounded_channel();
    for index in 1..=1_000 {
        queue
            .send(coda_client::Inbound::Notification {
                method: "event/assistantText".into(),
                params: Some(json!({ "delta": "x", "seq": index, "engineInstanceId": "e1" })),
            })
            .expect("queued");
    }
    app.apply(crate::state::UiEvent::Submitted { text: "go".into() });
    app.finish_turn(&mut inbound, super::TurnOutcome { result: Ok(json!({})) });
    assert!(app.pending_finish.is_some() && app.state.is_busy());
    inbound
}

#[tokio::test]
async fn a_message_sent_while_a_turn_finishes_starts_a_new_turn() {
    let mut harness = silent_on("never");
    harness.app.metadata_timeout = Duration::from_millis(300);
    let mut inbound = finishing(&mut harness.app);

    harness.app.composer.set_text("next");
    harness.app.apply_input(key(KeyCode::Enter)).await;
    harness.settle_wire().await;
    assert_eq!(harness.app.deferred.len(), 1, "held until the turn has finished");
    assert!(position(&methods(&harness), "session/steer").is_none(), "steered into a finished turn");

    while harness.app.pending_finish.is_some() {
        harness.app.continue_finish(&mut inbound);
    }
    settle_fully(&mut harness.app).await;
    harness.settle_wire().await;
    let sent = prompts(&harness);
    assert_eq!(sent.len(), 1, "{:?}", methods(&harness));
    assert_eq!(sent[0]["params"]["text"], "next");
    assert!(position(&methods(&harness), "session/steer").is_none());
}

fn ctrl(c: char) -> InputAction {
    InputAction::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
}

#[tokio::test]
async fn an_interrupt_after_a_held_submission_runs_after_it() {
    let mut harness = silent_on("session/getHistory");
    harness.app.metadata_timeout = Duration::from_millis(300);
    harness.app.apply(crate::state::UiEvent::Submitted { text: "go".into() });
    only(&mut harness.app, "history");
    harness.app.start_settle(Instant::now()).await;

    harness.app.composer.set_text("more");
    harness.app.apply_input(key(KeyCode::Enter)).await;
    harness.app.apply_input(key(KeyCode::Esc)).await;
    harness.app.apply_input(key(KeyCode::Esc)).await;
    harness.settle_wire().await;
    assert!(
        position(&methods(&harness), "session/interrupt").is_none(),
        "the interrupt overtook the held submission: {:?}",
        methods(&harness)
    );

    settle_fully(&mut harness.app).await;
    harness.settle_wire().await;
    let calls = methods(&harness);
    let steer = position(&calls, "session/steer").expect("the held message was steered");
    let interrupt = position(&calls, "session/interrupt").expect("the interrupt was sent");
    assert!(steer < interrupt, "{calls:?}");
}

#[tokio::test]
async fn quitting_gives_held_messages_back_before_it_exits() {
    let mut harness = silent_on("session/getHistory");
    let app = &mut harness.app;
    app.metadata_timeout = Duration::from_secs(5);
    only(app, "history");
    app.start_settle(Instant::now()).await;
    app.composer.set_text("keep me");
    app.apply_input(key(KeyCode::Enter)).await;
    app.composer.set_text("draft");

    app.apply_input(ctrl('c')).await;
    app.apply_input(ctrl('c')).await;
    assert!(!app.state.should_quit, "a held message was dropped by the quit");
    assert_eq!(app.composer.text(), "keep me\ndraft");
    assert!(app.deferred.is_empty());
    let warnings = warnings(app);
    assert!(
        warnings.iter().any(|w| w.contains("1 message(s) were still waiting for the engine")),
        "{warnings:?}"
    );

    app.apply_input(ctrl('c')).await;
    app.apply_input(ctrl('c')).await;
    assert!(app.state.should_quit, "the second quit exits");
}

#[tokio::test]
async fn an_interrupt_while_a_turn_finishes_never_reaches_the_engine() {
    let mut harness = silent_on("never");
    harness.app.metadata_timeout = Duration::from_millis(300);
    let mut inbound = finishing(&mut harness.app);

    harness.app.apply_input(key(KeyCode::Esc)).await;
    harness.app.apply_input(key(KeyCode::Esc)).await;
    while harness.app.pending_finish.is_some() {
        harness.app.continue_finish(&mut inbound);
    }
    settle_fully(&mut harness.app).await;
    harness.settle_wire().await;
    assert!(
        position(&methods(&harness), "session/interrupt").is_none(),
        "an interrupt went to a turn that had already ended: {:?}",
        methods(&harness)
    );
    assert!(!harness.app.state.interrupting);
}

#[tokio::test]
async fn only_harmless_repeats_are_held_once() {
    use crate::surface::SurfaceAction;
    let mut harness = silent_on("session/getHistory");
    let app = &mut harness.app;
    app.metadata_timeout = Duration::from_secs(5);
    only(app, "history");
    app.start_settle(Instant::now()).await;

    let up = SurfaceAction::AdjustModelEffort { model: "m".into(), direction: 1 };
    app.surface_action(up.clone()).await;
    app.surface_action(up).await;
    assert_eq!(app.deferred.len(), 2, "each effort step counts");
    let toggle = SurfaceAction::TogglePlugin("p".into());
    app.surface_action(toggle.clone()).await;
    app.surface_action(toggle).await;
    assert_eq!(app.deferred.len(), 4, "a double toggle is not one toggle");
    let delete = SurfaceAction::DeleteSchedule("nightly".into());
    app.surface_action(delete.clone()).await;
    app.surface_action(delete).await;
    assert_eq!(app.deferred.len(), 5, "a repeated delete is held once");
}

#[tokio::test]
async fn a_bang_command_runs_during_an_in_flight_read() {
    let mut harness = silent_on("session/getHistory");
    let app = &mut harness.app;
    app.metadata_timeout = Duration::from_secs(5);
    only(app, "history");
    app.start_settle(Instant::now()).await;

    app.composer.set_text("!echo hi");
    promptly("a ! command", app.apply_input(key(KeyCode::Enter))).await;
    assert!(app.deferred.is_empty(), "a ! command never touches the engine");
    assert!(app.shell_jobs.is_running());
    app.shell_jobs.abort();
}

#[tokio::test]
async fn a_deliberate_disconnect_mid_snapshot_reports_no_lost_events() {
    let mut harness = silent_on("session/getState");
    let app = &mut harness.app;
    only(app, "state");
    app.start_settle(Instant::now()).await;
    for seq in [1, 3] {
        app.on_inbound(coda_client::Inbound::Notification {
            method: "event/assistantText".into(),
            params: Some(json!({ "delta": "x", "seq": seq, "engineInstanceId": "e1" })),
        });
    }
    assert!(app.view.is_resyncing());

    app.set_engine_connected(false);
    let warnings = warnings(app);
    assert!(
        !warnings.iter().any(|w| w.contains("never arrived")),
        "a disconnect the user asked for was reported as lost events: {warnings:?}"
    );
}

#[tokio::test]
async fn a_held_message_whose_images_were_removed_is_given_back() {
    let mut harness = silent_on("session/getHistory");
    harness.app.metadata_timeout = Duration::from_millis(300);
    only(&mut harness.app, "history");
    harness.app.start_settle(Instant::now()).await;
    harness.app.composer.set_text("look at");
    let marker = harness.app.stage_image_bytes("image/png", b"not really a png");
    harness.app.apply_input(key(KeyCode::Enter)).await;
    assert_eq!(harness.app.deferred.len(), 1);
    harness.app.staged_images.clear();

    settle_fully(&mut harness.app).await;
    harness.settle_wire().await;
    assert!(prompts(&harness).is_empty(), "sent without the images it referenced");
    assert!(harness.app.composer.text().contains(&marker), "the message was lost");
    let warnings = warnings(&harness.app);
    assert!(warnings.iter().any(|w| w.contains("image")), "{warnings:?}");
}

/// Marks the engine able to take images on a steered message, and to accept
/// every steer.
fn steering_images(harness: &mut Harness) {
    use coda_proto::messages::{CapabilityEntry, InitializeResult, STEERING_IMAGES_CAPABILITY};
    let mut capabilities = std::collections::HashMap::new();
    capabilities.insert(STEERING_IMAGES_CAPABILITY.to_string(), CapabilityEntry::supported());
    harness.app.view.on_initialize(&InitializeResult {
        protocol_version: "1".into(),
        session_id: "s1".into(),
        server_info: "in-process".into(),
        capabilities: Some(capabilities),
        ..Default::default()
    });
}

fn engine_taking_steers() -> Harness {
    let mut harness = app_pump(AccessMode::TrustedLocal, |method, _| match method {
        "session/getHistory" => None,
        "session/steer" => Some(Ok(json!({ "ok": true, "messageId": "m1" }))),
        _ => Some(Ok(json!({}))),
    });
    steering_images(&mut harness);
    harness.app.metadata_timeout = Duration::from_millis(300);
    only(&mut harness.app, "history");
    harness
}

fn sent_images(frame: &Value) -> Vec<String> {
    frame["params"]["images"]
        .as_array()
        .map(|images| images.iter().map(|image| image["base64"].as_str().unwrap_or_default().to_owned()).collect())
        .unwrap_or_default()
}

#[tokio::test]
async fn two_held_messages_each_go_out_with_their_own_image() {
    use super::image::base64_encode;
    let mut harness = engine_taking_steers();
    harness.app.start_settle(Instant::now()).await;
    harness.app.composer.set_text("first");
    harness.app.stage_image_bytes("image/png", b"image one");
    harness.app.apply_input(key(KeyCode::Enter)).await;
    harness.app.composer.set_text("second");
    harness.app.stage_image_bytes("image/png", b"image two");
    harness.app.apply_input(key(KeyCode::Enter)).await;
    assert_eq!(harness.app.deferred.len(), 2);

    settle_fully(&mut harness.app).await;
    harness.settle_wire().await;
    let warnings = warnings(&harness.app);
    assert!(!warnings.iter().any(|w| w.contains("image")), "{warnings:?}");
    let sent: Vec<Value> = harness
        .frames()
        .into_iter()
        .filter(|frame| frame["method"] == "session/prompt" || frame["method"] == "session/steer")
        .collect();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(sent_images(&sent[0]), [base64_encode(b"image one")]);
    assert_eq!(sent_images(&sent[1]), [base64_encode(b"image two")]);
    assert!(harness.app.staged_images.is_empty(), "both images went out");
}

#[tokio::test]
async fn sending_a_held_message_keeps_the_image_of_a_newer_draft() {
    use super::image::base64_encode;
    let mut harness = engine_taking_steers();
    harness.app.start_settle(Instant::now()).await;
    harness.app.composer.set_text("held");
    harness.app.stage_image_bytes("image/png", b"held image");
    harness.app.apply_input(key(KeyCode::Enter)).await;
    assert_eq!(harness.app.deferred.len(), 1);
    harness.app.composer.set_text("newer");
    let marker = harness.app.stage_image_bytes("image/png", b"newer image");

    settle_fully(&mut harness.app).await;
    assert!(harness.app.composer.text().contains(&marker), "the newer draft was kept");
    assert_eq!(harness.app.staged_images.len(), 1, "the newer draft's image was released");

    harness.app.apply_input(key(KeyCode::Enter)).await;
    harness.settle_wire().await;
    let steers: Vec<Value> =
        harness.frames().into_iter().filter(|frame| frame["method"] == "session/steer").collect();
    assert_eq!(steers.len(), 1, "{steers:?}");
    assert_eq!(sent_images(&steers[0]), [base64_encode(b"newer image")]);
}

#[tokio::test]
async fn a_draft_naming_a_removed_image_is_kept_rather_than_sent_without_it() {
    let mut harness = app_pump(AccessMode::TrustedLocal, |_, _| Some(Ok(json!({}))));
    harness.app.composer.set_text("look at");
    let marker = harness.app.stage_image_bytes("image/png", b"gone");
    harness.app.staged_images.clear();

    harness.app.apply_input(key(KeyCode::Enter)).await;
    harness.settle_wire().await;
    assert!(prompts(&harness).is_empty(), "sent without the image it referenced");
    assert!(harness.app.composer.text().contains(&marker), "the draft was lost");
    let warnings = warnings(&harness.app);
    assert!(warnings.iter().any(|w| w.contains("image")), "{warnings:?}");
}

#[tokio::test]
async fn a_held_answer_is_dropped_when_the_engine_was_replaced() {
    use crate::surface::SurfaceAction;
    let mut harness = app_pump(AccessMode::TrustedLocal, |method, _| match method {
        "session/getState" => {
            let mut snapshot = snapshot_listing(&["req-e1-61"]);
            snapshot["engineInstanceId"] = json!("e2");
            Some(Ok(snapshot))
        }
        _ => Some(Ok(json!({}))),
    });
    // Raised before the connection named an instance, so no registry check
    // can tell which engine it belongs to.
    harness.push(permission_request(61, "req-e1-61"));
    let message = harness.next_inbound().await;
    harness.app.on_inbound(message);
    only(&mut harness.app, "state");
    assert_eq!(harness.app.view.engine_instance_id(), Some("e1"));
    harness.app.start_settle(Instant::now()).await;
    let allow = SurfaceAction::AnswerPrompt { allowed: true, answer: None };
    harness.app.surface_action(allow).await;
    assert_eq!(harness.app.deferred.len(), 1, "the answer waits for the read");

    harness.app.metadata_timeout = Duration::from_millis(300);
    settle_fully(&mut harness.app).await;
    harness.settle_wire().await;
    assert_eq!(harness.app.view.engine_instance_id(), Some("e2"));
    assert!(
        client_answers(&harness.frames()).is_empty(),
        "an answer given on one engine reached its replacement: {:?}",
        harness.frames()
    );
    let warnings = warnings(&harness.app);
    assert!(
        warnings.iter().any(|w| w.contains("taken down before your answer could be sent")),
        "{warnings:?}"
    );
}

#[tokio::test]
async fn a_held_answer_reaches_its_decision_when_the_dialog_is_closed_meanwhile() {
    use crate::surface::prompt::PROMPT_KEY;
    use crate::surface::SurfaceAction;
    let typed = SurfaceAction::TypedOverSession { key: PROMPT_KEY.into(), text: "es".into(), then: None };
    for closes in [typed, SurfaceAction::PutPromptAside] {
        let mut harness = silent_on("session/getHistory");
        harness.app.metadata_timeout = Duration::from_millis(300);
        harness.push(json!({
            "jsonrpc": "2.0", "id": 61, "method": "request/question",
            "params": { "requestId": "req-e1-61", "question": "Which?", "options": ["a"], "allowFreeText": true, "acceptsImages": true },
        }));
        let message = harness.next_inbound().await;
        harness.app.on_inbound(message);
        let view = harness.app.surfaces.top_question_mut().expect("the question");
        view.attach_image("image/png", "AAAA".into()).expect("it takes images");
        only(&mut harness.app, "history");
        harness.app.start_settle(Instant::now()).await;
        let answer = SurfaceAction::AnswerPrompt { allowed: true, answer: Some("a".into()) };
        harness.app.surface_action(answer).await;
        assert_eq!(harness.app.deferred.len(), 1);
        harness.app.surface_action(closes.clone()).await;
        assert!(harness.app.surfaces.is_empty());

        settle_fully(&mut harness.app).await;
        harness.settle_wire().await;
        let answers = client_answers(&harness.frames()).into_iter().cloned().collect::<Vec<_>>();
        assert_eq!(answers.len(), 1, "{closes:?} {answers:?}");
        let wanted = json!({ "answer": "a", "images": [{ "mediaType": "image/png", "base64": "AAAA" }] });
        assert_eq!(answers[0]["result"], wanted, "{closes:?}");
        assert!(harness.app.state.prompt.is_none());
        assert!(!warnings(&harness.app).iter().any(|line| line.contains("taken down")));
    }
}

#[tokio::test]
async fn a_held_answer_reaches_a_task_whose_turn_ends_meanwhile() {
    use crate::surface::SurfaceAction;
    let mut harness = silent_on("session/getHistory");
    harness.app.metadata_timeout = Duration::from_millis(300);
    harness.push(permission_request(61, "req-e1-61"));
    let message = harness.next_inbound().await;
    harness.app.on_inbound(message);
    only(&mut harness.app, "history");
    harness.app.start_settle(Instant::now()).await;
    harness.app.surface_action(SurfaceAction::AnswerPrompt { allowed: true, answer: None }).await;
    assert_eq!(harness.app.deferred.len(), 1);
    harness.app.apply(crate::state::UiEvent::TurnFinished { interrupted: false, error: None });

    settle_fully(&mut harness.app).await;
    harness.settle_wire().await;
    assert_eq!(client_answers(&harness.frames()).len(), 1);
    assert!(harness.app.state.prompt.is_none() && harness.app.surfaces.is_empty());
    assert!(!warnings(&harness.app).iter().any(|line| line.contains("taken down")));
}

#[tokio::test]
async fn a_held_answer_is_for_its_own_request_only() {
    use crate::surface::SurfaceAction;
    let mut harness = silent_on("session/getHistory");
    harness.app.metadata_timeout = Duration::from_millis(300);
    harness.push(permission_request(61, "req-e1-61"));
    let message = harness.next_inbound().await;
    harness.app.on_inbound(message);
    only(&mut harness.app, "history");
    harness.app.start_settle(Instant::now()).await;
    harness.app.surface_action(SurfaceAction::AnswerPrompt { allowed: true, answer: None }).await;
    assert_eq!(harness.app.deferred.len(), 1);
    // The engine asks for something else under the same name.
    harness.app.pending.clear();
    harness.push(permission_request(62, "req-e1-61"));
    let message = harness.next_inbound().await;
    harness.app.on_inbound(message);

    settle_fully(&mut harness.app).await;
    harness.settle_wire().await;
    assert!(client_answers(&harness.frames()).is_empty(), "{:?}", harness.frames());
    assert!(harness.app.state.prompt.is_some());
}
