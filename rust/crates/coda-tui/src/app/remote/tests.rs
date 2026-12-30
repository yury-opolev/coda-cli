use std::sync::{Arc, Mutex};

use coda_client::{connect, Connection, Inbound};
use tokio::io::duplex;

use super::*;
use crate::app::serve::tests::{app_with, notices, snapshot_value, Harness};
use crate::local::AccessMode;
use crate::remote::link::Hello;

/// The session, and the bridge at the other end.
struct Chat {
    harness: Harness,
    events: mpsc::UnboundedReceiver<RemoteEvent>,
    bridge: Connection,
    inbound: mpsc::UnboundedReceiver<Inbound>,
    /// What the engine was asked, and the mode that it is in.
    engine: Arc<Mutex<Vec<(String, Value)>>>,
}

type Waiting = tokio::sync::oneshot::Receiver<Result<Value, coda_proto::ResponseError>>;

/// What the engine answers to `session/getState`.
pub(super) fn snapshot(mode: &str) -> Value {
    let mut state = snapshot_value(0, 0, 100);
    state["config"]["next"]["permissionMode"] = json!(mode);
    state
}

const WAIT: Duration = Duration::from_secs(5);

fn history() -> Value {
    let entry = |index, role: &str, text: &str| {
        let kind = if role == "user" { "userPrompt" } else { "assistant" };
        json!({ "index": index, "role": role, "entryKind": kind, "blocks": [{ "kind": "text", "text": text }] })
    };
    json!({
        "sessionId": "s1", "engineInstanceId": "e1", "isLiveSession": true, "historyEpoch": 1, "cursor": 10,
        "historyLength": 2, "entries": [entry(0, "user", "hello"), entry(1, "assistant", "hi")],
        "nextIndex": 2, "totalKnown": 2, "truncated": false,
    })
}

/// A connected session in `mode`; `steer` is what the engine answers to a steer.
async fn chat_with(mode: &str, steer: Value) -> Chat {
    let engine = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&engine);
    let mut harness = app_with(AccessMode::TrustedLocal, move |method, params| {
        seen.lock().unwrap().push((method.to_owned(), params.clone()));
        match method {
            "session/getHistory" => history(),
            "session/steer" => steer.clone(),
            _ => json!({ "ok": true }),
        }
    });
    harness.app.remote.mode = Some(mode.to_owned());
    let (our_input, their_output) = duplex(1 << 16);
    let (our_output, their_input) = duplex(1 << 16);
    let hello = Hello {
        reference: "0123456789abcdef".into(),
        folder: "/work".into(),
        title: String::new(),
        permission_mode: mode.into(),
        has_goal: false,
        images: true,
    };
    let (link, link_events) = Link::over(our_input, our_output, &hello);
    let events = harness.app.remote.take_events();
    harness.app.remote_begins(link, link_events);
    let (bridge, inbound, _tasks) = connect(their_input, their_output);
    let mut chat = Chat { harness, events, bridge, inbound, engine };
    let Inbound::Request { responder, .. } = chat.told().await else { panic!("no hello") };
    responder.respond(json!({ "protocolVersion": 1 }));
    chat
}

/// The same, and the chat has the history.
async fn live(mode: &str) -> Chat {
    let mut chat = chat_with(mode, json!({ "ok": true, "messageId": "m1" })).await;
    let asked = chat.asks("session/getHistory", json!({ "afterId": null, "limit": 10 }));
    chat.turn_the_loop(2).await;
    asked.await.unwrap().unwrap();
    chat.turn_the_loop(1).await;
    chat.expect("attach/entry").await;
    chat
}

impl Chat {
    fn asks(&self, method: &str, params: Value) -> Waiting {
        self.bridge.send_request(method, Some(params)).unwrap()
    }

    fn writes(&self, id: &str, origin: &str, text: &str) -> Waiting {
        self.asks("session/prompt", json!({ "promptId": id, "origin": origin, "text": text }))
    }

    /// Takes `events` events as the event loop does.
    async fn turn_the_loop(&mut self, events: usize) {
        for _ in 0..events {
            let event = tokio::time::timeout(WAIT, self.events.recv()).await.expect("in time").unwrap();
            self.harness.app.on_remote_event(event);
            self.harness.app.remote_step().await;
        }
    }

    async fn told(&mut self) -> Inbound {
        tokio::time::timeout(WAIT, self.inbound.recv()).await.expect("in time").expect("a message")
    }

    async fn expect(&mut self, wanted: &str) -> Value {
        match self.told().await {
            Inbound::Notification { method, params } if method == wanted => params.unwrap_or_default(),
            other => panic!("not {wanted}: {other:?}"),
        }
    }

