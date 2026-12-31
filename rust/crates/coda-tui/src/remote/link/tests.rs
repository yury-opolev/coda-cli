use std::time::Duration;

use tokio::io::{duplex, DuplexStream};

use super::*;

/// The bridge at the other end.
struct Bridge {
    connection: Connection,
    inbound: mpsc::UnboundedReceiver<Inbound>,
}

const PERMISSION: &str = "request/permission";
const QUESTION: &str = "request/question";

type Events = mpsc::UnboundedReceiver<LinkEvent>;

fn hello() -> Hello {
    Hello {
        reference: "0123456789abcdef".into(),
        folder: "/work/shop".into(),
        title: "Fix the cart".into(),
        permission_mode: "default".into(),
        has_goal: false,
        images: true,
    }
}

fn pipes() -> ((DuplexStream, DuplexStream), (DuplexStream, DuplexStream)) {
    let (our_input, their_output) = duplex(1 << 16);
    let (our_output, their_input) = duplex(1 << 16);
    ((our_input, our_output), (their_input, their_output))
}

impl Bridge {
    async fn next(&mut self) -> Inbound {
        let next = tokio::time::timeout(Duration::from_secs(5), self.inbound.recv()).await;
        next.expect("in time").expect("a message")
    }

    async fn request(&mut self, wanted: &str) -> (Value, Responder) {
        match self.next().await {
            Inbound::Request { method, params, responder } if method == wanted => {
                (params.unwrap_or_default(), responder)
            }
            other => panic!("not {wanted}: {other:?}"),
        }
    }

    async fn notification(&mut self, wanted: &str) -> Value {
        match self.next().await {
            Inbound::Notification { method, params } if method == wanted => params.unwrap_or_default(),
            other => panic!("not {wanted}: {other:?}"),
        }
    }
}

async fn linked() -> (Link, Events, Bridge) {
    let ((input, output), (their_input, their_output)) = pipes();
    let (link, events) = Link::over(input, output, &hello());
    let (connection, inbound, _tasks) = connect(their_input, their_output);
    let mut bridge = Bridge { connection, inbound };
    let (greeting, responder) = bridge.request("attach/hello").await;
    assert_eq!(greeting["protocolVersion"], 1);
    assert_eq!(greeting["sessionRef"], "0123456789abcdef");
    assert_eq!(greeting["permissionMode"], "default");
    assert_eq!(greeting["gatesSessions"], true);
    responder.respond(json!({ "protocolVersion": 1 }));
    (link, events, bridge)
}

async fn next(events: &mut Events) -> LinkEvent {
    let next = tokio::time::timeout(Duration::from_secs(5), events.recv()).await;
    next.expect("in time").expect("an event")
}

async fn nothing(events: &mut Events) {
    let next = tokio::time::timeout(Duration::from_millis(200), events.recv()).await;
    assert!(next.is_err(), "{next:?}");
}

fn prompt(id: &str, origin: &str) -> Option<Value> {
    Some(json!({ "text": "go on", "promptId": id, "origin": origin }))
}

#[tokio::test]
async fn only_the_listed_methods_are_allowed() {
    let (_link, mut events, bridge) = linked().await;
    for method in [
        "session/setPermissionMode", "session/setGoal", "session/setModel", "session/rewind", "session/fork", "session/setName",
        "session/resolveRequest", "config/set", "shutdown", "initialize", "mcp/auth", "plugins/install",
    ] {
        let refused = bridge.connection.request(method, Some(json!({}))).await.unwrap_err();
        assert!(refused.to_string().contains("method not allowed"), "{method}: {refused}");
    }
    nothing(&mut events).await;
}

#[tokio::test]
async fn a_prompt_is_taken_once_and_answered_at_the_end_of_its_turn() {
    let (_link, mut events, bridge) = linked().await;
    let first = bridge.connection.send_request(method::PROMPT, prompt("p-1", "remote")).unwrap();
    let LinkEvent::Prompt(taken) = next(&mut events).await else { panic!() };
    assert_eq!((taken.id.as_str(), taken.text.as_str()), ("p-1", "go on"));
    assert_eq!((taken.origin, taken.is_steer), (Origin::Remote, false));
    let again = bridge.connection.request(method::PROMPT, prompt("p-1", "remote")).await;
    assert_eq!(again.unwrap()["duplicate"], true);
    taken.responder.respond(json!({ "ok": true }));
    assert_eq!(first.await.unwrap().unwrap()["ok"], true);

    // The chat cannot say that the terminal wrote something.
    for bad in [prompt("p-2", "terminal"), Some(json!({ "text": "no id", "origin": "remote" }))] {
        assert!(bridge.connection.request(method::PROMPT, bad).await.is_err());
    }
    nothing(&mut events).await;
    let _steer = bridge.connection.send_request(method::STEER, prompt("p-3", "agent")).unwrap();
    let LinkEvent::Prompt(steer) = next(&mut events).await else { panic!() };
    assert_eq!((steer.origin, steer.is_steer), (Origin::Agent, true));
}

