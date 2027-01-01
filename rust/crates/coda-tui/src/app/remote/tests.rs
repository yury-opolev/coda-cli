use std::sync::{Arc, Mutex};

use coda_client::{connect, Connection, Inbound};
use tokio::io::duplex;

use super::*;
use crate::app::serve::tests::{app_answering, notices, snapshot_value, Harness};
use crate::local::AccessMode;
use crate::remote::link::Hello;

mod again;
mod gate;
mod names;

const SERVER: &str = "https://chat.example.com";

/// The session, and the bridge at the other end.
struct Chat {
    harness: Harness,
    events: mpsc::UnboundedReceiver<RemoteEvent>,
    bridge: Connection,
    inbound: mpsc::UnboundedReceiver<Inbound>,
    /// What the engine was asked, and the mode that it is in.
    engine: Arc<Mutex<Vec<(String, Value)>>>,
    /// Whether another window went on with the session; `None`: the engine cannot say.
    changed: Arc<Mutex<Option<bool>>>,
    /// The user's folder: a test never writes into the real one.
    _home: tempfile::TempDir,
}

type Waiting = tokio::sync::oneshot::Receiver<Result<Value, coda_proto::ResponseError>>;

/// What the engine answers to `session/getState`.
pub(super) fn snapshot(mode: &str) -> Value {
    let mut state = snapshot_value(0, 0, 100);
    state["config"]["next"]["permissionMode"] = json!(mode);
    state
}

/// Coda looks whether the next try may be, until it is there or ends. Of a session with its own events.
pub(super) async fn tries(app: &mut App) {
    app.remote_step().await;
    while app.remote.active.is_none() && app.remote.comes_back.is_some() {
        let event = tokio::time::timeout(WAIT, app.remote.rx.as_mut().unwrap().recv()).await.expect("in time").unwrap();
        app.on_remote_event(event);
        app.remote_step().await;
    }
}

/// A name that the engine cannot save.
const UNSAVED: &str = "Unsaved";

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
    chat_on(json!({ "protocolVersion": 1, "features": ["title", "sender", "gate", "delivery"] }), mode, steer).await
}

/// The same with a bridge that greets with `greeting`.
async fn chat_on(greeting: Value, mode: &str, steer: Value) -> Chat {
    let engine = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&engine);
    let engine_mode = Mutex::new(mode.to_owned());
    let changed = Arc::new(Mutex::new(Some(false)));
    let is_changed = Arc::clone(&changed);
    let mut harness = app_answering(AccessMode::TrustedLocal, move |method, params| {
        seen.lock().unwrap().push((method.to_owned(), params.clone()));
        if method == "session/setName" && params["name"] == UNSAVED {
            return Err((-32603, "the disk is full".to_owned()));
        }
        Ok(match method {
            "session/getHistory" => history(),
            "session/checkSaved" => match *is_changed.lock().unwrap() {
                Some(changed) => json!({ "changedElsewhere": changed }),
                None => return Err((-32603, "the session file cannot be read".to_owned())),
            },
            // Each accepted text has its own number.
            "session/steer" if steer["messageId"].is_string() => {
                let seen = seen.lock().unwrap();
                let count = seen.iter().filter(|(asked, _)| asked == "session/steer").count();
                json!({ "ok": true, "messageId": format!("m{count}") })
            }
            "session/steer" => steer.clone(),
            // Those of other agents; the model has read the ones that say so.
            "session/recallSteering" => {
                let seen = seen.lock().unwrap();
                let steers = seen.iter().filter(|(asked, _)| asked == "session/steer").enumerate();
                let unread = steers.filter(|(_, (_, params))| !params["sender"].is_null() && params["text"] != "read");
                let messages = unread.map(|(at, (_, params))| json!({ "id": format!("m{}", at + 1), "text": params["text"] }));
                json!({ "messages": messages.collect::<Vec<_>>() })
            }
            "session/getState" => snapshot(&engine_mode.lock().unwrap()),
            "session/setPermissionMode" => {
                *engine_mode.lock().unwrap() = params["mode"].as_str().unwrap().to_owned();
                json!({ "ok": true })
            }
            _ => json!({ "ok": true }),
        })
    });
    let home = tempfile::tempdir().unwrap();
    harness.app.paths = crate::config::Paths::new(home.path().join("shop")).with_user_root(home.path());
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
    harness.app.remote_begins(link, link_events, SERVER.into(), true);
    let (bridge, inbound, _tasks) = connect(their_input, their_output);
    let mut chat = Chat { harness, events, bridge, inbound, engine, changed, _home: home };
    let Inbound::Request { responder, .. } = chat.told().await else { panic!("no hello") };
    responder.respond(greeting);
    chat
}

