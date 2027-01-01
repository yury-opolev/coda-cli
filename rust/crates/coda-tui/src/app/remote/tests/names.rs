//! The name of the session, here and in push-messenger.

use super::*;
use crate::app::serve::tests::warnings;

const RENAME_THERE: &str = "The chat keeps its name. Rename it in push-messenger.";

fn features() -> Value {
    json!({ "protocolVersion": 1, "features": ["title", "sender", "gate", "delivery"] })
}

/// A bridge of before.
fn old() -> Value {
    json!({ "protocolVersion": 1, "features": ["sender", "gate", "delivery"] })
}

/// A session that is not connected.
async fn session() -> Chat {
    let mut chat = chat_on(features(), "default", accepted()).await;
    chat.harness.app.cmd_remote_control("off").await;
    chat.settles().await;
    chat
}

impl Chat {
    /// Takes what comes, until nothing more does.
    async fn settles(&mut self) {
        while let Ok(Some(event)) = tokio::time::timeout(Duration::from_millis(100), self.events.recv()).await {
            self.harness.app.on_remote_event(event);
            self.harness.app.remote_step().await;
        }
    }

    /// Connects the session as it is now. The answer is the title of the greeting.
    async fn connects(&mut self, greeting: Value) -> String {
        let hello = self.harness.app.remote_hello("0123456789abcdef".into());
        let (our_input, their_output) = duplex(1 << 16);
        let (our_output, their_input) = duplex(1 << 16);
        let (link, events) = Link::over(our_input, our_output, &hello);
        self.harness.app.remote_begins(link, events, SERVER.into(), true);
        (self.bridge, self.inbound, _) = connect(their_input, their_output);
        let Inbound::Request { params, responder, .. } = self.told().await else { panic!("no hello") };
        responder.respond(greeting);
        params.unwrap()["title"].as_str().unwrap().to_owned()
    }

    /// The bridge is online and asks what the chat missed. `after`: a chat that was there.
    async fn catches_up(&mut self, after: Option<&str>) {
        self.bridge.notify("attach/state", Some(json!({ "state": "online" }))).unwrap();
        let _asked = self.asks("session/getHistory", json!({ "afterId": after, "limit": 10 }));
        self.settles().await;
    }

    async fn is_in(&mut self, state: &str) {
        self.bridge.notify("attach/state", Some(json!({ "state": state }))).unwrap();
        self.settles().await;
    }

    /// The names that the bridge got since the last look.
    async fn titles(&mut self) -> Vec<String> {
        self.settles().await;
        let mut titles = Vec::new();
        while let Ok(Some(message)) = tokio::time::timeout(Duration::from_millis(100), self.inbound.recv()).await {
            match message {
                Inbound::Notification { method, params: Some(params) } if method == "attach/title" => {
                    titles.push(params["title"].as_str().unwrap().to_owned());
                }
                _ => {}
            }
        }
        titles
    }

    async fn control(&mut self, args: &str) {
        self.harness.app.cmd_remote_control(args).await;
    }

    async fn rename(&mut self, args: &str) {
        self.harness.app.cmd_remote_rename(args).await;
    }

    fn name(&self) -> Option<&str> {
        self.harness.app.state.session_name()
    }

    fn last(&self) -> String {
        notices(&self.harness.app).last().cloned().unwrap_or_default()
    }

    /// What a resumed session has from its file.
    fn is_named(&mut self, name: &str) {
        self.harness.app.state.named = Some(("s1".into(), name.into()));
    }
}

#[tokio::test]
async fn a_new_chat_gets_the_name_from_the_greeting_and_without_one_the_first_prompt() {
    let mut chat = session().await;
    chat.harness.app.apply_cli_name("  Release   notes ").await;
    assert_eq!(chat.engine_was_asked("session/setName"), [json!({ "sessionId": "s1", "name": "Release notes" })]);
    assert!(chat.harness.app.remote_status().is_none(), "a name connects nothing");
    chat.harness.app.apply(UiEvent::Submitted { text: "Fix the cart".into() });
    assert_eq!(chat.connects(features()).await, "Release notes");
    chat.catches_up(None).await;
    assert!(chat.titles().await.is_empty());

    let mut chat = session().await;
    chat.harness.app.apply(UiEvent::Submitted { text: "Fix the cart".into() });
    assert_eq!(chat.connects(features()).await, "shop: Fix the cart");
}

