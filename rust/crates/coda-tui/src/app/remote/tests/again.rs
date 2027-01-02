//! A session that was connected connects again when it is resumed, and no other one does.

use coda_boot::SessionIntent;

use super::*;
use crate::app::serve::tests::{app_pump, warnings};
use crate::remote::kept;

const AGAIN: &str = "Connected to push-messenger again. Session requests: automatic. Run /remote-control off to disconnect.";
const OFF: &str = "Approvals are off in this session. Whoever controls your push-messenger account can run commands on \
                   this computer.";
const NOT_AGAIN: &str = "This session did not connect to push-messenger again.";

/// As an answer: the engine refuses.
const REFUSED: &str = "refused";

/// Coda as it starts with the session `s1`, and its events.
struct Start {
    harness: Harness,
    _dir: tempfile::TempDir,
}

impl Start {
    fn of(mode: &'static str, remote: Value) -> Self {
        Self::on(move |method| match method {
            "session/getState" => Some(snapshot(mode)),
            _ => Some(json!({ "ok": true })),
        }, remote)
    }

    /// `remote`: what the user's settings have besides the server and a program that is there.
    fn on(answer: impl Fn(&str) -> Option<Value> + Send + 'static, remote: Value) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths::new(dir.path().join("shop")).with_user_root(dir.path().join("user"));
        std::fs::create_dir_all(&paths.user_root).unwrap();
        std::fs::create_dir_all(paths.project_root.join(".coda")).unwrap();
        let mut settings = json!({ "server": SERVER, "bridgePath": std::env::current_exe().unwrap() });
        settings.as_object_mut().unwrap().extend(remote.as_object().unwrap().clone());
        std::fs::write(paths.settings(), json!({ "remote": settings }).to_string()).unwrap();
        let mut harness = app_pump(AccessMode::TrustedLocal, move |method, _| {
            answer(method).map(|answer| if answer == REFUSED { Err((-32603, REFUSED.to_owned())) } else { Ok(answer) })
        });
        harness.app.paths = paths;
        Self { harness, _dir: dir }
    }

    fn was_connected(self) -> Self {
        keeps(&self.harness.app, "s1");
        self
    }

    /// Coda starts, and looks until it knows whether the session connects.
    async fn starts(&mut self, intent: &SessionIntent) {
        self.harness.app.remote.is_resumed = resumes(intent);
        self.harness.app.remote_connects_by_itself().await;
        self.looks().await;
    }

    async fn looks(&mut self) {
        let app = &mut self.harness.app;
        while app.remote.active.is_none() && app.remote.comes_back.is_some() {
            let event = tokio::time::timeout(WAIT, events(app).recv()).await.expect("in time").unwrap();
            app.on_remote_event(event);
            app.remote_step().await;
        }
    }

    fn is_connecting(&self) -> bool {
        self.harness.app.remote_status().is_some()
    }

    fn lines(&self) -> Vec<String> {
        notices(&self.harness.app)
    }
}

fn keeps(app: &App, session: &str) {
    let change = Change::Keep { server: SERVER.into(), session: session.into() };
    kept::change(&app.paths, &change).unwrap();
}

fn is_kept(app: &App, session: &str) -> bool {
    kept::holds(&app.paths, SERVER, session)
}

fn resumed() -> SessionIntent {
    SessionIntent::Resume("s1".into())
}

fn events(app: &mut App) -> &mut mpsc::UnboundedReceiver<RemoteEvent> {
    app.remote.rx.as_mut().unwrap()
}

/// The server let the session in, and Coda looks whether it may stay.
async fn is_online(app: &mut App) {
    app.on_link_event(LinkEvent::State { state: State::Online, code: None });
    app.remote_step().await;
    while app.remote.active.as_ref().is_some_and(|active| active.is_unsure) {
        let event = tokio::time::timeout(WAIT, events(app).recv()).await.expect("in time").unwrap();
        // The program in the place of the bridge ends at once. That is of no interest here.
        if !matches!(event.what, Happened::Link(_)) {
            app.on_remote_event(event);
            app.remote_step().await;
        }
    }
    saved(app).await;
}

/// All changes of the list before this are written.
async fn saved(app: &mut App) {
    let nothing = Change::DropServer { server: "https://nobody.example.com".into(), session: None };
    let _ = app.remote_forgets(nothing).await;
}

async fn ends(app: &mut App, code: Option<&str>) {
    app.on_link_event(LinkEvent::Ended { code: code.map(str::to_owned) });
    app.remote_step().await;
    saved(app).await;
}

#[tokio::test]
async fn a_session_that_was_connected_connects_when_it_is_resumed() {
    for mode in ["default", "bypassPermissions"] {
        for (intent, connects) in [
            (SessionIntent::Latest, true),
            (resumed(), true),
            (SessionIntent::New, false),
            (SessionIntent::Fork(Some("s1".into())), false),
            (SessionIntent::Fork(None), false),
        ] {
            let mut start = Start::of(mode, json!({})).was_connected();
            start.starts(&intent).await;
            assert_eq!(start.is_connecting(), connects, "{mode} {intent:?}");
            assert!(start.lines().is_empty(), "{:?}", start.lines());
            // One that was never connected.
            let mut start = Start::of(mode, json!({}));
            start.starts(&intent).await;
            assert!(!start.is_connecting() && start.lines().is_empty(), "{mode} {intent:?}");
        }
    }
}

#[tokio::test]
async fn auto_connect_keeps_its_meaning() {
    for (mode, was_connected, connects) in [
        ("default", false, true), ("default", true, true), ("bypassPermissions", false, false), ("bypassPermissions", true, true),
    ] {
        let mut start = Start::of(mode, json!({ "autoConnect": true }));
        if was_connected {
            start = start.was_connected();
        }
        start.starts(&resumed()).await;
        assert_eq!(start.is_connecting(), connects, "{mode} {was_connected}");
        let is_told = start.lines().iter().any(|line| line.contains("did not connect by itself"));
        assert_eq!(is_told, !connects, "{mode} {was_connected}");
    }
}

#[tokio::test]
async fn one_line_says_that_it_is_connected_again() {
    for (mode, has_goal) in [("default", false), ("bypassPermissions", false), ("default", true)] {
        let mut start = Start::of(mode, json!({})).was_connected();
        start.starts(&resumed()).await;
        let app = &mut start.harness.app;
        app.remote.has_goal = has_goal;
        is_online(app).await;
        let is_off = has_goal || mode != "default";
        let line = if is_off { format!("{AGAIN} {OFF}") } else { AGAIN.to_owned() };
        assert_eq!(notices(app), [line]);
        assert_eq!(warnings(app).len(), usize::from(is_off));
        // A connection that comes and goes tells nothing more.
        app.on_link_event(LinkEvent::State { state: State::Offline, code: None });
        is_online(app).await;
        assert_eq!(notices(app).len(), 1);
    }
}

