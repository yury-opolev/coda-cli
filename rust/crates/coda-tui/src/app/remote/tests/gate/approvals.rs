//! Approvals whose turn is over, prompts without a turn, and texts that come while nobody is signed in.

use super::*;

/// A task in the background asks while the turn of the person runs, and then that turn ends.
async fn outlived(live_chat: bool) -> Chat {
    let mut chat = live_with("default", json!({ "ok": false, "rejectedReason": "noActiveTurn" })).await;
    if !live_chat {
        chat.command("off").await;
    }
    chat.harness.app.submit_text("start a task".into(), 0).await;
    chat.last_key_was(2_000);
    chat.engine_asks_in(None, 1).await;
    chat.steps().await;
    chat
}

fn is_busy(chat: &mut Chat, is_busy: bool) {
    use coda_proto::state::EngineLifecycle::{Busy, Ready};
    chat.harness.app.apply(UiEvent::CoreLifecycle(if is_busy { Busy } else { Ready }));
}

/// The turn ends as the engine tells it: its last output, then that it is free, then the answer to the prompt.
async fn turn_ends(chat: &mut Chat) {
    is_busy(chat, true);
    let ended = coda_proto::Event::TurnComplete { stop_reason: None, interrupted: false, root_turn_id: None, activity_id: None };
    chat.harness.app.apply(UiEvent::Engine(ended));
    chat.steps().await;
    is_busy(chat, false);
    chat.ends_the_turn().await;
    chat.steps().await;
}

fn answers(chat: &Chat) -> Vec<Value> {
    chat.harness.frames().into_iter().filter(|frame| frame["id"] == 900).map(|frame| frame["result"].clone()).collect()
}

#[tokio::test]
async fn an_approval_from_the_chat_reaches_a_task_whose_turn_is_over() {
    for allow in [true, false] {
        let mut chat = outlived(true).await;
        let (_, card) = chat.hears().await.cards.pop().expect("a card");
        turn_ends(&mut chat).await;
        let news = chat.hears().await;
        assert!(news.cards.is_empty() && news.closed == 0, "the same card stays");
        assert!(chat.dialog().is_some(), "the terminal shows it too");
        card.respond(json!({ "allow": allow }));
        chat.drain().await;
        assert_eq!(answers(&chat).len(), 1);
        assert_eq!(answers(&chat)[0]["allow"], allow);
        chat.steps().await;
        assert!(chat.hears().await.cards.is_empty(), "no new card for an answered request");
        assert!(chat.harness.app.state.prompt.is_none() && chat.harness.app.surfaces.is_empty());
        assert!(!chat.harness.app.state.is_busy());
    }
}

#[tokio::test]
async fn the_terminal_answers_a_task_whose_turn_is_over() {
    for with_chat in [true, false] {
        let mut chat = outlived(with_chat).await;
        turn_ends(&mut chat).await;
        chat.decides(KeyCode::Char('y')).await;
        assert_eq!(chat.answer().await["allow"], true, "{with_chat}");
        assert_eq!(answers(&chat).len(), 1);
    }
}

#[tokio::test]
async fn an_open_approval_of_a_task_does_not_hold_up_the_end_of_the_turn() {
    let mut chat = outlived(true).await;
    chat.hears().await;
    turn_ends(&mut chat).await;
    assert!(chat.harness.app.session_rests());
    // The chat has all of the turn, and the next text of the chat is a turn of its own.
    chat.drain().await;
    let _next = chat.writes("p1", "remote", "and now this");
    chat.drain().await;
    assert_eq!(chat.engine_was_asked("session/prompt").len(), 2);
    assert!(chat.harness.app.state.prompt.is_some());
}

#[tokio::test]
async fn what_the_ended_turn_itself_asked_goes_with_it() {
    let mut chat = live("default").await;
    chat.harness.app.submit_text("work".into(), 0).await;
    chat.last_key_was(2_000);
    chat.engine_asks_in(Some("t1"), 1).await;
    assert!(chat.harness.app.state.prompt.is_some());
    turn_ends(&mut chat).await;
    assert!(chat.harness.app.state.prompt.is_none() && chat.dialog().is_none());
}