#[tokio::test]
async fn a_name_for_a_chat_that_was_there_is_sent_once_and_never_again() {
    let mut chat = session().await;
    chat.is_named("X");
    chat.harness.app.apply_cli_name("Y").await;
    assert_eq!(chat.connects(features()).await, "Y");
    chat.catches_up(Some("1-abc")).await;
    assert_eq!(chat.titles().await, ["Y"]);
    chat.catches_up(Some("1-abc")).await;
    chat.control("off").await;
    assert_eq!(chat.connects(features()).await, "Y");
    chat.catches_up(Some("1-abc")).await;
    assert!(chat.titles().await.is_empty(), "the person may have renamed it there");
}

#[tokio::test]
async fn a_name_from_the_file_is_never_sent_to_a_chat_that_was_there() {
    let mut chat = session().await;
    chat.is_named("X");
    assert_eq!(chat.connects(features()).await, "X");
    chat.catches_up(Some("1-abc")).await;
    assert!(chat.titles().await.is_empty());
}

#[tokio::test]
async fn a_chat_of_this_run_was_there_also_without_an_entry() {
    let mut chat = session().await;
    chat.connects(features()).await;
    chat.catches_up(None).await;
    chat.control("off").await;
    chat.harness.app.apply_cli_name("Y").await;
    chat.connects(features()).await;
    chat.catches_up(None).await;
    assert_eq!(chat.titles().await, ["Y"]);
}

#[tokio::test]
async fn after_a_clean_each_chat_is_new() {
    let mut chat = session().await;
    chat.connects(features()).await;
    chat.catches_up(None).await;
    chat.control("off").await;
    chat.harness.app.remote_was_cleaned();
    chat.harness.app.apply_cli_name("Y").await;
    chat.connects(features()).await;
    chat.catches_up(None).await;
    assert!(chat.titles().await.is_empty());
}

#[tokio::test]
async fn renaming_counts_at_once_and_once_and_while_the_bridge_is_offline_it_waits() {
    let mut chat = session().await;
    chat.connects(features()).await;
    chat.catches_up(None).await;
    chat.rename("\"New  name\"").await;
    assert_eq!(chat.titles().await, ["New name"]);
    chat.rename(" Fix the \"big\" cart --now ").await;
    assert_eq!(chat.titles().await, ["Fix the \"big\" cart --now"]);
    let asked = chat.engine_was_asked("session/setName");
    assert_eq!(asked.last().unwrap()["name"], "Fix the \"big\" cart --now");
    chat.control("").await;
    assert!(chat.last().contains("\nName: Fix the \"big\" cart --now\n"), "{}", chat.last());

    // An offline bridge would forget the name when it ends.
    chat.is_in("offline").await;
    for name in ["One", "Two"] {
        chat.rename(name).await;
        assert!(chat.titles().await.is_empty());
    }
    chat.is_in("online").await;
    assert_eq!(chat.titles().await, ["Two"], "only the last one");
    chat.is_in("offline").await;
    chat.is_in("online").await;
    assert!(chat.titles().await.is_empty());

    // The same with the next bridge.
    chat.is_in("offline").await;
    chat.rename("Three").await;
    assert!(chat.titles().await.is_empty());
    chat.control("off").await;
    assert_eq!(chat.connects(features()).await, "Three");
    assert!(chat.titles().await.is_empty());
    chat.catches_up(Some("1-abc")).await;
    assert_eq!(chat.titles().await, ["Three"]);
    chat.control("off").await;
    chat.connects(features()).await;
    chat.catches_up(Some("1-abc")).await;
    assert!(chat.titles().await.is_empty());
}

#[tokio::test]
async fn a_name_waits_until_the_chat_has_the_history() {
    let mut chat = session().await;
    chat.connects(features()).await;
    chat.is_in("online").await;
    chat.rename("Y").await;
    assert!(chat.titles().await.is_empty());
    chat.catches_up(Some("1-abc")).await;
    assert_eq!(chat.titles().await, ["Y"]);
}

#[tokio::test]
async fn a_new_chat_has_the_name_that_an_earlier_bridge_did_not_get() {
    for greeting in [features(), old()] {
        let mut chat = session().await;
        chat.connects(features()).await;
        chat.rename("Y").await;
        // It was never online, so there is no chat yet.
        chat.control("off").await;
        assert_eq!(chat.connects(greeting).await, "Y");
        chat.catches_up(None).await;
        assert!(chat.titles().await.is_empty());
        assert!(!notices(&chat.harness.app).contains(&RENAME_THERE.to_owned()));
    }
}

#[tokio::test]
async fn a_name_that_the_engine_could_not_save_changes_nothing() {
    let mut chat = session().await;
    chat.is_named("Shop");
    chat.connects(features()).await;
    chat.catches_up(Some("1-abc")).await;
    chat.rename(UNSAVED).await;
    assert_eq!(chat.last(), "The new name was not saved, so nothing was changed: the disk is full");
    assert_eq!(chat.name(), Some("Shop"));
    assert!(chat.titles().await.is_empty());
}