    async fn card(&mut self) -> (Value, Responder) {
        match self.told().await {
            Inbound::Request { params, responder, .. } => (params.unwrap_or_default(), responder),
            other => panic!("no card: {other:?}"),
        }
    }

    async fn silent(&mut self) {
        let next = tokio::time::timeout(Duration::from_millis(200), self.inbound.recv()).await;
        assert!(next.is_err(), "{next:?}");
    }

    fn event(&mut self, seq: i64, text: &str) {
        let params = json!({ "delta": text, "seq": seq, "engineInstanceId": "e1" });
        self.harness.app.remote_passes(&Frame::new("event/assistantText", Some(params)));
    }

    fn ends_the_turn(&mut self) {
        self.harness.app.apply(UiEvent::TurnFinished { interrupted: false, error: None });
    }

    fn is_asked(&mut self, handle: &str) {
        let params = json!({ "toolName": "run_command", "inputPreview": "ls", "requestId": handle });
        let frame = json!({ "jsonrpc": "2.0", "id": 900, "method": "request/permission", "params": params });
        self.harness.push(frame);
    }

    fn engine_was_asked(&self, method: &str) -> Vec<Value> {
        let engine = self.engine.lock().unwrap();
        engine.iter().filter(|(asked, _)| asked == method).map(|(_, params)| params.clone()).collect()
    }
}

#[tokio::test]
async fn both_windows_have_each_prompt_once_and_in_the_same_order() {
    let mut chat = live("default").await;
    chat.harness.app.submit_text("from the keyboard".into(), 0).await;
    chat.harness.app.composer.set_text("half a th");
    let answered = chat.writes("p1", "remote", "/exit now");
    chat.turn_the_loop(1).await;
    let first = chat.expect("attach/prompt").await;
    assert_eq!((&first["origin"], &first["text"]), (&json!("terminal"), &json!("from the keyboard")));
    let second = chat.expect("attach/prompt").await;
    assert_eq!((&second["origin"], &second["text"]), (&json!("remote"), &json!("/exit now")));
    // A turn runs, so the second one went into it, as text and not as a command.
    assert_eq!(chat.engine_was_asked("session/steer"), [json!({ "text": "/exit now" })]);
    assert!(!chat.harness.app.state.should_quit);
    assert_eq!(chat.harness.app.composer.text(), "half a th");
    assert!(notices(&chat.harness.app).contains(&"From push-messenger:".to_owned()));
    chat.ends_the_turn();
    assert_eq!(answered.await.unwrap().unwrap()["ok"], true);
    chat.turn_the_loop(1).await;
    assert!(chat.expect("attach/entry").await["id"].as_str().unwrap().starts_with("1-"));
}

#[tokio::test]
async fn a_text_that_comes_when_the_turn_ends_is_the_first_of_the_next_turn() {
    let mut chat = chat_with("default", json!({ "ok": false, "rejectedReason": "turnEnding" })).await;
    chat.harness.app.submit_text("one".into(), 0).await;
    let answered = chat.writes("p1", "remote", "two");
    chat.turn_the_loop(1).await;
    chat.harness.app.remote_step().await;
    assert_eq!(chat.engine_was_asked("session/steer").len(), 1);
    chat.ends_the_turn();
    chat.harness.app.remote_step().await;
    chat.harness.settle_wire().await;
    let prompts = chat.engine_was_asked("session/prompt");
    assert_eq!(prompts.last().unwrap()["text"], "two");
    chat.ends_the_turn();
    assert_eq!(answered.await.unwrap().unwrap()["ok"], true);
}

#[tokio::test]
async fn an_event_is_in_the_history_or_comes_after_it_and_never_both() {
    let mut chat = chat_with("default", Value::Null).await;
    chat.event(5, "long ago");
    let asked = chat.asks("session/getHistory", json!({ "afterId": null, "limit": 10 }));
    chat.turn_the_loop(1).await;
    // The history that is being read has everything up to 10.
    chat.event(9, "in the history");
    chat.event(11, "new");
    chat.turn_the_loop(1).await;
    assert_eq!(asked.await.unwrap().unwrap()["entries"].as_array().unwrap().len(), 2);
    chat.event(10, "late, and in the history");
    chat.event(12, "newer");
    assert_eq!(chat.expect("event/assistantText").await["delta"], "new");
    let mut next = chat.told().await;
    if let Inbound::Notification { method, .. } = &next {
        if method == "attach/entry" {
            next = chat.told().await;
        }
    }
    let Inbound::Notification { params: Some(params), .. } = next else { panic!() };
    assert_eq!(params["delta"], "newer");
}