#[tokio::test]
async fn the_request_of_a_task_comes_up_behind_one_of_the_ended_turn() {
    for is_told in [true, false] {
        let mut chat = live("default").await;
        chat.harness.app.submit_text("work".into(), 0).await;
        chat.last_key_was(2_000);
        let of = |id: &str, turn: Option<&str>| {
            let mut request = json!({
                "requestId": id, "kind": "permission", "issuedAt": "2027-01-01T00:00:00Z", "failClosedDefault": "deny",
                "display": { "toolName": id, "inputPreview": "ls" },
            });
            if let Some(turn) = turn {
                request["turnId"] = json!(turn);
            }
            request
        };
        let (first, second) = (of("of-turn", Some("t1")), of("of-task", None));
        let tell = async |chat: &mut Chat, method: &str, params: Value| {
            chat.harness.push(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
            let told = chat.harness.next_inbound().await;
            chat.harness.app.on_inbound(told);
            chat.steps().await;
        };
        let both = json!({ "request": first, "requests": [first, second], "seq": 1, "engineInstanceId": "e1" });
        tell(&mut chat, "event/requestPending", both).await;
        turn_ends(&mut chat).await;
        if is_told {
            let gone = json!({ "requestId": "of-turn", "kind": "permission", "outcome": "denied", "seq": 2, "engineInstanceId": "e1" });
            tell(&mut chat, "event/requestResolved", gone).await;
        } else {
            // The engine's list says it, after the event got lost.
            let list = json!({ "request": second, "requests": [second], "seq": 2, "engineInstanceId": "e1" });
            tell(&mut chat, "event/requestPending", list).await;
        }
        let shown = format!("{:?}", chat.harness.app.state.prompt);
        assert!(shown.contains("of-task"), "{is_told} {shown}");
    }
}

#[tokio::test]
async fn an_answer_counts_once_and_never_for_another_request() {
    let mut chat = outlived(true).await;
    let (_, card) = chat.hears().await.cards.pop().unwrap();
    turn_ends(&mut chat).await;
    // The terminal is first. The next request of the engine has the same words.
    chat.decides(KeyCode::Char('n')).await;
    assert_eq!(chat.answer().await["allow"], false);
    let params = json!({ "toolName": "run_command", "inputPreview": "ls", "requestId": "r2" });
    chat.harness.push(json!({ "jsonrpc": "2.0", "id": 901, "method": PERMISSION, "params": params }));
    let request = chat.harness.next_inbound().await;
    chat.harness.app.on_inbound(request);
    chat.steps().await;
    card.respond(json!({ "allow": true }));
    chat.drain().await;
    chat.harness.settle_wire().await;
    assert_eq!(answers(&chat).len(), 1);
    assert!(chat.harness.frames().iter().all(|frame| frame["id"] != 901), "nobody answered the second one");
    assert!(chat.harness.app.state.prompt.is_some());
}

#[tokio::test]
async fn the_bridge_hears_that_a_prompt_of_the_terminal_had_no_turn() {
    for (had_turn, error) in [(false, Some("No provider is connected.")), (true, None), (true, Some("The model failed."))] {
        let mut chat = live("default").await;
        chat.harness.app.submit_text("work".into(), 0).await;
        chat.expect("attach/prompt").await;
        if had_turn {
            let ended = json!({ "interrupted": false, "seq": 11, "engineInstanceId": "e1" });
            chat.harness.app.remote_passes("event/turnComplete", Some(&ended));
            chat.expect("event/turnComplete").await;
        }
        chat.harness.app.turn = None;
        chat.harness.app.apply(UiEvent::TurnFinished { interrupted: false, error: error.map(str::to_owned) });
        let mut ends = 0;
        while let Ok(Some(next)) = tokio::time::timeout(Duration::from_millis(80), chat.inbound.recv()).await {
            if let Inbound::Notification { method, params } = next {
                if method == "event/turnComplete" {
                    assert_eq!(params.unwrap()["interrupted"], false);
                    ends += 1;
                }
            }
        }
        assert_eq!(ends, usize::from(!had_turn), "{error:?}");
    }
}

#[tokio::test]
async fn a_text_that_comes_while_nobody_is_signed_in_waits_and_the_chat_is_told() {
    let mut chat = live("default").await;
    chat.harness.app.set_engine_connected(false);
    chat.steps().await;
    chat.hears().await;
    let first = chat.writes("p1", "remote", "deploy it");
    let _second = chat.writes("p2", "remote", "and test it");
    chat.drain().await;
    let note = chat.expect("attach/note").await;
    let text = note["text"].as_str().unwrap();
    assert!(text.starts_with("No provider is connected in this session, so nothing can run."), "{text}");
    assert!(!text.contains('\n') && text.contains("waits") && text.contains("/login") && text.contains("/stop"));
    chat.steps().await;
    chat.silent().await;
    assert!(chat.engine_was_asked("session/prompt").is_empty());
    // Somebody signs in: both run, in their order.
    chat.harness.app.set_engine_connected(true);
    chat.steps().await;
    assert_eq!(chat.engine_was_asked("session/prompt")[0]["text"], "deploy it");
    chat.ends_the_turn().await;
    assert!(first.await.unwrap().is_ok());

    // A stop takes the text back.
    let mut chat = live("default").await;
    chat.harness.app.set_engine_connected(false);
    let text = chat.writes("p1", "remote", "deploy it");
    chat.drain().await;
    let _stop = chat.asks("session/interrupt", json!({}));
    chat.drain().await;
    assert_eq!(text.await.unwrap().unwrap()["interrupted"], true);
    chat.harness.app.set_engine_connected(true);
    chat.steps().await;
    assert!(chat.engine_was_asked("session/prompt").is_empty());

    // Another session hears that its request waits.
    let mut chat = live(YOLO).await;
    chat.harness.app.set_engine_connected(false);
    let _request = chat.gets("p1", "one", shop(true)).await;
    assert_eq!(chat.hears().await.states, told(&[("p1", "waiting")]));
}
