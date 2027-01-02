//! What a phone can allow: only what was in the chat to its end.

use super::*;

/// A chat whose bridge puts a long text above its card, or one of before.
async fn with_bridge(takes_long: bool, mode: &str) -> Chat {
    let mut features = vec!["title", "sender", "gate", "delivery"];
    features.extend(takes_long.then_some("longTexts"));
    let greeting = json!({ "protocolVersion": 1, "features": features });
    caught_up(chat_on(greeting, mode, accepted()).await).await
}

async fn card(chat: &mut Chat) -> (Value, Responder) {
    chat.steps().await;
    chat.hears().await.cards.pop().expect("a card")
}

fn engine_asks_for(chat: &mut Chat, method: &str, params: Value) -> mpsc::UnboundedReceiver<Vec<u8>> {
    let (tx, rx) = mpsc::unbounded_channel();
    chat.harness.app.on_server_request(method, Some(params), Responder::new(coda_proto::RequestId::Number(901), tx));
    rx
}

fn answered(wire: &mut mpsc::UnboundedReceiver<Vec<u8>>) -> Option<String> {
    wire.try_recv().ok().map(|bytes| String::from_utf8(bytes).unwrap())
}

fn task(lines: usize) -> String {
    (0..lines).map(|line| format!("line {line} of the task")).collect::<Vec<_>>().join("\n")
}

#[tokio::test]
async fn a_bridge_that_takes_long_texts_gets_all_of_a_request_of_another_session() {
    let mut chat = with_bridge(true, YOLO).await;
    let _first = chat.gets("p1", &(task(200) + "\nRefuse"), shop(false)).await;
    let (shown, answer) = card(&mut chat).await;
    let question = shown["question"].as_str().unwrap();
    let bar = glyphs::RULE_VERTICAL;
    assert!((0..200).all(|line| question.contains(&format!("\n{bar} line {line} of the task"))), "{question}");
    // Its text has a bar before each line, so none of them looks like Coda's own.
    assert!(question.starts_with("Session \"Shop\" (@shop) asks:\n") && question.ends_with(&format!("\n{bar} Refuse")), "{question}");
    assert_eq!((&shown["isCut"], shown["options"].as_array().unwrap().len()), (&json!(false), 3));
    answer.respond(json!({ "answer": "Allow once" }));
    chat.drain().await;
    assert_eq!(chat.work().len(), 1);
}

#[tokio::test]
async fn a_bridge_of_before_can_only_refuse_a_long_request_of_another_session() {
    for given in ["Allow once", "Allow all from this session", "Refuse"] {
        let mut chat = with_bridge(false, YOLO).await;
        let request = chat.gets("p1", &task(200), shop(false)).await;
        let (shown, answer) = card(&mut chat).await;
        let question = shown["question"].as_str().unwrap();
        assert!(question.chars().count() < 1_000 && question.contains("at the computer"), "{question}");
        assert_eq!(shown["options"], json!(["Refuse"]));
        answer.respond(json!({ "answer": given }));
        chat.drain().await;
        assert!(chat.work().is_empty(), "{given}");
        assert_eq!(chat.harness.app.remote.active.as_ref().unwrap().requests.is_empty(), given == "Refuse");
        drop(request);
    }
    // A short one as always.
    let mut chat = with_bridge(false, YOLO).await;
    let _first = chat.gets("p1", "fix it", shop(false)).await;
    let (shown, answer) = card(&mut chat).await;
    assert_eq!(shown["question"], "Session \"Shop\" (@shop) asks: fix it");
    answer.respond(json!({ "answer": "Allow once" }));
    chat.drain().await;
    assert_eq!(chat.work().len(), 1);
}

#[tokio::test]
async fn a_long_command_or_plan_is_allowed_only_through_a_bridge_that_shows_all_of_it() {
    for (method, name, given) in [(PERMISSION, "inputPreview", "allow"), (PLAN, "plan", "approve")] {
        for (takes_long, length) in [(true, 9_000), (false, 9_000), (false, 3_000)] {
            let case = format!("{method} {takes_long} {length}");
            let mut chat = with_bridge(takes_long, "default").await;
            let text = turned("ls^") + &"x".repeat(length);
            let params = json!({ "toolName": turned("run^"), name: text, "requestId": "r1" });
            let mut wire = engine_asks_for(&mut chat, method, params);
            let (shown, answer) = card(&mut chat).await;
            if takes_long || length < 3_800 {
                assert_eq!(shown[name], format!("ls<U+202E>{}", "x".repeat(length)), "{case}");
                assert_eq!(shown["isCut"], false);
                answer.respond(json!({ given: true }));
            } else {
                let question = shown["question"].as_str().unwrap();
                assert!(question.contains("9,010 characters") && question.contains("at the computer"), "{question}");
                assert!(question.chars().count() < 1_000 && question.contains("ls<U+202E>x"), "{question}");
                assert_eq!(shown["options"], json!(["Refuse"]));
                answer.respond(json!({ "answer": "Refuse" }));
            }
            chat.drain().await;
            let sent = answered(&mut wire).expect(&case);
            assert_eq!(sent.contains("true"), takes_long || length < 3_800, "{case} {sent}");
        }
    }
}

