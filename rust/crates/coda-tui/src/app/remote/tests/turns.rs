//! When the chat hears that a turn begins and ends, and what a stop from the chat answers.

use coda_proto::state::{EngineLifecycle, StateSnapshot};

use super::*;

const ACTIVITY: &str = "event/activity";
const ENDED: &str = "event/turnEnded";

impl Chat {
    fn engine_tells(&mut self, method: &str, seq: i64, mut params: Value) {
        params["seq"] = json!(seq);
        params["engineInstanceId"] = json!("e1");
        self.harness.app.remote_passes(method, Some(&params));
    }

    fn turn_works(&mut self, seq: i64, turn: &str, phase: &str) {
        self.engine_tells(ACTIVITY, seq, json!({ "turnId": turn, "phase": phase }));
    }

    fn turn_is_over(&mut self, seq: i64, turn: &str) {
        self.engine_tells(ENDED, seq, json!({ "turnId": turn, "interrupted": false }));
    }

    fn lifecycle(&mut self, now: EngineLifecycle) {
        self.harness.app.apply(UiEvent::CoreLifecycle(now));
    }

    /// The next message, which must be the end that Coda made for `turn`.
    async fn hears_a_made_end(&mut self, turn: &str, interrupted: bool) {
        assert_eq!(self.expect(ENDED).await, json!({ "turnId": turn, "interrupted": interrupted }));
    }

    async fn stops(&mut self) -> Value {
        let stop = self.asks("session/interrupt", json!({}));
        self.turn_the_loop(1).await;
        self.harness.settle_wire().await;
        stop.await.unwrap().unwrap()
    }

    /// The engine's state at `cursor`: `turn` runs.
    fn snapshot_at(&mut self, cursor: i64, turn: Option<&str>) {
        let mut state = snapshot("default");
        state["cursor"] = json!(cursor);
        state["turn"] = turn.map_or(Value::Null, |turn| {
            json!({ "turnId": turn, "startedAt": "2027-01-01T00:00:00Z", "phase": "reasoning",
                "phaseSince": "2027-01-01T00:00:00Z", "batches": [], "liveEntries": [], "liveTruncated": false,
                "liveOmittedBytes": 0, "activeConfig": state["config"]["next"] })
        });
        let snapshot: StateSnapshot = serde_json::from_value(state).expect("a snapshot");
        self.harness.app.apply(UiEvent::Snapshot(Box::new(snapshot)));
    }
}

#[tokio::test]
async fn the_chat_hears_each_turn_in_the_engines_order_and_its_end_once() {
    let mut chat = live("default").await;
    chat.turn_works(11, "t1", "preparing");
    chat.event(12, "Done.");
    chat.turn_works(13, "t1", "compacting");
    chat.engine_tells("event/turnComplete", 14, json!({ "interrupted": false }));
    chat.turn_is_over(15, "t1");
    // Nothing of a turn that ended.
    chat.turn_is_over(16, "t1");
    chat.turn_works(17, "t1", "responding");
    chat.turn_works(18, "t2", "maintenance");

    let first = chat.expect(ACTIVITY).await;
    assert_eq!((&first["turnId"], &first["phase"], &first["seq"]), (&json!("t1"), &json!("preparing"), &json!(11)));
    chat.expect("event/assistantText").await;
    assert_eq!(chat.expect(ACTIVITY).await["phase"], "compacting");
    chat.expect("event/turnComplete").await;
    assert_eq!(chat.expect(ENDED).await["seq"], 15);
    assert_eq!(chat.expect(ACTIVITY).await["turnId"], "t2");
    chat.silent().await;
}