#[tokio::test]
async fn a_name_that_no_bridge_got_goes_to_the_next_one() {
    let mut chat = session().await;
    chat.harness.app.apply_cli_name("Y").await;
    chat.connects(features()).await;
    chat.settles().await;
    // It ends before it said whether the chat was there.
    chat.control("off").await;
    chat.connects(features()).await;
    chat.catches_up(Some("1-abc")).await;
    assert_eq!(chat.titles().await, ["Y"]);
}

#[tokio::test]
async fn a_bridge_of_before_cannot_rename_a_chat() {
    let mut chat = session().await;
    chat.harness.app.apply_cli_name("Y").await;
    assert_eq!(chat.connects(old()).await, "Y");
    chat.catches_up(Some("1-abc")).await;
    assert!(chat.titles().await.is_empty());
    assert_eq!(chat.last(), RENAME_THERE);
    chat.rename("Z").await;
    assert!(chat.titles().await.is_empty());
    assert_eq!((chat.last().as_str(), chat.name()), (RENAME_THERE, Some("Z")));

    // A new chat has the name from the greeting: there is nothing to say.
    let mut chat = session().await;
    chat.harness.app.apply_cli_name("Y").await;
    chat.connects(json!({ "protocolVersion": 1 })).await;
    chat.catches_up(None).await;
    assert!(!notices(&chat.harness.app).contains(&RENAME_THERE.to_owned()));
}

#[tokio::test]
async fn a_wrong_name_is_refused_with_one_line_and_the_session_goes_on() {
    let long = "x".repeat(61);
    // They change the direction, and show nothing.
    let [turned, hidden] = [0x202e, 0x200b].map(|code| format!("a{}b", char::from_u32(code).unwrap()));
    for bad in ["", "  ", &long, "a\nb", &turned, &hidden] {
        let mut chat = session().await;
        chat.is_named("Shop");
        chat.harness.app.apply_cli_name(bad).await;
        chat.control(&format!("--name \"{bad}\"")).await;
        assert!(chat.harness.app.remote_status().is_none(), "{bad:?}");
        chat.connects(features()).await;
        chat.catches_up(Some("1-abc")).await;
        chat.rename(&format!("\"{bad}\"")).await;
        let warned = warnings(&chat.harness.app);
        assert_eq!(warned.len(), 3, "{bad:?} {warned:?}");
        assert!(warned.iter().all(|line| line.starts_with("A session name ") && line.lines().count() == 1));
        assert_eq!(chat.name(), Some("Shop"));
        assert!(chat.titles().await.is_empty() && chat.engine_was_asked("session/setName").is_empty());
    }
    let mut chat = live("default").await;
    for bad in ["", "\"Shop", "\"Shop\" two"] {
        chat.rename(bad).await;
        assert_eq!(chat.last(), "Usage: /remote-rename \"New name\"", "{bad}");
    }
}

#[tokio::test]
async fn each_command_says_where_the_other_one_is() {
    let mut chat = session().await;
    chat.rename("Shop").await;
    assert_eq!(chat.last(), "This session is not connected. Run /remote-control --name \"New name\".");
    assert_eq!(chat.name(), None);

    let mut chat = live("default").await;
    chat.control("--name Shop --session-requests refuse").await;
    assert_eq!(chat.last(), "This session is connected already. Nothing was changed. Run /remote-rename \"New name\".");
    assert_eq!(chat.name(), None);
    assert!(chat.engine_was_asked("session/setName").is_empty() && chat.titles().await.is_empty());
    chat.control("").await;
    assert!(chat.last().contains("Session requests: automatic"));
}

#[tokio::test]
async fn an_engine_that_takes_no_name_leaves_all_as_it_is() {
    let mut chat = live("default").await;
    chat.is_named("Shop");
    chat.harness.app.engine_connected = false;
    chat.rename("Two").await;
    assert_eq!(chat.name(), Some("Shop"));
    assert!(chat.titles().await.is_empty());
}

#[tokio::test]
async fn another_session_and_a_fork_have_no_name() {
    let mut chat = session().await;
    chat.harness.app.apply_cli_name("Y").await;
    assert_eq!(chat.name(), Some("Y"));
    chat.harness.app.state.session_id = Some("fork".into());
    assert_eq!(chat.name(), None);
    assert_eq!(chat.connects(features()).await, "shop");
    chat.catches_up(Some("1-abc")).await;
    assert!(chat.titles().await.is_empty());
}