#[tokio::test]
async fn the_value_for_requests_is_not_remembered() {
    let mut start = Start::of("default", json!({}));
    let app = &mut start.harness.app;
    app.cmd_remote_control("--session-requests yolo").await;
    is_online(app).await;
    let again = Start::of("default", json!({}));
    std::fs::copy(app.paths.user_root.join("remote-sessions.json"), again.harness.app.paths.user_root.join("remote-sessions.json")).unwrap();
    let paths = app.paths.clone();
    let mut again = again;
    again.harness.app.paths = paths;
    again.starts(&resumed()).await;
    is_online(&mut again.harness.app).await;
    assert_eq!(again.lines(), [AGAIN]);
}

#[tokio::test]
async fn a_session_is_remembered_once_it_is_online_and_until_it_is_ended_on_purpose() {
    for (code, stays) in [
        (None, true),
        (Some("session_in_use"), true),
        (Some("not_connected"), true),
        (Some("computer_expired"), true),
        (Some("owner_sign_in_needed"), true),
        (Some("failed"), true),
        (Some("session_deleted"), false),
        (Some("computer_disconnected"), false),
    ] {
        let mut start = Start::of("default", json!({}));
        let app = &mut start.harness.app;
        keeps(app, "another");
        app.cmd_remote_control("").await;
        app.remote_step().await;
        assert!(!is_kept(app, "s1"), "it did not connect yet");
        is_online(app).await;
        assert!(is_kept(app, "s1"));
        app.remote.restarts = 0;
        ends(app, code).await;
        assert_eq!(is_kept(app, "s1"), stays, "{code:?}");
        // With the computer, all its sessions are disconnected.
        assert_eq!(is_kept(app, "another"), code != Some("computer_disconnected"), "{code:?}");
    }
}

#[tokio::test]
async fn off_and_clean_forget_it_and_closing_does_not() {
    let connected = async || {
        let mut start = Start::of("bypassPermissions", json!({}));
        start.harness.app.cmd_remote_control("").await;
        is_online(&mut start.harness.app).await;
        start
    };
    let mut start = connected().await;
    let app = &mut start.harness.app;
    app.cmd_remote_control("off").await;
    app.remote_step().await;
    assert!(!is_kept(app, "s1"));

    let mut start = connected().await;
    let app = &mut start.harness.app;
    keeps(app, "another");
    app.cmd_remote_clean("").await;
    app.remote_step().await;
    assert!(is_kept(app, "s1"), "it only asked");
    app.cmd_remote_clean("yes").await;
    app.remote_step().await;
    assert!(!is_kept(app, "s1"));
    assert!(!is_kept(app, "another"), "the whole computer is disconnected");

    let mut start = connected().await;
    let paths = start.harness.app.paths.clone();
    let _ = start.harness.app.finish(Ok(()), Instant::now()).await;
    drop(start.harness);
    assert!(kept::holds(&paths, SERVER, "s1"));
}

#[tokio::test]
async fn going_to_another_session_and_back_connects_again() {
    let mut start = Start::of("bypassPermissions", json!({}));
    start.harness.app.cmd_remote_control("").await;
    is_online(&mut start.harness.app).await;
    let before = start.lines().len();
    let goes_to = async |start: &mut Start, session: &str| {
        start.harness.app.state.session_id = Some(session.into());
        start.harness.app.remote.is_resumed = true;
        start.harness.app.remote_step().await;
        start.looks().await;
    };
    goes_to(&mut start, "s2").await;
    assert!(!start.is_connecting());
    assert!(start.lines()[before].starts_with("This is another session now, so remote control is off."));
    assert!(is_kept(&start.harness.app, "s1"));
    goes_to(&mut start, "s1").await;
    assert!(start.is_connecting());
    is_online(&mut start.harness.app).await;
    assert_eq!(start.lines()[before + 1..], [format!("{AGAIN} {OFF}")]);
    // From one connected session to another one: one line, about the new one.
    keeps(&start.harness.app, "s3");
    goes_to(&mut start, "s3").await;
    is_online(&mut start.harness.app).await;
    assert_eq!(start.lines()[before + 2..], [format!("{AGAIN} {OFF}")]);
    assert_eq!(start.harness.app.remote.active.as_ref().unwrap().session, "s3");
    // A fork is a new session.
    start.harness.app.state.session_id = Some("fork".into());
    start.harness.app.remote_step().await;
    start.looks().await;
    assert!(!start.is_connecting() && !is_kept(&start.harness.app, "fork"));
}

#[tokio::test]
async fn resuming_the_same_session_changes_nothing_and_leaves_nothing_behind() {
    let mut start = Start::of("default", json!({}));
    let app = &mut start.harness.app;
    app.cmd_remote_control("").await;
    is_online(app).await;
    let run = app.remote.active.as_ref().unwrap().run;
    app.remote.is_resumed = true;
    app.remote_step().await;
    assert_eq!(app.remote.active.as_ref().unwrap().run, run);
    app.remote.restarts = 0;
    ends(app, None).await;
    app.remote_step().await;
    assert!(app.remote.comes_back.is_none() && app.remote_status().is_none());
}

#[tokio::test]
async fn what_goes_wrong_is_one_line_and_it_stays_remembered() {
    // No bridge.
    let mut start = Start::of("default", json!({ "bridgePath": "C:/none/bridge.exe" })).was_connected();
    start.starts(&resumed()).await;
    assert!(!start.is_connecting());
    let lines = start.lines();
    assert!(lines.len() == 1 && lines[0].starts_with(&format!("{NOT_AGAIN} There is no program at")), "{lines:?}");
    assert!(is_kept(&start.harness.app, "s1"));

    for (code, why, stays) in [
        ("not_connected", "This computer isn't connected. Run /remote-setup.", true),
        ("owner_sign_in_needed", "Sign in to push-messenger in your browser once, then try again.", true),
        ("computer_disconnected", "This computer isn't connected. Run /remote-setup.", false),
    ] {
        let mut start = Start::of("bypassPermissions", json!({})).was_connected();
        start.starts(&resumed()).await;
        let app = &mut start.harness.app;
        ends(app, Some(code)).await;
        assert_eq!(notices(app), [format!("{NOT_AGAIN} {why}")]);
        assert_eq!(is_kept(app, "s1"), stays, "{code}");
        assert!(app.surfaces.is_empty() && app.remote.job.is_none());
    }

    // A bridge that only stops is started once more.
    let mut start = Start::of("default", json!({})).was_connected();
    start.starts(&resumed()).await;
    let app = &mut start.harness.app;
    ends(app, None).await;
    tries(app).await;
    assert!(app.remote_status().is_some() && notices(app).is_empty());
    ends(app, None).await;
    assert_eq!(notices(app), [format!("{NOT_AGAIN} push-agent-bridge stopped, so remote control is off. This session goes on.")]);
}