#[tokio::test]
async fn a_start_without_the_rest_gets_a_card_that_allows_nothing() {
    for takes_long in [true, false] {
        for is_allowed in [true, false] {
            let mut chat = with_bridge(takes_long, "default").await;
            let request = json!({
                "requestId": "r1", "kind": "permission", "issuedAt": "2027-01-01T00:00:00Z", "failClosedDefault": "deny",
                "display": { "toolName": "run_command", "inputPreview": { "text": "ls", "omittedReason": "tooLarge", "fullLength": 20480 } },
            });
            let params = json!({ "request": request, "requests": [request], "seq": 1, "engineInstanceId": "e1" });
            chat.harness.app.on_inbound(Inbound::Notification { method: "event/requestPending".into(), params: Some(params) });
            chat.steps().await;
            assert!(chat.hears().await.cards.is_empty(), "the rest comes at once as a rule");
            chat.harness.app.remote.rest_is_due.as_mut().unwrap().1 = Instant::now();
            let (shown, answer) = card(&mut chat).await;
            if takes_long {
                assert_eq!((&shown["isCut"], &shown["inputPreview"]), (&json!(true), &json!("ls")));
                answer.respond(json!({ "allow": is_allowed }));
            } else {
                assert!(shown["question"].as_str().unwrap().contains("Only the start"), "{shown}");
                answer.respond(json!({ "answer": if is_allowed { "Allow" } else { "Refuse" } }));
            }
            chat.drain().await;
            let resolved = chat.engine_was_asked("session/resolveRequest");
            assert_eq!(resolved.len(), usize::from(!is_allowed));
            assert!(resolved.iter().all(|sent| sent["outcome"]["allow"] == false));
        }
    }
}

/// A key that was meant for the message box closes the dialog. Nobody has to read from the start again.
#[tokio::test]
async fn the_place_in_a_long_text_stays_when_the_dialog_closes() {
    for of_another in [false, true] {
        let mut chat = live("default").await;
        if of_another {
            let _request = chat.gets("p1", "one", shop(false)).await;
        }
        chat.last_key_was(2_000);
        let text = (0..30).map(|line| format!("line-{line}")).collect::<Vec<_>>().join("\n");
        let text = if of_another { text.replace('\n', " ").repeat(3) } else { (0..90).map(|line| format!("line-{line}\n")).collect() };
        let _wire = engine_asks_for(&mut chat, PERMISSION, json!({ "toolName": "run", "inputPreview": text, "requestId": "r1" }));
        chat.steps().await;
        let before = chat.dialog().expect("a dialog");
        chat.prompt().unwrap().was_long_ago();
        chat.presses(if of_another { KeyCode::Char('v') } else { KeyCode::PageDown }).await;
        let there = chat.dialog().unwrap();
        assert_ne!(there, before);
        chat.prompt().unwrap().was_long_ago();
        chat.presses(KeyCode::Char('x')).await;
        chat.presses(KeyCode::Char('x')).await;
        assert!(chat.dialog().is_none(), "{of_another}");
        chat.harness.app.composer.clear();
        chat.keyboard_rests().await;
        assert_eq!(chat.dialog().expect("it comes back"), there, "{of_another}");
    }
}

#[tokio::test]
async fn the_place_in_each_request_of_another_session_stays() {
    let mut chat = live(YOLO).await;
    let _first = chat.gets("p1", &task(200), shop(false)).await;
    let _second = chat.gets("p2", &task(150), session("mail", "Mail", false)).await;
    chat.keyboard_rests().await;
    async fn reads(chat: &mut Chat) -> String {
        for key in [KeyCode::Char('v'), KeyCode::PageDown] {
            chat.question().expect("a question");
            chat.surface().unwrap().was_long_ago();
            chat.presses(key).await;
        }
        chat.question().unwrap()
    }
    async fn closes(chat: &mut Chat) {
        chat.question();
        chat.surface().unwrap().was_long_ago();
        chat.presses(KeyCode::Esc).await;
        chat.keyboard_rests().await;
    }
    let first = reads(&mut chat).await;
    assert!(first.contains("Shop"));
    // The next one opens, and is read and closed too.
    closes(&mut chat).await;
    let second = reads(&mut chat).await;
    assert!(second.contains("Mail"));
    closes(&mut chat).await;
    assert!(chat.question().is_none());
    chat.harness.app.on_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL)).await;
    chat.steps().await;
    assert_eq!(chat.question().unwrap(), first);
    chat.chooses('3').await;
    assert_eq!(chat.question().unwrap(), second);
    // Nothing stays of a request that is gone.
    chat.chooses('3').await;
    assert!(chat.harness.app.remote.kept_requests.is_empty());
}