#[tokio::test]
async fn a_prompt_without_a_turn_is_an_empty_turn() {
    for origin in ["terminal", "remote", "agent"] {
        let mut chat = live("default").await;
        chat.lifecycle(EngineLifecycle::Ready);
        let answer = if origin == "terminal" {
            chat.harness.app.submit_text("work".into(), 0).await;
            None
        } else {
            let answer = chat.writes("p1", origin, "work");
            chat.turn_the_loop(1).await;
            Some(answer)
        };
        assert_eq!(chat.expect("attach/prompt").await["origin"], origin);
        chat.harness.app.turn = None;
        chat.harness.app.apply(UiEvent::TurnFinished { interrupted: false, error: Some("no provider".into()) });
        let began = chat.expect(ACTIVITY).await;
        let turn = began["turnId"].as_str().unwrap().to_owned();
        assert_eq!(began, json!({ "turnId": turn, "phase": "preparing" }), "{origin}");
        assert!(uuid::Uuid::parse_str(&turn).is_ok());
        chat.hears_a_made_end(&turn, false).await;
        if let Some(answer) = answer {
            let answer = answer.await.unwrap().unwrap();
            assert_eq!((&answer["ok"], &answer["error"]), (&json!(false), &json!("no provider")));
        }
        chat.silent().await;
    }
}

#[tokio::test]
async fn a_prompt_with_a_turn_gets_no_empty_one() {
    let mut chat = live("default").await;
    chat.lifecycle(EngineLifecycle::Ready);
    chat.harness.app.submit_text("work".into(), 0).await;
    chat.expect("attach/prompt").await;
    chat.turn_works(11, "t1", "preparing");
    chat.turn_is_over(12, "t1");
    // The engine began one of its own before the answer to the prompt came.
    chat.turn_works(13, "t2", "preparing");
    chat.harness.app.turn = None;
    chat.harness.app.apply(UiEvent::TurnFinished { interrupted: false, error: Some("no provider".into()) });
    assert_eq!(chat.expect(ACTIVITY).await["turnId"], "t1");
    assert_eq!(chat.expect(ENDED).await["turnId"], "t1");
    assert_eq!(chat.expect(ACTIVITY).await["turnId"], "t2");
    chat.silent().await;
}

#[tokio::test]
async fn a_turn_ends_with_its_engine() {
    for (how, is_stopped) in [("replaced", false), ("replaced", true), ("lost", false), ("lost", true)] {
        let mut chat = live("default").await;
        chat.turn_works(11, "t1", "preparing");
        chat.lifecycle(EngineLifecycle::Busy);
        chat.expect(ACTIVITY).await;
        if is_stopped {
            chat.harness.app.interrupt();
        }
        if how == "lost" {
            chat.harness.app.set_engine_connected(false);
            chat.hears_a_made_end("t1", is_stopped).await;
        } else {
            let params = json!({ "seq": 1, "engineInstanceId": "e2", "turnId": "n1", "phase": "preparing" });
            chat.harness.app.on_inbound(Inbound::Notification { method: ACTIVITY.into(), params: Some(params) });
            chat.hears_a_made_end("t1", is_stopped).await;
            assert_eq!(chat.expect(ACTIVITY).await["turnId"], "n1", "the turn of the new engine goes on");
        }
        chat.silent().await;
    }
}

#[tokio::test]
async fn the_end_of_a_lost_turn_is_told_also_while_the_history_is_read() {
    let mut chat = live("default").await;
    chat.turn_works(11, "t1", "preparing");
    chat.expect(ACTIVITY).await;
    let _asked = chat.asks("session/getHistory", json!({ "afterId": null, "limit": 10 }));
    chat.turn_the_loop(1).await;
    let params = json!({ "seq": 11, "engineInstanceId": "e2", "turnId": "n1", "phase": "preparing" });
    chat.harness.app.on_inbound(Inbound::Notification { method: ACTIVITY.into(), params: Some(params) });
    // The bridge asks again, and gets the history of the new engine.
    let _asked = chat.asks("session/getHistory", json!({ "afterId": null, "limit": 10 }));
    while !matches!(chat.harness.app.remote.active.as_ref().unwrap().phase, Phase::Live { .. }) {
        chat.turn_the_loop(1).await;
    }
    chat.hears_a_made_end("t1", false).await;
    assert_eq!(chat.expect(ACTIVITY).await["turnId"], "n1");
}

#[tokio::test]
async fn a_stop_from_the_chat_does_not_wait_behind_what_the_person_typed() {
    let mut chat = live("default").await;
    chat.turn_works(11, "t1", "preparing");
    chat.lifecycle(EngineLifecycle::Busy);
    let typed = crate::app::settle::Deferred::Submit { text: "next".into(), pastes: 0, engine: None };
    chat.harness.app.deferred.push_back(typed);
    assert_eq!(chat.stops().await["stopped"], true);
    assert_eq!(chat.engine_was_asked("session/interrupt"), [json!({ "turnId": "t1" })]);
    assert_eq!(chat.harness.app.deferred.len(), 1);
}