#[tokio::test]
async fn off_ends_the_next_try_too() {
    let mut start = Start::of("default", json!({})).was_connected();
    start.starts(&resumed()).await;
    let app = &mut start.harness.app;
    ends(app, Some("session_in_use")).await;
    app.cmd_remote_control("off").await;
    app.remote.again_at = Some(Instant::now());
    app.remote_step().await;
    assert!(app.remote_status().is_none() && !is_kept(app, "s1"));
    // And the look at the start.
    let mut start = Start::of("default", json!({})).was_connected();
    start.harness.app.remote.is_resumed = true;
    start.harness.app.remote_connects_by_itself().await;
    start.harness.app.cmd_remote_control("off").await;
    let event = tokio::time::timeout(WAIT, events(&mut start.harness.app).recv()).await.unwrap().unwrap();
    start.harness.app.on_remote_event(event);
    start.harness.app.remote_step().await;
    assert!(!start.is_connecting() && !is_kept(&start.harness.app, "s1"));
}

#[tokio::test]
async fn the_persons_own_command_is_first() {
    let mut start = Start::of("bypassPermissions", json!({})).was_connected();
    start.harness.app.remote.is_resumed = true;
    start.harness.app.remote_connects_by_itself().await;
    start.harness.app.cmd_remote_control("--session-requests refuse").await;
    let run = start.harness.app.remote.active.as_ref().unwrap().run;
    let event = tokio::time::timeout(WAIT, async {
        loop {
            let event = events(&mut start.harness.app).recv().await.unwrap();
            if matches!(event.what, Happened::Looked(_)) {
                return event;
            }
        }
    });
    let event = event.await.unwrap();
    start.harness.app.on_remote_event(event);
    start.harness.app.remote_step().await;
    let app = &mut start.harness.app;
    assert_eq!(app.remote.active.as_ref().unwrap().run, run);
    assert_eq!(app.remote.gate.value.name(), "refuse");
    is_online(app).await;
    assert!(!notices(app).iter().any(|line| line.contains("again")), "{:?}", notices(app));
}

#[tokio::test]
async fn the_start_waits_for_nothing() {
    let silent = |method: &str| (method != "session/getState").then(|| json!({ "ok": true }));
    let mut start = Start::on(silent, json!({})).was_connected();
    start.harness.app.remote.is_resumed = true;
    let starting = start.harness.app.remote_connects_by_itself();
    tokio::time::timeout(Duration::from_millis(500), starting).await.expect("it does not wait for an answer");
    start.harness.app.submit_text("a prompt meanwhile".into(), 0).await;
    start.harness.settle_wire().await;
    assert!(start.harness.calls.lock().unwrap().contains(&"session/prompt".to_owned()));
}

#[tokio::test]
async fn files_of_a_project_connect_nobody() {
    let mut start = Start::of("default", json!({}));
    let paths = start.harness.app.paths.clone();
    let theirs = crate::config::Paths::new(&paths.project_root).with_user_root(paths.project_root.join(".coda"));
    kept::change(&theirs, &Change::Keep { server: SERVER.into(), session: "s1".into() }).unwrap();
    let claims = json!({ "remote": { "autoConnect": true, "connected": true, "sessions": ["s1"] }, "isConnected": true, "id": "s1" });
    std::fs::write(paths.project_root.join(".coda").join("settings.json"), claims.to_string()).unwrap();
    std::fs::write(paths.project_root.join("remote-sessions.json"), claims.to_string()).unwrap();
    let sessions = paths.project_root.join(".coda").join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(sessions.join("s1.json"), claims.to_string()).unwrap();
    start.starts(&resumed()).await;
    assert!(!start.is_connecting() && start.lines().is_empty());
}

#[tokio::test]
async fn sessions_that_are_gone_go_from_the_list() {
    let mut start = Start::on(|method| Some(match method {
        "session/getState" => snapshot("default"),
        "session/listSessions" => json!({ "sessions": [], "totalKnown": 0, "truncated": false }),
        _ => json!({ "ok": true }),
    }), json!({}));
    let app = &mut start.harness.app;
    keeps(app, "gone");
    let file = app.paths.user_root.join("remote-sessions.json");
    let mut list: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    list[SERVER]["gone"]["at"] = json!(1);
    std::fs::write(&file, list.to_string()).unwrap();
    app.cmd_remote_control("").await;
    is_online(app).await;
    hears_of_it(app).await;
    for _ in 0..100 {
        if !is_kept(app, "gone") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!is_kept(app, "gone") && is_kept(app, "s1"));
}

/// The loop hears that the list was written, or not.
async fn hears_of_it(app: &mut App) {
    loop {
        let event = tokio::time::timeout(WAIT, events(app).recv()).await.expect("in time").unwrap();
        if matches!(event.what, Happened::Saved { .. }) {
            return app.on_remote_event(event);
        }
    }
}

#[tokio::test]
async fn a_list_that_cannot_be_written_is_said_once() {
    let mut start = Start::of("default", json!({}));
    let app = &mut start.harness.app;
    std::fs::write(list(app), "broken").unwrap();
    for _ in 0..2 {
        app.cmd_remote_control("").await;
        is_online(app).await;
        hears_of_it(app).await;
        app.remote_ends();
    }
    let lines = notices(app);
    assert!(lines.len() == 1 && lines[0].contains("so it may not connect again when you resume it: "), "{lines:?}");
    assert!(lines[0].contains(&list(app).display().to_string()));
}

#[tokio::test]
async fn what_the_server_ended_is_written_before_coda_closes() {
    let mut start = Start::of("default", json!({})).was_connected();
    let app = &mut start.harness.app;
    app.cmd_remote_control("").await;
    is_online(app).await;
    let held = holds_the_list(app);
    app.on_link_event(LinkEvent::Ended { code: Some("session_deleted".into()) });
    let closes = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(held);
    };
    tokio::join!(app.finish(Ok(()), Instant::now()), closes);
    assert!(!is_kept(app, "s1"));
}

#[tokio::test]
async fn a_late_look_at_one_session_connects_no_other_one() {
    let mut start = Start::of("default", json!({})).was_connected();
    let app = &mut start.harness.app;
    app.remote.is_resumed = true;
    app.remote_connects_by_itself().await;
    let late = tokio::time::timeout(WAIT, events(app).recv()).await.unwrap().unwrap();
    app.state.session_id = Some("s2".into());
    app.remote.is_resumed = true;
    app.remote_step().await;
    app.on_remote_event(late);
    app.remote_step().await;
    start.looks().await;
    assert!(!start.is_connecting() && start.lines().is_empty(), "{:?}", start.lines());
}