#[tokio::test]
async fn a_sender_is_read_when_it_is_there_and_never_loses_the_text() {
    let (_link, mut events, bridge) = linked().await;
    let bob = PromptSender { handle: "bob".into(), is_session: true, ..PromptSender::default() };
    let read = [
        (json!({ "handle": "bob", "isSession": true }), Some(bob)),
        (
            json!({ "handle": "bob", "title": "Shop", "isSession": true, "approvalsOff": true }),
            Some(PromptSender { handle: "bob".into(), title: "Shop".into(), is_session: true, approvals_off: true }),
        ),
        // What the bridge does not know is `null`.
        (
            json!({ "handle": "bob", "title": null, "isSession": true, "approvalsOff": null }),
            Some(PromptSender { handle: "bob".into(), is_session: true, ..PromptSender::default() }),
        ),
        (Value::Null, None),
        (json!("bob"), None),
        (json!({ "handle": 7, "isSession": true }), None),
    ];
    for (index, (sender, wanted)) in read.into_iter().enumerate() {
        let params = json!({ "text": "go on", "promptId": index.to_string(), "origin": "agent", "sender": sender });
        let _answer = bridge.connection.send_request(method::PROMPT, Some(params)).unwrap();
        let LinkEvent::Prompt(taken) = next(&mut events).await else { panic!() };
        assert_eq!((taken.text.as_str(), taken.sender), ("go on", wanted), "{sender}");
    }
}

#[tokio::test]
async fn the_first_answer_counts_and_a_late_one_changes_nothing() {
    let (link, mut events, mut bridge) = linked().await;
    link.ask("k-1", PERMISSION, json!({ "toolName": "shell" }));
    let (asked, responder) = bridge.request(PERMISSION).await;
    assert_eq!(asked["toolName"], "shell");
    responder.respond(json!({ "allow": true }));
    let LinkEvent::Answer { key, answer } = next(&mut events).await else { panic!() };
    assert_eq!((key.as_str(), &answer), ("k-1", &json!({ "allow": true })));

    link.ask("k-2", PERMISSION, json!({}));
    let (_, late) = bridge.request(PERMISSION).await;
    link.resolved("k-2");
    let told = bridge.notification("attach/requestResolved").await;
    assert_eq!(told["id"], serde_json::to_value(late.id()).unwrap());
    late.respond(json!({ "allow": true }));
    nothing(&mut events).await;
    // Closing it again says nothing.
    link.resolved("k-2");
    link.note("last");
    assert_eq!(bridge.notification("attach/note").await["text"], "last");
}

#[tokio::test]
async fn a_lost_bridge_answers_nothing_and_its_end_is_told() {
    let (link, mut events, mut bridge) = linked().await;
    link.ask("k-1", QUESTION, json!({}));
    let (_, open) = bridge.request(QUESTION).await;
    open.discard();
    bridge.connection.close();
    drop(bridge);
    let LinkEvent::Ended { code } = next(&mut events).await else { panic!("answered") };
    assert_eq!(code, None);
    nothing(&mut events).await;
    // The terminal goes on: nothing here panics or blocks.
    link.prompt(Origin::Terminal, "x");
    link.ask("k-2", PERMISSION, json!({}));
    nothing(&mut events).await;
}

#[tokio::test]
async fn the_states_and_the_reason_of_the_end_are_passed_on() {
    let (_link, mut events, bridge) = linked().await;
    let told = |state: &str, code: Option<&str>| {
        let params = json!({ "state": state, "code": code });
        bridge.connection.notify("attach/state", Some(params)).unwrap();
    };
    told("online", None);
    told("offline", Some("server_away"));
    told("failed", Some("session_in_use"));
    let LinkEvent::State { state: State::Online, code: None } = next(&mut events).await else { panic!() };
    let LinkEvent::State { state: State::Offline, code } = next(&mut events).await else { panic!() };
    assert_eq!(code.as_deref(), Some("server_away"));
    // The bridge still holds its pipe open.
    let LinkEvent::Ended { code } = next(&mut events).await else { panic!() };
    assert_eq!(code.as_deref(), Some("session_in_use"));
}

#[tokio::test]
async fn a_bridge_without_attach_or_with_another_protocol_is_too_old() {
    for refuses in [true, false] {
        let ((input, output), (their_input, their_output)) = pipes();
        let (_link, mut events) = Link::over(input, output, &hello());
        let (connection, inbound, _tasks) = connect(their_input, their_output);
        let mut bridge = Bridge { connection, inbound };
        let (_, responder) = bridge.request("attach/hello").await;
        if refuses {
            responder.fail(-32010, "protocol_not_supported");
        } else {
            responder.discard();
            bridge.connection.close();
        }
        let LinkEvent::Ended { code } = next(&mut events).await else { panic!() };
        assert_eq!(code.as_deref(), Some("too_old"));
    }
}

#[tokio::test]
async fn dropping_the_link_ends_the_bridge() {
    let (link, _events, mut bridge) = linked().await;
    link.note("bye");
    drop(link);
    assert_eq!(bridge.notification("attach/note").await["text"], "bye");
    let end = tokio::time::timeout(Duration::from_secs(5), bridge.inbound.recv()).await;
    assert!(end.expect("the pipe closed").is_none());
}

/// Against the real program: set CODA_TEST_PUSH_BRIDGE to its path. It leaves a log in the
/// bridge's folder, below `computers`.
#[ignore = "starts the real push-agent-bridge, which writes a log into its own folder"]
#[tokio::test]
async fn the_real_bridge_speaks_the_same_protocol() {
    let bridge = std::env::var_os("CODA_TEST_PUSH_BRIDGE").expect("CODA_TEST_PUSH_BRIDGE names the bridge");
    // Nobody connected this computer to that server.
    let server = "https://coda-test.invalid";
    let (_link, mut events) = Link::start(Path::new(&bridge), server, &hello()).unwrap();
    let LinkEvent::State { state: State::Connecting, .. } = next(&mut events).await else { panic!() };
    let end = tokio::time::timeout(Duration::from_secs(20), events.recv()).await;
    let LinkEvent::Ended { code } = end.unwrap().unwrap() else { panic!() };
    assert_eq!(code.as_deref(), Some("not_connected"));
}