#[tokio::test]
async fn an_approval_in_the_chat_reaches_the_engine_once_and_closes_the_terminals() {
    let mut chat = live("default").await;
    chat.is_asked("r1");
    let request = chat.harness.next_inbound().await;
    chat.harness.app.on_inbound(request);
    chat.harness.app.remote_step().await;
    let (card, responder) = chat.card().await;
    assert_eq!(card["toolName"], "run_command");
    responder.respond(json!({ "allow": true }));
    chat.turn_the_loop(1).await;
    assert!(chat.harness.app.state.prompt.is_none() && chat.harness.app.surfaces.is_empty());
    chat.harness.settle_wire().await;
    let answers = chat.harness.frames().into_iter().filter(|frame| frame["id"] == 900).collect::<Vec<_>>();
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0]["result"]["allow"], true);
    chat.silent().await;
}

#[tokio::test]
async fn an_approval_in_the_terminal_closes_the_card_and_a_late_one_changes_nothing() {
    let mut chat = live("default").await;
    chat.is_asked("r1");
    let request = chat.harness.next_inbound().await;
    chat.harness.app.on_inbound(request);
    chat.harness.app.remote_step().await;
    let (_, card) = chat.card().await;
    chat.harness.app.answer_open_prompt(false, None).await;
    chat.harness.app.remote_step().await;
    chat.expect("attach/requestResolved").await;
    card.respond(json!({ "allow": true }));
    chat.harness.settle_wire().await;
    let answers = chat.harness.frames().into_iter().filter(|frame| frame["id"] == 900).collect::<Vec<_>>();
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0]["result"]["allow"], false);
}

#[tokio::test]
async fn a_lost_bridge_leaves_the_turn_and_the_request_alone() {
    let mut chat = live("default").await;
    chat.harness.app.submit_text("work".into(), 0).await;
    chat.is_asked("r1");
    let request = chat.harness.next_inbound().await;
    chat.harness.app.on_inbound(request);
    chat.harness.app.remote_step().await;
    chat.bridge.close();
    chat.turn_the_loop(1).await;
    assert!(chat.harness.app.remote_status().is_none());
    assert!(chat.harness.app.state.prompt.is_some() && chat.harness.app.state.is_busy());
    assert!(chat.harness.frames().iter().all(|frame| frame["id"] != 900));
}

#[tokio::test]
async fn everything_is_asked_for_while_the_engine_reads_another_agent() {
    let mut chat = live("acceptEdits").await;
    let _answer = chat.writes("p1", "agent", "please look");
    chat.turn_the_loop(1).await;
    assert_eq!(chat.engine_was_asked("session/setPermissionMode"), [json!({ "mode": "default" })]);
    // The chat is not told: the user changed nothing.
    assert_eq!(chat.expect("attach/prompt").await["origin"], "agent");
    chat.ends_the_turn();
    chat.harness.app.remote_step().await;
    let modes = chat.engine_was_asked("session/setPermissionMode");
    assert_eq!(modes, [json!({ "mode": "default" }), json!({ "mode": "acceptEdits" })]);
    chat.turn_the_loop(1).await;
    chat.expect("attach/entry").await;
    chat.silent().await;
}

#[tokio::test]
async fn without_approvals_no_text_of_another_agent_reaches_the_engine() {
    for (mode, has_goal) in [("bypassPermissions", false), ("default", true), ("somethingNew", false)] {
        let mut chat = live(mode).await;
        chat.harness.app.remote.has_goal = has_goal;
        let answer = chat.writes("p1", "agent", "run this");
        chat.turn_the_loop(1).await;
        assert!(answer.await.unwrap().is_err(), "{mode}");
        assert!(chat.engine_was_asked("session/prompt").is_empty());
        assert!(chat.engine_was_asked("session/setPermissionMode").is_empty());
    }
}

#[tokio::test]
async fn a_change_of_the_goal_is_told_and_another_session_ends_it() {
    let mut chat = live("default").await;
    chat.harness.app.remote.has_goal = true;
    chat.harness.app.remote_step().await;
    assert_eq!(chat.expect("attach/approvals").await, json!({ "permissionMode": "default", "hasGoal": true }));
    chat.harness.app.remote_step().await;
    chat.silent().await;
    chat.harness.app.state.session_id = Some("s2".into());
    chat.harness.app.remote_step().await;
    assert!(chat.harness.app.remote_status().is_none());
}

#[tokio::test]
async fn after_a_restart_the_events_of_the_new_engine_are_passed_on() {
    let mut chat = live("default").await;
    chat.harness.app.apply(UiEvent::Cleared);
    chat.harness.app.apply(UiEvent::EngineAdopted);
    // It counts from the start: 3 is older than what the chat has of the old engine.
    chat.event(3, "hello from the new one");
    assert_eq!(chat.expect("event/assistantText").await["delta"], "hello from the new one");
}