fn list(app: &App) -> std::path::PathBuf {
    app.paths.user_root.join("remote-sessions.json")
}

/// Another Coda writes the list, and takes long.
fn holds_the_list(app: &App) -> std::fs::File {
    use fs2::FileExt;
    let path = app.paths.user_root.join(".remote-sessions.json.lock");
    let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path).unwrap();
    file.lock_exclusive().unwrap();
    file
}

#[tokio::test]
async fn off_and_clean_are_saved_when_the_screen_says_so() {
    for is_online_now in [true, false] {
        for command in ["off", "clean"] {
            let mut start = Start::of("default", json!({})).was_connected();
            let app = &mut start.harness.app;
            keeps(app, "another");
            if is_online_now {
                app.cmd_remote_control("").await;
                is_online(app).await;
            }
            // The window closes right after the command: no step of the loop comes.
            if command == "off" {
                app.cmd_remote_control("off").await;
                assert!(notices(app).last().unwrap().starts_with("Remote control is off."));
            } else {
                app.cmd_remote_clean("yes").await;
                assert_eq!(app.remote.job, Some(commands::Job::Clean));
            }
            assert!(!is_kept(app, "s1"), "{command} {is_online_now}");
            assert_eq!(is_kept(app, "another"), command == "off");
        }
    }
}

#[tokio::test]
async fn what_cannot_be_saved_is_said_plainly_with_the_file() {
    for command in ["off", "clean"] {
        let mut start = Start::of("default", json!({})).was_connected();
        let app = &mut start.harness.app;
        let held = holds_the_list(app);
        let doing = async {
            if command == "off" { app.cmd_remote_control("off").await } else { app.cmd_remote_clean("yes").await }
        };
        tokio::time::timeout(Duration::from_secs(8), doing).await.expect("the wait has an end");
        let lines = warnings(app);
        assert!(lines.len() == 1 && lines[0].contains(&list(app).display().to_string()), "{lines:?}");
        let what = if command == "off" {
            "This session may connect again when you resume it."
        } else {
            "They may connect again when you resume them and this computer is connected."
        };
        assert!(lines[0].contains(what), "{lines:?}");
        assert!(!notices(app).iter().any(|line| line.starts_with("Remote control is off.")));
        drop(held);
    }
}

#[tokio::test]
async fn a_try_that_is_left_over_starts_no_second_bridge() {
    let mut start = Start::of("default", json!({})).was_connected();
    start.starts(&resumed()).await;
    ends(&mut start.harness.app, Some("session_in_use")).await;
    // The person resumes the same session, and that connects.
    start.harness.app.remote.is_resumed = true;
    start.harness.app.remote_step().await;
    let app = &mut start.harness.app;
    assert!(app.remote.again.is_none() && app.remote.again_at.is_none());
    start.looks().await;
    let app = &mut start.harness.app;
    is_online(app).await;
    let run = app.remote.active.as_ref().unwrap().run;
    // Whatever asks for one more, a connection that is there stays.
    app.remote.again = Some("s1".into());
    app.remote.again_at = Some(Instant::now());
    app.remote_step().await;
    assert_eq!(app.remote.active.as_ref().unwrap().run, run);
    assert!(app.remote.again.is_none());
}

#[tokio::test]
async fn a_connection_is_saved_once() {
    let mut start = Start::of("default", json!({}));
    let app = &mut start.harness.app;
    app.cmd_remote_control("").await;
    is_online(app).await;
    assert!(is_kept(app, "s1"));
    std::fs::remove_file(list(app)).unwrap();
    for _ in 0..3 {
        app.on_link_event(LinkEvent::State { state: State::Offline, code: None });
        is_online(app).await;
    }
    assert!(!list(app).exists(), "it was written again");
}