#[tokio::test]
async fn the_answer_of_a_prompt_comes_after_the_end_of_its_lost_turn() {
    let mut chat = live("default").await;
    chat.lifecycle(EngineLifecycle::Ready);
    let _answer = chat.writes("p1", "remote", "work");
    chat.turn_the_loop(1).await;
    chat.turn_works(11, "t1", "preparing");
    chat.expect("attach/prompt").await;
    chat.expect(ACTIVITY).await;
    chat.harness.app.turn = None;
    chat.harness.app.on_turn_finished(crate::app::TurnOutcome { result: Err(coda_client::ClientError::ConnectionClosed) });
    chat.hears_a_made_end("t1", false).await;
    chat.silent().await;
}

#[tokio::test]
async fn a_snapshot_tells_of_turns_whose_events_got_lost() {
    let mut chat = live("default").await;
    chat.turn_works(11, "t1", "preparing");
    chat.expect(ACTIVITY).await;
    // It was made before the turn began.
    chat.snapshot_at(10, None);
    chat.silent().await;
    chat.snapshot_at(12, None);
    chat.hears_a_made_end("t1", false).await;
    // The real end comes late.
    chat.turn_is_over(12, "t1");
    chat.snapshot_at(12, Some("t2"));
    let began = chat.expect(ACTIVITY).await;
    assert_eq!((&began["turnId"], &began["seq"]), (&json!("t2"), &Value::Null));
    chat.turn_is_over(13, "t2");
    assert_eq!(chat.expect(ENDED).await["turnId"], "t2");
    chat.snapshot_at(12, Some("t2"));
    chat.silent().await;
}

#[tokio::test]
async fn a_chat_that_connects_in_a_turn_hears_its_first_activity_first() {
    let mut chat = chat_with("default", Value::Null).await;
    chat.turn_works(7, "t1", "preparing");
    chat.turn_works(8, "t1", "compacting");
    let _asked = chat.asks("session/getHistory", json!({ "afterId": null, "limit": 10 }));
    chat.turn_the_loop(1).await;
    chat.event(9, "in the history");
    chat.event(10, "in the history too");
    chat.event(11, "new");
    chat.turn_the_loop(1).await;
    assert_eq!(chat.expect(ACTIVITY).await, json!({ "turnId": "t1", "phase": "preparing" }));
    assert_eq!(chat.expect("event/assistantText").await["delta"], "new");
    chat.turn_is_over(12, "t1");
    assert_eq!(chat.expect(ENDED).await["turnId"], "t1");

    // The turn ended, and the next one began, while the history was read.
    let mut chat = chat_with("default", Value::Null).await;
    chat.turn_works(6, "t1", "preparing");
    let _asked = chat.asks("session/getHistory", json!({ "afterId": null, "limit": 10 }));
    chat.turn_the_loop(1).await;
    chat.turn_is_over(7, "t1");
    chat.turn_works(8, "t2", "preparing");
    chat.turn_works(9, "t2", "reasoning");
    chat.turn_the_loop(1).await;
    assert_eq!(chat.expect(ACTIVITY).await, json!({ "turnId": "t2", "phase": "preparing" }));

    // No turn runs.
    let mut chat = chat_with("default", Value::Null).await;
    chat.turn_works(6, "t1", "preparing");
    chat.turn_is_over(7, "t1");
    (8..11).for_each(|seq| chat.event(seq, "in the history"));
    let _asked = chat.asks("session/getHistory", json!({ "afterId": null, "limit": 10 }));
    chat.turn_the_loop(2).await;
    chat.event(11, "new");
    chat.expect("event/assistantText").await;
}