/// The same, and the chat has the history.
async fn live(mode: &str) -> Chat {
    live_with(mode, accepted()).await
}

async fn live_with(mode: &str, steer: Value) -> Chat {
    caught_up(chat_with(mode, steer).await).await
}

async fn caught_up(mut chat: Chat) -> Chat {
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

    /// Nothing more about tools is on its way to the engine.
    async fn silent_engine(&self) {
        let before = self.engine_was_asked("mcp/attach").len();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(self.engine_was_asked("mcp/attach").len(), before);
    }

    fn event(&mut self, seq: i64, text: &str) {
        let params = json!({ "delta": text, "seq": seq, "engineInstanceId": "e1" });
        self.harness.app.remote_passes("event/assistantText", Some(&params));
    }

    async fn ends_the_turn(&mut self) {
        self.harness.app.turn = None;
        self.harness.app.apply(UiEvent::TurnFinished { interrupted: false, error: None });
        self.harness.app.remote_step().await;
    }

    fn task(&mut self, event: &str, id: &str) {
        let params = json!({ "taskId": id, "engineInstanceId": "e1" });
        self.harness.app.remote_passes(event, Some(&params));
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
    let read = coda_proto::Event::SteeringDelivered { message_ids: vec!["m1".into()] };
    chat.harness.app.apply(UiEvent::Engine(read));
    chat.ends_the_turn().await;
    assert_eq!(answered.await.unwrap().unwrap()["ok"], true);
    chat.turn_the_loop(1).await;
    chat.expect("event/turnComplete").await;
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
    chat.ends_the_turn().await;
    chat.harness.app.remote_step().await;
    chat.harness.settle_wire().await;
    let prompts = chat.engine_was_asked("session/prompt");
    assert_eq!(prompts.last().unwrap()["text"], "two");
    chat.ends_the_turn().await;
    assert_eq!(answered.await.unwrap().unwrap()["ok"], true);
}

#[tokio::test]
async fn an_event_is_in_the_history_or_comes_after_it_and_never_both() {
    let mut chat = chat_with("default", Value::Null).await;
    chat.event(8, "long ago");
    let asked = chat.asks("session/getHistory", json!({ "afterId": null, "limit": 10 }));
    chat.turn_the_loop(1).await;
    // The history that is being read has everything up to 10.
    chat.event(9, "in the history");
    chat.event(10, "in the history too");
    chat.event(11, "new");
    chat.turn_the_loop(1).await;
    assert_eq!(asked.await.unwrap().unwrap()["entries"].as_array().unwrap().len(), 2);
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
    chat.ends_the_turn().await;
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

fn accepted() -> Value {
    json!({ "ok": true, "messageId": "m1" })
}

#[tokio::test]
async fn an_answer_does_not_wait_for_a_prompt_that_waits_for_the_turn() {
    let mut chat = live_with("default", json!({ "ok": false, "rejectedReason": "noActiveTurn" })).await;
    chat.harness.app.submit_text("one".into(), 0).await;
    chat.expect("attach/prompt").await;
    let _waits = chat.writes("p1", "remote", "two");
    chat.turn_the_loop(1).await;
    chat.is_asked("r1");
    let request = chat.harness.next_inbound().await;
    chat.harness.app.on_inbound(request);
    chat.harness.app.remote_step().await;
    let (_, card) = chat.card().await;
    card.respond(json!({ "allow": true }));
    // The answer, and the wake-up for the prompt.
    chat.turn_the_loop(2).await;
    assert!(chat.harness.app.state.prompt.is_none());
    assert_eq!(chat.engine_was_asked("session/steer").len(), 2, "tried again");
}

#[tokio::test]
async fn nothing_starts_between_the_engines_ready_and_the_turns_outcome() {
    let mut chat = live("acceptEdits").await;
    chat.harness.app.submit_text("one".into(), 0).await;
    chat.harness.app.apply(UiEvent::CoreLifecycle(coda_proto::state::EngineLifecycle::Ready));
    assert!(!chat.harness.app.state.is_busy());
    let _answer = chat.writes("p1", "agent", "two");
    chat.turn_the_loop(1).await;
    assert_eq!(chat.engine_was_asked("session/prompt").len(), 1);
    chat.harness.app.turn = None;
    chat.harness.app.remote.outcome_is_due = true;
    chat.harness.app.remote_step().await;
    assert_eq!(chat.engine_was_asked("session/prompt").len(), 1);
    chat.ends_the_turn().await;
    chat.harness.settle_wire().await;
    assert_eq!(chat.engine_was_asked("session/prompt").len(), 2);
}

#[tokio::test]
async fn everything_is_asked_for_until_the_tasks_of_the_other_agent_ended() {
    let mut chat = live("acceptEdits").await;
    let modes = |chat: &Chat| chat.engine_was_asked("session/setPermissionMode").len();
    chat.task("event/taskStarted", "mine");
    let _answer = chat.writes("p1", "agent", "look");
    chat.turn_the_loop(1).await;
    chat.task("event/taskStarted", "theirs");
    chat.ends_the_turn().await;
    assert_eq!(modes(&chat), 1);
    chat.task("event/taskCompleted", "theirs");
    chat.harness.app.remote_step().await;
    assert_eq!(modes(&chat), 1, "the engine may still read the report");
    let quiet = &mut chat.harness.app.remote.visit.as_mut().unwrap().quiet_since;
    *quiet = Instant::now().checked_sub(REPORT_WAIT);
    chat.harness.app.remote_step().await;
    assert_eq!(modes(&chat), 2);
}

#[tokio::test]
async fn the_users_own_choice_of_a_mode_counts_at_once() {
    let mut chat = live("acceptEdits").await;
    let _answer = chat.writes("p1", "agent", "look");
    chat.turn_the_loop(1).await;
    chat.harness.app.apply_permission_mode("default").await;
    chat.ends_the_turn().await;
    let modes = chat.engine_was_asked("session/setPermissionMode");
    assert_eq!(modes.last().unwrap()["mode"], "default", "not set back to acceptEdits");

    // The terminal did not hear of this change yet.
    let mut chat = live("default").await;
    let params = Some(json!({ "mode": "bypassPermissions" }));
    chat.harness.app.connection.request("session/setPermissionMode", params).await.unwrap();
    let answer = chat.writes("p1", "agent", "run this");
    chat.turn_the_loop(1).await;
    assert!(answer.await.unwrap().is_err());
    assert!(chat.engine_was_asked("session/prompt").is_empty());
}

#[tokio::test]
async fn a_cleared_goal_counts_until_its_turn_ends() {
    let mut chat = live("default").await;
    chat.harness.app.remote_goal(true);
    chat.harness.app.submit_text("go".into(), 0).await;
    chat.harness.app.remote_goal(false);
    assert!(chat.harness.app.remote.approvals_are_off());
    chat.ends_the_turn().await;
    assert!(!chat.harness.app.remote.approvals_are_off());
}

#[tokio::test]
async fn a_turn_that_the_engine_started_also_answers_and_counts() {
    let mut chat = live_with("default", accepted()).await;
    chat.harness.app.apply(UiEvent::CoreLifecycle(coda_proto::state::EngineLifecycle::Busy));
    let answer = chat.writes("p1", "remote", "and this");
    chat.turn_the_loop(1).await;
    chat.expect("attach/prompt").await;
    chat.harness.app.apply(UiEvent::CoreLifecycle(coda_proto::state::EngineLifecycle::Ready));
    chat.harness.app.remote_step().await;
    assert_eq!(answer.await.unwrap().unwrap()["ok"], true);
    chat.turn_the_loop(1).await;
    chat.expect("attach/entry").await;
}

#[tokio::test]
async fn stop_also_stops_what_was_written_before_it() {
    let mut chat = live_with("default", json!({ "ok": false, "rejectedReason": "turnEnding" })).await;
    chat.harness.app.submit_text("one".into(), 0).await;
    let first = chat.writes("p1", "remote", "two");
    chat.turn_the_loop(1).await;
    let stop = chat.asks("session/interrupt", json!({}));
    chat.turn_the_loop(1).await;
    assert_eq!(first.await.unwrap().unwrap()["interrupted"], true);
    assert_eq!(stop.await.unwrap().unwrap()["ok"], true);
    chat.ends_the_turn().await;
    chat.harness.settle_wire().await;
    assert_eq!(chat.engine_was_asked("session/prompt").len(), 1);
}

#[tokio::test]
async fn the_chat_gets_what_a_snapshot_makes_the_terminal_skip_and_hears_of_a_hole() {
    let mut chat = live("default").await;
    // The terminal's fence stands at 0, so it takes none of these.
    for seq in [11, 12, 14] {
        let params = json!({ "delta": format!("t{seq}"), "seq": seq, "engineInstanceId": "e1" });
        chat.harness.app.on_inbound(Inbound::Notification { method: "event/assistantText".into(), params: Some(params) });
    }
    assert_eq!(chat.expect("event/assistantText").await["delta"], "t11");
    assert_eq!(chat.expect("event/assistantText").await["delta"], "t12");
    assert!(chat.expect("attach/note").await["text"].as_str().unwrap().starts_with("Something got lost"));
    assert_eq!(chat.expect("event/assistantText").await["delta"], "t14");
}

#[test]
fn each_new_entry_of_the_history_stands_for_one_prompt() {
    let mut recent = vec!["continue".to_owned()];
    assert!(!holds_prompt(&mut recent, "other"));
    assert!(holds_prompt(&mut recent, "continue\n"));
    assert!(!holds_prompt(&mut recent, "continue"));
}

#[tokio::test]
async fn the_chat_hears_once_when_the_model_did_not_read_its_text() {
    let mut chat = live("default").await;
    chat.harness.app.submit_text("one".into(), 0).await;
    let _answer = chat.writes("p1", "remote", "and two");
    chat.turn_the_loop(1).await;
    chat.expect("attach/prompt").await;
    chat.expect("attach/prompt").await;
    chat.ends_the_turn().await;
    chat.expect("event/turnComplete").await;
    assert!(chat.expect("attach/note").await["text"].as_str().unwrap().ends_with("still want it:\nand two"));
    chat.turn_the_loop(1).await;
    chat.expect("attach/entry").await;
    chat.harness.app.remote.was_busy = true;
    chat.harness.app.remote_step().await;
    chat.turn_the_loop(1).await;
    chat.expect("attach/entry").await;
}

#[tokio::test]
async fn a_task_that_ended_within_the_turn_also_waits_for_its_report() {
    let mut chat = live("acceptEdits").await;
    let _answer = chat.writes("p1", "agent", "look");
    chat.turn_the_loop(1).await;
    chat.task("event/taskStarted", "theirs");
    chat.task("event/taskCompleted", "theirs");
    chat.ends_the_turn().await;
    assert_eq!(chat.engine_was_asked("session/setPermissionMode").len(), 1);
}

#[tokio::test]
async fn an_approval_of_a_background_task_does_not_hold_the_next_prompt() {
    use coda_proto::state::EngineLifecycle::Ready;
    for is_answered in [true, false] {
        let mut chat = live_with("default", json!({ "ok": false, "rejectedReason": "noActiveTurn" })).await;
        chat.harness.app.apply(UiEvent::CoreLifecycle(Ready));
        chat.is_asked("r1");
        let request = chat.harness.next_inbound().await;
        chat.harness.app.on_inbound(request);
        if is_answered {
            chat.harness.app.answer_open_prompt(true, None).await;
            assert!(!chat.harness.app.state.is_busy());
        }
        let _answer = chat.writes("p1", "remote", "next");
        chat.turn_the_loop(1).await;
        chat.harness.settle_wire().await;
        assert_eq!(chat.engine_was_asked("session/prompt").len(), 1, "{is_answered}");
    }
}

#[tokio::test]
async fn an_engine_replaced_on_the_same_connection_ends_the_turn() {
    let mut chat = live("default").await;
    chat.harness.app.submit_text("one".into(), 0).await;
    let params = json!({ "seq": 1, "engineInstanceId": "e2", "delta": "x" });
    let event = Inbound::Notification { method: "event/assistantText".into(), params: Some(params) };
    chat.harness.app.on_inbound(event);
    assert!(chat.harness.app.session_rests());
}

fn offered() -> Value {
    json!({ "name": "push", "command": "bridge", "args": ["tools-mcp"], "env": { "TOKEN": "t1" } })
}

/// What the engine gets: Coda says that it is the bridge, whatever the bridge says.
fn given() -> Value {
    json!({ "server": offered(), "isBridge": true })
}

/// Waits until the engine was asked `count` times to take or drop the tools.
async fn attachments(chat: &Chat, count: usize) -> Vec<Value> {
    let asked = || chat.engine_was_asked("mcp/attach");
    let enough = async {
        while asked().len() < count {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let _ = tokio::time::timeout(WAIT, enough).await;
    asked()
}

#[tokio::test]
async fn the_running_engine_gets_the_tools_as_soon_as_the_bridge_has_them() {
    let mut chat = live("default").await;
    // Also while a turn runs: nothing is restarted.
    chat.harness.app.submit_text("work".into(), 0).await;
    chat.bridge.notify("attach/tools", Some(offered())).unwrap();
    chat.turn_the_loop(1).await;
    assert_eq!(attachments(&chat, 1).await, [given()]);
    assert!(chat.harness.app.restart.is_none());

    chat.harness.app.cmd_remote_control("off").await;
    assert_eq!(attachments(&chat, 2).await[1], json!({}));
}

#[tokio::test]
async fn with_the_tools_turned_off_the_engine_never_gets_them() {
    let mut chat = live("default").await;
    chat.harness.app.remote.active.as_mut().unwrap().takes_tools = false;
    chat.bridge.notify("attach/tools", Some(offered())).unwrap();
    chat.turn_the_loop(1).await;
    chat.harness.app.apply(UiEvent::EngineAdopted);
    chat.silent_engine().await;
    assert!(chat.engine_was_asked("mcp/attach").is_empty());
}

#[tokio::test]
async fn the_engine_hears_who_wrote_a_text_of_another_agent() {
    let bob = json!({ "handle": "bob", "isSession": true });
    for sender in [bob, Value::Null] {
        let told = |text: &str| {
            // Also when the bridge does not say who it was: an allow rule is for the person's own texts.
            let nobody = json!({ "handle": "", "isSession": false });
            json!({ "text": text, "sender": if sender.is_null() { &nobody } else { &sender } })
        };
        let mut chat = live("default").await;
        let params = json!({ "promptId": "p1", "origin": "agent", "text": "look", "sender": sender });
        let _first = chat.asks("session/prompt", params);
        chat.turn_the_loop(1).await;
        chat.harness.settle_wire().await;
        assert_eq!(chat.engine_was_asked("session/prompt"), [told("look")]);
        // The turn runs, so this one goes into it.
        let params = json!({ "promptId": "p2", "origin": "agent", "text": "and here", "sender": sender });
        let _second = chat.asks("session/prompt", params);
        chat.turn_the_loop(1).await;
        assert_eq!(chat.engine_was_asked("session/steer"), [told("and here")]);
    }
}

#[tokio::test]
async fn another_engine_of_the_session_gets_the_tools_too() {
    let mut chat = live("default").await;
    chat.harness.app.apply(UiEvent::EngineAdopted);
    chat.bridge.notify("attach/tools", Some(offered())).unwrap();
    chat.turn_the_loop(1).await;
    chat.harness.app.apply(UiEvent::EngineAdopted);
    let asked = attachments(&chat, 2).await;
    assert_eq!(asked, [given(), given()]);
}

#[tokio::test]
async fn tools_that_the_engine_refuses_are_told_once_and_the_chat_goes_on() {
    let mut chat = live("default").await;
    let refused = json!({ "ok": false, "tools": [], "error": "it did not start" });
    chat.harness.app.remote_has_tools(Ok(serde_json::from_value(refused).unwrap()));
    let told = notices(&chat.harness.app);
    assert!(told.last().unwrap().contains("cannot see your other sessions. it did not start"), "{told:?}");
    assert!(chat.harness.app.remote_status().is_some());
    let taken = json!({ "ok": true, "tools": ["mcp__push_list_sessions"] });
    chat.harness.app.remote_has_tools(Ok(serde_json::from_value(taken).unwrap()));
    assert_eq!(notices(&chat.harness.app), told);
}

#[tokio::test]
async fn a_disconnected_computer_and_another_session_leave_no_tools_behind() {
    let mut chat = live("default").await;
    chat.bridge.notify("attach/tools", Some(offered())).unwrap();
    chat.turn_the_loop(1).await;
    drop(chat.harness.app.remote_stops());
    assert_eq!(attachments(&chat, 2).await, [given(), json!({})]);

    // The engine of another session never gets them.
    let mut chat = live("default").await;
    chat.bridge.notify("attach/tools", Some(offered())).unwrap();
    chat.turn_the_loop(1).await;
    chat.harness.app.state.session_id = Some("another".into());
    chat.harness.app.apply(UiEvent::EngineAdopted);
    chat.harness.app.remote_step().await;
    assert_eq!(attachments(&chat, 2).await, [given(), json!({})]);
    chat.silent_engine().await;
}

/// The engine is asked for one change after the other, in the order in which they were decided.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_tools_come_and_go_in_order() {
    let mut chat = live("default").await;
    chat.bridge.notify("attach/tools", Some(offered())).unwrap();
    chat.turn_the_loop(1).await;
    for _ in 0..20 {
        chat.harness.app.remote_changes_tools(0, None);
        chat.harness.app.remote_gives_tools();
    }
    let asked = attachments(&chat, 41).await;
    assert_eq!(asked.len(), 41);
    for (index, asked) in asked.iter().enumerate() {
        assert_eq!(asked.get("server").is_some(), index % 2 == 0, "{index}");
    }
}