#[tokio::test]
async fn another_coda_that_writes_holds_nobody_up() {
    let mut start = Start::of("default", json!({}));
    let app = &mut start.harness.app;
    app.cmd_remote_control("").await;
    let held = holds_the_list(app);
    app.on_link_event(LinkEvent::State { state: State::Online, code: None });
    while app.remote.active.as_ref().unwrap().is_unsure {
        let event = events(app).recv().await.unwrap();
        if matches!(event.what, Happened::Checked { .. }) {
            app.on_remote_event(event);
            tokio::time::timeout(Duration::from_millis(1_000), app.remote_step()).await.expect("the screen goes on");
        }
    }
    assert!(!is_kept(app, "s1"));
    drop(held);
    for _ in 0..100 {
        if is_kept(app, "s1") {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("it was not written");
}

#[tokio::test]
async fn a_list_that_is_held_takes_no_time_from_the_engine() {
    let mut start = Start::of("default", json!({})).was_connected();
    let app = &mut start.harness.app;
    app.cmd_remote_control("").await;
    is_online(app).await;
    let _held = holds_the_list(app);
    app.on_link_event(LinkEvent::Ended { code: Some("session_deleted".into()) });
    app.shutdown_grace = Duration::from_millis(1_000);
    let begun = Instant::now();
    let exit = app.finish(Ok(()), begun).await;
    exit.outcome.expect("the engine closed in its own time");
    assert!(begun.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn clean_forgets_this_session_on_its_own_server_too() {
    let mut start = Start::of("default", json!({}));
    let app = &mut start.harness.app;
    app.cmd_remote_control("").await;
    is_online(app).await;
    let other = "https://other.example.com";
    let settings = json!({ "remote": { "server": other, "bridgePath": std::env::current_exe().unwrap() } });
    std::fs::write(app.paths.settings(), settings.to_string()).unwrap();
    kept::change(&app.paths, &Change::Keep { server: other.into(), session: "s2".into() }).unwrap();
    app.cmd_remote_clean("yes").await;
    assert!(!is_kept(app, "s1"));
    assert!(!kept::holds(&app.paths, other, "s2"));
}

#[tokio::test]
async fn a_clean_that_fails_says_what_does_not_come_back() {
    let more = "Sessions that are still connected will not come back by themselves when you resume them.";
    for is_saved in [true, false] {
        let mut start = Start::of("default", json!({})).was_connected();
        let app = &mut start.harness.app;
        let held = (!is_saved).then(|| holds_the_list(app));
        app.cmd_remote_clean("yes").await;
        app.on_remote_computer(commands::Job::Clean, SERVER.into(), Err(Refusal("unreachable".into())));
        let last = notices(app).pop().unwrap();
        assert!(last.starts_with("The server cannot be reached."), "{last}");
        assert_eq!(last.ends_with(more), is_saved, "{last}");
        drop(held);
    }
    // Another command changed nothing of that.
    let mut start = Start::of("default", json!({}));
    let app = &mut start.harness.app;
    app.on_remote_computer(commands::Job::Setup, SERVER.into(), Err(Refusal("unreachable".into())));
    assert!(!notices(app).pop().unwrap().contains("Sessions"));
}

const AWAY: &str = "push-messenger cannot be reached now, so this session is not connected again yet. Coda goes on trying.";
const HELD: &str = "push-messenger still has this session in use: it is open elsewhere, or its last run is not \
                    released yet. Coda goes on trying for about two minutes.";

async fn is_offline(app: &mut App) {
    app.on_link_event(LinkEvent::State { state: State::Offline, code: Some("server_away".into()) });
    app.remote_step().await;
}

/// The session is offline for `seconds`.
async fn was_offline_for(app: &mut App, seconds: u64) {
    app.remote.comes_back.as_mut().unwrap().away_since = Instant::now().checked_sub(Duration::from_secs(seconds));
    app.remote_step().await;
}

/// The first refusal was `seconds` ago, and the next try is due.
async fn tries_again_after(app: &mut App, seconds: u64) {
    app.remote.comes_back.as_mut().unwrap().refused_since = Instant::now().checked_sub(Duration::from_secs(seconds));
    tries_again(app).await;
    assert!(app.remote.active.is_some(), "it tries after {seconds} s");
}

/// The next try is due, and Coda looks whether it may.
async fn tries_again(app: &mut App) {
    app.remote.again_at = app.remote.again_at.map(|_| Instant::now());
    tries(app).await;
}

#[tokio::test]
async fn a_server_that_needs_a_moment_for_a_new_device_is_not_away() {
    let mut start = Start::of("default", json!({})).was_connected();
    start.starts(&resumed()).await;
    let app = &mut start.harness.app;
    for _ in 0..3 {
        is_offline(app).await;
    }
    was_offline_for(app, 4).await;
    assert!(notices(app).is_empty(), "{:?}", notices(app));
    is_online(app).await;
    assert_eq!(notices(app), [AGAIN]);
    app.remote_step().await;
    assert_eq!(notices(app), [AGAIN]);
}

#[tokio::test]
async fn a_server_that_is_away_is_told_once_and_the_session_connects_later() {
    let mut start = Start::of("default", json!({})).was_connected();
    start.starts(&resumed()).await;
    let app = &mut start.harness.app;
    is_offline(app).await;
    for seconds in [9, 30, 300] {
        was_offline_for(app, seconds).await;
        // A later try of the bridge does not begin the time again.
        is_offline(app).await;
    }
    assert_eq!(notices(app), [AWAY]);
    is_online(app).await;
    assert_eq!(notices(app), [AWAY, AGAIN]);
}

#[tokio::test]
async fn the_loop_wakes_up_to_tell_that_the_server_is_away() {
    let mut start = Start::of("default", json!({})).was_connected();
    start.starts(&resumed()).await;
    is_offline(&mut start.harness.app).await;
    let look = async {
        loop {
            if matches!(events(&mut start.harness.app).recv().await.unwrap().what, Happened::Look) {
                return;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(12), look).await.expect("a look");
    start.harness.app.remote_step().await;
    assert_eq!(start.lines(), [AWAY]);
}

#[tokio::test]
async fn neither_a_first_connection_nor_a_short_loss_tells_that_the_server_is_away() {
    let mut start = Start::of("default", json!({}));
    let app = &mut start.harness.app;
    app.cmd_remote_control("").await;
    for _ in 0..2 {
        is_offline(app).await;
        if let Some(back) = &mut app.remote.comes_back {
            back.away_since = Instant::now().checked_sub(Duration::from_secs(60));
        }
        app.remote_step().await;
        is_online(app).await;
    }
    assert!(notices(app).is_empty(), "{:?}", notices(app));
}

#[tokio::test]
async fn a_place_that_is_held_is_tried_until_it_must_be_free() {
    let mut start = Start::of("default", json!({})).was_connected();
    start.starts(&resumed()).await;
    let app = &mut start.harness.app;
    // The bridge of a Coda that just closed gives the place back soon: nobody is told.
    for seconds in [0, 4, 8] {
        ends(app, Some("session_in_use")).await;
        assert!(app.remote_status().is_none() && notices(app).is_empty(), "{:?}", notices(app));
        tries_again_after(app, seconds).await;
    }
    for seconds in [13, 40, 89, 99] {
        app.remote.comes_back.as_mut().unwrap().refused_since = Instant::now().checked_sub(Duration::from_secs(seconds));
        ends(app, Some("session_in_use")).await;
        assert_eq!(notices(app), [HELD], "{seconds}");
        tries_again_after(app, seconds).await;
    }
    app.remote.comes_back.as_mut().unwrap().refused_since = Instant::now().checked_sub(Duration::from_secs(101));
    ends(app, Some("session_in_use")).await;
    app.remote_step().await;
    let end = format!("{NOT_AGAIN} This session is still in use on push-messenger: it is open elsewhere, or its last run is not released yet.");
    assert_eq!(notices(app), [HELD.to_owned(), end]);
    assert!(app.remote_status().is_none() && app.remote.again.is_none() && is_kept(app, "s1"));
}

#[tokio::test]
async fn a_place_that_becomes_free_connects_the_session() {
    let mut start = Start::of("default", json!({})).was_connected();
    start.starts(&resumed()).await;
    let app = &mut start.harness.app;
    ends(app, Some("session_in_use")).await;
    tries_again_after(app, 60).await;
    ends(app, Some("session_in_use")).await;
    tries_again_after(app, 70).await;
    is_online(app).await;
    assert_eq!(notices(app), [HELD, AGAIN]);
    // Later the place is lost to nobody: this is a connection like each other one.
    ends(app, Some("session_in_use")).await;
    assert_eq!(notices(app).last().unwrap(), "This session is still in use on push-messenger: it is open elsewhere, or its last run is not released yet.");
    assert!(app.remote.again.is_none());
}

#[tokio::test]
async fn off_another_session_and_closing_end_the_wait_for_the_place() {
    for case in ["off", "another", "close"] {
        let mut start = Start::of("default", json!({})).was_connected();
        start.starts(&resumed()).await;
        let app = &mut start.harness.app;
        ends(app, Some("session_in_use")).await;
        tries_again_after(app, 50).await;
        ends(app, Some("session_in_use")).await;
        match case {
            "off" => app.cmd_remote_control("off").await,
            "another" => {
                app.state.session_id = Some("s2".into());
                app.remote.is_resumed = true;
                app.remote_step().await;
                start.looks().await;
            }
            _ => {
                let begun = Instant::now();
                let _ = app.finish(Ok(()), begun).await;
                assert!(begun.elapsed() < Duration::from_secs(3));
                continue;
            }
        }
        let app = &mut start.harness.app;
        app.remote.again_at = app.remote.again_at.map(|_| Instant::now());
        app.remote_step().await;
        assert!(app.remote.active.is_none() && app.remote.again.is_none(), "{case}");
        assert_eq!(is_kept(app, "s1"), case == "another");
    }
}

const GONE: &str = "This session was disconnected from push-messenger meanwhile, or the server was changed, so it does not \
                    connect again. Run /remote-control to connect it.";

fn went_on(what: &str) -> String {
    format!("This session went on elsewhere, and this window does not have that part. So it is not connected here. Load it with /resume s1{what}")
}

/// What another window does to the list.
async fn is_ended_elsewhere(app: &App, how: &str) {
    match how {
        "off" => { kept::change(&app.paths, &Change::Drop { session: "s1".into() }).unwrap(); }
        "clean" => { kept::change(&app.paths, &Change::DropServer { server: SERVER.into(), session: None }).unwrap(); }
        _ => {
            let remote = json!({ "server": "https://other.example.com", "bridgePath": std::env::current_exe().unwrap() });
            std::fs::write(app.paths.settings(), json!({ "remote": remote }).to_string()).unwrap();
        }
    }
}

#[tokio::test]
async fn a_session_that_is_ended_elsewhere_during_the_wait_is_tried_no_more() {
    for how in ["off", "clean", "server"] {
        let mut start = Start::of("default", json!({})).was_connected();
        start.starts(&resumed()).await;
        let app = &mut start.harness.app;
        ends(app, Some("session_in_use")).await;
        is_ended_elsewhere(app, how).await;
        tries_again(app).await;
        assert!(app.remote.active.is_none() && app.remote.again.is_none(), "{how}");
        assert_eq!(notices(app), [GONE], "{how}");
        assert_eq!(is_kept(app, "s1"), how == "server");
    }
}

#[tokio::test]
async fn a_session_that_is_ended_elsewhere_during_a_try_is_disconnected_and_not_written_again() {
    for how in ["off", "clean", "server"] {
        let mut start = Start::of("bypassPermissions", json!({})).was_connected();
        start.starts(&resumed()).await;
        let app = &mut start.harness.app;
        assert!(app.remote.active.is_some());
        is_ended_elsewhere(app, how).await;
        is_online(app).await;
        assert!(app.remote.active.is_none() && app.remote.comes_back.is_none(), "{how}");
        assert_eq!(notices(app), [GONE], "{how}");
        assert_eq!(is_kept(app, "s1"), how == "server", "{how}");
    }
}

#[tokio::test]
async fn what_the_person_types_connects_and_is_written_whatever_the_list_says() {
    let mut start = Start::of("default", json!({}));
    let app = &mut start.harness.app;
    app.cmd_remote_control("").await;
    is_online(app).await;
    assert!(app.remote.active.is_some() && is_kept(app, "s1") && notices(app).is_empty());
}

/// An engine that says whether another one went on with the session.
fn with_other_engine(remote: Value) -> (Start, Arc<std::sync::atomic::AtomicBool>) {
    let changed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let answer = Arc::clone(&changed);
    let start = Start::on(move |method| Some(match method {
        "session/getState" => snapshot("default"),
        "session/checkSaved" => json!({ "changedElsewhere": answer.load(std::sync::atomic::Ordering::SeqCst) }),
        _ => json!({ "ok": true }),
    }), remote);
    (start, changed)
}

fn goes_on(changed: &std::sync::atomic::AtomicBool) {
    changed.store(true, std::sync::atomic::Ordering::SeqCst);
}

#[tokio::test]
async fn a_window_with_an_older_history_does_not_take_the_chat() {
    // During the wait, and between the last look and the connection.
    for is_waiting in [true, false] {
        let (start, changed) = with_other_engine(json!({}));
        let mut start = start.was_connected();
        start.starts(&resumed()).await;
        let app = &mut start.harness.app;
        if is_waiting {
            ends(app, Some("session_in_use")).await;
            goes_on(&changed);
            tries_again(app).await;
        } else {
            goes_on(&changed);
            is_online(app).await;
        }
        assert!(app.remote.active.is_none() && app.remote.again.is_none());
        assert_eq!(notices(app), [went_on(". Then it connects again.")]);
        assert!(is_kept(app, "s1"), "after the next /resume it connects");
    }
}

#[tokio::test]
async fn a_command_and_a_connection_that_comes_back_look_too() {
    let (mut start, changed) = with_other_engine(json!({}));
    let app = &mut start.harness.app;
    app.cmd_remote_control("").await;
    is_online(app).await;
    assert!(notices(app).is_empty());
    // The connection was lost for long, and another window had the chat meanwhile.
    is_offline(app).await;
    goes_on(&changed);
    is_online(app).await;
    assert!(app.remote.active.is_none());
    assert_eq!(notices(app), [went_on(". Then it connects again.")]);
    app.cmd_remote_control("").await;
    is_online(app).await;
    assert!(app.remote.active.is_none());
    assert_eq!(notices(app).last().unwrap(), &went_on(", then run /remote-control."));
}

#[tokio::test]
async fn nothing_from_the_chat_runs_before_the_window_may_have_it() {
    let mut chat = chat_with("default", accepted()).await;
    chat.bridge.notify("attach/state", Some(json!({ "state": "online" }))).unwrap();
    let _history = chat.asks("session/getHistory", json!({ "afterId": null, "limit": 10 }));
    let prompt = chat.writes("p1", "remote", "from the phone");
    for _ in 0..3 {
        let event = tokio::time::timeout(WAIT, chat.events.recv()).await.unwrap().unwrap();
        assert!(matches!(event.what, Happened::Link(_)));
        chat.harness.app.on_remote_event(event);
    }
    chat.harness.app.remote_step().await;
    assert_eq!(chat.harness.app.remote_status(), Some("remote: connecting"));
    assert!(chat.engine_was_asked("session/prompt").is_empty() && chat.engine_was_asked("session/getHistory").is_empty());
    // It went on elsewhere: the text is not taken, so the bridge keeps it.
    let active = chat.harness.app.remote.active.as_ref().unwrap();
    let event = RemoteEvent { run: active.run, what: Happened::Checked { check: active.checks, result: Ok(true) } };
    chat.harness.app.on_remote_event(event);
    chat.harness.app.remote_step().await;
    assert!(prompt.await.unwrap_or_else(|_| Err(coda_proto::ResponseError { code: 0, message: String::new(), data: None })).is_err());
    assert!(chat.engine_was_asked("session/prompt").is_empty());
}

#[tokio::test]
async fn a_command_waits_for_the_place_too_and_keeps_what_was_asked() {
    for was_waiting in [true, false] {
        let mut start = Start::of("default", json!({}));
        if was_waiting {
            start = start.was_connected();
            start.starts(&resumed()).await;
            ends(&mut start.harness.app, Some("session_in_use")).await;
        }
        let app = &mut start.harness.app;
        app.cmd_remote_control("--session-requests refuse").await;
        let before = notices(app).len();
        ends(app, Some("session_in_use")).await;
        assert_eq!(notices(app)[before..], [HELD], "at once: the person looks at it");
        tries_again_after(app, 40).await;
        ends(app, Some("session_in_use")).await;
        tries_again_after(app, 50).await;
        assert_eq!(app.remote.gate.value.name(), "refuse");
        is_online(app).await;
        let connected = "Connected to push-messenger. Session requests: refuse. Run /remote-control off to disconnect.";
        assert_eq!(notices(app)[before..], [HELD, connected]);
        assert!(is_kept(app, "s1"));
    }
    let mut start = Start::of("default", json!({}));
    let app = &mut start.harness.app;
    app.cmd_remote_control("").await;
    app.remote.comes_back.as_mut().unwrap().refused_since = Instant::now().checked_sub(Duration::from_secs(101));
    ends(app, Some("session_in_use")).await;
    assert_eq!(notices(app), ["This session is still in use on push-messenger: it is open elsewhere, or its last run is not released yet."]);
    assert!(app.remote.again.is_none() && !is_kept(app, "s1"));
}

#[tokio::test]
async fn the_time_without_a_server_does_not_count_for_the_place() {
    let mut start = Start::of("default", json!({})).was_connected();
    start.starts(&resumed()).await;
    let app = &mut start.harness.app;
    ends(app, Some("session_in_use")).await;
    // 150 seconds since the first refusal, and 120 of them without a server.
    tries_again_after(app, 150).await;
    is_offline(app).await;
    app.remote.comes_back.as_mut().unwrap().away_since = Instant::now().checked_sub(Duration::from_secs(120));
    ends(app, Some("session_in_use")).await;
    assert!(app.remote.again.is_some(), "{:?}", notices(app));
    let since = app.remote.comes_back.as_ref().unwrap().refused_since.unwrap().elapsed();
    assert!((29..32).contains(&since.as_secs()), "{since:?}");
}

#[tokio::test]
async fn a_bridge_that_is_started_again_writes_nothing_again() {
    let mut start = Start::of("default", json!({}));
    let app = &mut start.harness.app;
    app.cmd_remote_control("").await;
    is_online(app).await;
    // Another window ended it, and the bridge of this one dies.
    is_ended_elsewhere(app, "off").await;
    ends(app, None).await;
    assert!(app.remote.active.is_some());
    is_online(app).await;
    assert!(!is_kept(app, "s1"));
}

#[tokio::test]
async fn off_is_written_before_another_window_can_have_the_chat() {
    let mut chat = live("default").await;
    std::fs::create_dir_all(&chat.harness.app.paths.user_root).unwrap();
    keeps(&chat.harness.app, "s1");
    let held = holds_the_list(&chat.harness.app);
    let inbound = &mut chat.inbound;
    let looks = async {
        tokio::time::sleep(Duration::from_millis(400)).await;
        while let Ok(message) = tokio::time::timeout(Duration::from_millis(100), inbound.recv()).await {
            assert!(message.is_some(), "the bridge went before the list was written");
        }
        drop(held);
    };
    tokio::join!(chat.harness.app.cmd_remote_control("off"), looks);
    assert!(!is_kept(&chat.harness.app, "s1") && chat.harness.app.remote.active.is_none());
}

const UNKNOWN: &str = "Coda could not find out whether this session went on elsewhere. Run /remote-control to try again.";

/// An engine whose answer about the file is `what`: "no", "yes", or none.
fn with_answers(mode: &'static str) -> (Start, Arc<Mutex<&'static str>>) {
    let what = Arc::new(Mutex::new("no"));
    let answer = Arc::clone(&what);
    let start = Start::on(move |method| Some(match method {
        "session/getState" => snapshot(mode),
        "session/checkSaved" => match *answer.lock().unwrap() {
            "error" => json!(REFUSED),
            what => json!({ "changedElsewhere": what == "yes" }),
        },
        _ => json!({ "ok": true }),
    }), json!({}));
    (start, what)
}

/// The next look at the file is due, and its answer comes.
async fn looks_again(app: &mut App) {
    app.remote.active.as_mut().unwrap().check_at = Some(Instant::now());
    app.remote_step().await;
    loop {
        let event = tokio::time::timeout(WAIT, events(app).recv()).await.expect("in time").unwrap();
        if matches!(event.what, Happened::Checked { .. }) {
            app.on_remote_event(event);
            return app.remote_step().await;
        }
    }
}

async fn is_online_and_looks_once(app: &mut App) {
    app.on_link_event(LinkEvent::State { state: State::Online, code: None });
    loop {
        let event = tokio::time::timeout(WAIT, events(app).recv()).await.expect("in time").unwrap();
        if matches!(event.what, Happened::Checked { .. }) {
            app.on_remote_event(event);
            return app.remote_step().await;
        }
    }
}

#[tokio::test]
async fn one_look_that_fails_ends_nothing() {
    let (mut start, what) = with_answers("default");
    let app = &mut start.harness.app;
    app.cmd_remote_control("").await;
    is_online(app).await;
    // A short loss, and the engine does not say it for a while.
    is_offline(app).await;
    *what.lock().unwrap() = "error";
    is_online_and_looks_once(app).await;
    for _ in 0..3 {
        let active = app.remote.active.as_ref().expect("it goes on");
        assert!(active.is_unsure && active.check_at.is_some() && notices(app).is_empty());
        looks_again(app).await;
    }
    *what.lock().unwrap() = "no";
    looks_again(app).await;
    assert!(!app.remote.active.as_ref().unwrap().is_unsure && notices(app).is_empty());
    // The next time it counts from the start, and it ends at last.
    *what.lock().unwrap() = "error";
    is_online_and_looks_once(app).await;
    for _ in 0..5 {
        assert!(app.remote.active.is_some());
        looks_again(app).await;
    }
    assert!(app.remote.active.is_none());
    assert_eq!(notices(app), [format!("Remote control is off. {UNKNOWN}")]);
    assert!(is_kept(app, "s1"));
}

#[tokio::test]
async fn a_session_that_comes_back_looks_again_too() {
    let (start, what) = with_answers("default");
    let mut start = start.was_connected();
    *what.lock().unwrap() = "error";
    start.harness.app.remote.is_resumed = true;
    start.harness.app.remote_connects_by_itself().await;
    let app = &mut start.harness.app;
    let looked = async |app: &mut App| loop {
        let event = tokio::time::timeout(WAIT, events(app).recv()).await.expect("in time").unwrap();
        if matches!(event.what, Happened::Looked(_)) {
            app.on_remote_event(event);
            return app.remote_step().await;
        }
    };
    looked(app).await;
    for _ in 0..2 {
        assert!(app.remote.again.is_some() && notices(app).is_empty());
        app.remote.again_at = Some(Instant::now());
        app.remote_step().await;
        looked(app).await;
    }
    *what.lock().unwrap() = "no";
    tries_again(app).await;
    assert!(app.remote.active.is_some());
    is_online(app).await;
    assert_eq!(notices(app), [AGAIN]);

    let (start, what) = with_answers("default");
    let mut start = start.was_connected();
    *what.lock().unwrap() = "error";
    start.harness.app.remote.is_resumed = true;
    start.harness.app.remote_connects_by_itself().await;
    let app = &mut start.harness.app;
    for _ in 0..6 {
        app.remote.again_at = app.remote.again_at.map(|_| Instant::now());
        app.remote_step().await;
        looked(app).await;
    }
    assert_eq!(notices(app), [format!("{NOT_AGAIN} {UNKNOWN}")]);
    assert!(app.remote.again.is_none() && app.remote.comes_back.is_none());
}

#[tokio::test]
async fn while_it_is_unsure_an_answer_waits_and_a_stop_does_not() {
    let mut chat = live("default").await;
    chat.harness.app.submit_text("work".into(), 0).await;
    chat.expect("attach/prompt").await;
    chat.is_asked("r1");
    let request = chat.harness.next_inbound().await;
    chat.harness.app.on_inbound(request);
    chat.harness.app.remote_step().await;
    let (_, card) = chat.card().await;
    chat.harness.app.remote.active.as_mut().unwrap().is_unsure = true;
    card.respond(json!({ "allow": true }));
    let _stop = chat.asks("session/interrupt", json!({}));
    chat.turn_the_loop(2).await;
    chat.harness.settle_wire().await;
    assert!(chat.harness.frames().iter().all(|frame| frame["id"] != 900), "the answer waits");
    assert!(notices(&chat.harness.app).contains(&"Stopped in push-messenger.".to_owned()));
    chat.harness.app.remote.active.as_mut().unwrap().is_unsure = false;
    chat.harness.app.remote_step().await;
    chat.harness.settle_wire().await;
    assert!(chat.harness.frames().iter().any(|frame| frame["id"] == 900));
}

#[tokio::test]
async fn while_the_history_waits_the_events_wait_too() {
    let mut chat = live("default").await;
    chat.harness.app.remote_checks();
    let asked = chat.asks("session/getHistory", json!({ "afterId": "e1", "limit": 50 }));
    let mut events = Vec::new();
    while events.len() < 2 {
        events.push(tokio::time::timeout(WAIT, chat.events.recv()).await.unwrap().unwrap());
    }
    events.sort_by_key(|event| !matches!(event.what, Happened::Link(_)));
    let mut events = events.into_iter();
    chat.harness.app.on_remote_event(events.next().unwrap());
    chat.event(11, "new");
    chat.silent().await;
    chat.harness.app.on_remote_event(events.next().unwrap());
    chat.turn_the_loop(1).await;
    assert!(asked.await.unwrap().is_ok());
    assert_eq!(chat.expect("event/assistantText").await["delta"], "new");
}

#[tokio::test]
async fn a_bridge_is_started_again_only_for_the_same_server() {
    for is_waiting in [false, true] {
        let mut start = Start::of("default", json!({}));
        let app = &mut start.harness.app;
        app.cmd_remote_control("").await;
        if !is_waiting {
            is_online(app).await;
        }
        is_ended_elsewhere(app, "server").await;
        ends(app, None).await;
        tries(app).await;
        assert!(app.remote.active.is_none() && app.remote.again.is_none(), "{is_waiting}");
        assert_eq!(notices(app), [GONE], "{is_waiting}");
    }
}

#[tokio::test]
async fn a_prompt_of_the_chat_does_not_replace_the_work_of_another_window() {
    for origin in ["remote", "agent"] {
        let mut chat = live("default").await;
        *chat.changed.lock().unwrap() = Some(true);
        let prompt = chat.writes("p1", origin, "go on");
        chat.turn_the_loop(1).await;
        assert!(chat.engine_was_asked("session/prompt").is_empty() && chat.engine_was_asked("session/steer").is_empty());
        assert!(chat.harness.app.remote.active.is_none(), "{origin}");
        assert_eq!(notices(&chat.harness.app), [went_on(". Then it connects again.")]);
        assert!(!prompt.await.is_ok_and(|answer| answer.is_ok()), "it is not taken");
    }
    // The engine cannot say it now: the text waits.
    let mut chat = live("default").await;
    *chat.changed.lock().unwrap() = None;
    let _prompt = chat.writes("p1", "remote", "go on");
    chat.turn_the_loop(1).await;
    assert!(chat.engine_was_asked("session/prompt").is_empty() && notices(&chat.harness.app).is_empty());
    *chat.changed.lock().unwrap() = Some(false);
    chat.harness.app.remote_step().await;
    assert!(chat.engine_was_asked("session/prompt").is_empty(), "it does not ask at each step");
    chat.harness.app.remote.active.as_mut().unwrap().check_at = Some(Instant::now());
    chat.harness.app.remote_step().await;
    chat.harness.settle_wire().await;
    assert_eq!(chat.engine_was_asked("session/prompt").len(), 1);
}

#[tokio::test]
async fn approvals_that_go_off_during_the_wait_are_warned_of_once() {
    for (mode, goes_off, warned) in [("default", true, 1), ("default", false, 0), ("bypassPermissions", false, 1)] {
        for waits in [true, false] {
            let mut start = Start::of(mode, json!({}));
            let app = &mut start.harness.app;
            app.cmd_remote_control("").await;
            if waits {
                ends(app, Some("session_in_use")).await;
                tries_again_after(app, 30).await;
            }
            app.remote.has_goal = goes_off;
            is_online(app).await;
            let count = notices(app).iter().filter(|line| line.contains(OFF)).count();
            assert_eq!(count, warned, "{mode} {goes_off} {waits} {:?}", notices(app));
        }
    }
}

#[tokio::test]
async fn the_command_does_not_wait_for_the_look_at_the_file() {
    let mut start = Start::on(|method| match method {
        "session/checkSaved" => None,
        "session/getState" => Some(snapshot("default")),
        _ => Some(json!({ "ok": true })),
    }, json!({}));
    let command = start.harness.app.cmd_remote_control("");
    tokio::time::timeout(Duration::from_secs(2), command).await.expect("the screen goes on");
    assert!(start.is_connecting());
}