#[tokio::test]
async fn a_chat_that_comes_back_hears_the_end_that_is_in_the_history_already() {
    for is_over in [true, false] {
        let mut chat = live("default").await;
        // This engine is not at its tenth event yet.
        chat.harness.app.remote.active.as_mut().unwrap().phase = Phase::Live { cursor: -1 };
        chat.turn_works(8, "t1", "preparing");
        chat.expect(ACTIVITY).await;
        let _asked = chat.asks("session/getHistory", json!({ "afterId": null, "limit": 10 }));
        chat.turn_the_loop(1).await;
        if is_over {
            chat.turn_is_over(9, "t1");
        }
        while !matches!(chat.harness.app.remote.active.as_ref().unwrap().phase, Phase::Live { .. }) {
            chat.turn_the_loop(1).await;
        }
        let mut told = Vec::new();
        while let Ok(Some(next)) = tokio::time::timeout(Duration::from_millis(100), chat.inbound.recv()).await {
            match next {
                Inbound::Notification { method, params } if method.starts_with("event/") => {
                    told.push((method, params.unwrap()["turnId"].clone()));
                }
                _ => {}
            }
        }
        let wanted = if is_over { ENDED } else { ACTIVITY };
        assert_eq!(told, [(wanted.to_owned(), json!("t1"))]);
    }
}

#[tokio::test]
async fn a_stop_says_whether_there_was_something_to_stop() {
    let nothing = json!({ "ok": true, "stopped": false });
    let something = json!({ "ok": true, "stopped": true });
    let mut chat = live("default").await;
    chat.lifecycle(EngineLifecycle::Ready);
    assert_eq!(chat.stops().await, nothing);
    // A question of a task in the background is no turn.
    chat.is_asked("r1");
    let request = chat.harness.next_inbound().await;
    chat.harness.app.on_inbound(request);
    assert!(chat.harness.app.state.prompt.is_some() && !chat.harness.app.state.is_busy());
    assert_eq!(chat.stops().await, nothing);
    chat.harness.app.answer_open_prompt(false, None).await;
    assert!(chat.engine_was_asked("session/interrupt").is_empty(), "it would stop the next turn");

    // The prompt is on its way: the stop waits for its turn, and never gets another one.
    chat.harness.app.submit_text("one".into(), 0).await;
    assert_eq!(chat.stops().await, something);
    assert!(chat.engine_was_asked("session/interrupt").is_empty());
    chat.turn_works(11, "t1", "preparing");
    chat.lifecycle(EngineLifecycle::Busy);
    chat.harness.settle_wire().await;
    assert_eq!(chat.engine_was_asked("session/interrupt"), [json!({ "turnId": "t1" })]);

    // It ended, and its answer is not here yet.
    chat.turn_is_over(12, "t1");
    assert_eq!(chat.stops().await, nothing);
    chat.ends_the_turn().await;
    chat.lifecycle(EngineLifecycle::Ready);

    // A turn of the engine's own, before the engine answered the last stop.
    chat.turn_works(13, "t2", "preparing");
    chat.lifecycle(EngineLifecycle::Busy);
    assert_eq!(chat.stops().await, something);
    assert_eq!(chat.stops().await, something);
    assert_eq!(chat.engine_was_asked("session/interrupt")[1..], [json!({ "turnId": "t2" })]);
}

#[tokio::test]
async fn a_stop_of_a_prompt_that_gets_no_turn_stops_no_later_one() {
    let mut chat = live("default").await;
    chat.lifecycle(EngineLifecycle::Ready);
    chat.harness.app.submit_text("one".into(), 0).await;
    chat.stops().await;
    chat.harness.app.turn = None;
    chat.harness.app.apply(UiEvent::TurnFinished { interrupted: false, error: Some("no provider".into()) });
    chat.turn_works(11, "t1", "preparing");
    chat.harness.settle_wire().await;
    assert!(chat.engine_was_asked("session/interrupt").is_empty());
    assert!(!chat.harness.app.state.interrupting);
}

#[tokio::test]
async fn a_stop_drops_a_text_that_waits() {
    let mut chat = live("default").await;
    chat.harness.app.set_engine_connected(false);
    let text = chat.writes("p1", "remote", "deploy it");
    chat.turn_the_loop(1).await;
    assert_eq!(chat.stops().await, json!({ "ok": true, "stopped": true }));
    assert_eq!(text.await.unwrap().unwrap()["interrupted"], true);
    assert_eq!(chat.stops().await["stopped"], false);
}