//! `/remote-setup`, `/remote-control` and `/remote-clean`.

use std::path::PathBuf;

use tokio::task::JoinHandle;

use super::names::{take_name, take_word};
use super::*;
use crate::config::{ConfigError, Paths, Settings};
use crate::remote::bridge::{computer, find, Computer, ComputerCommand, Refusal};
use crate::remote::link::Hello;
use crate::remote::requests::SessionRequests;
use crate::remote::settings::server_address;
use crate::remote::RemoteSettings;
use crate::transcript::Block;

/// How long a bridge may need to sign out.
const SIGN_OUT_WAIT: Duration = Duration::from_secs(15);
const TITLE_CHARS: usize = 60;

const NO_SERVER: &str = "Remote control needs your push-messenger server once: /remote-setup https://chat.example.com";
pub(super) const WARNING: &str = "Approvals are off in this session. Whoever controls your push-messenger account can run commands \
                       on this computer.";
const NOT_BY_ITSELF: &str = "Approvals are off in this session, so it did not connect by itself. Run /remote-control to \
                             connect it.";
const CONTROL: &str = "Usage: /remote-control [off] [--name \"Name\"] [--session-requests auto|ask|yolo|refuse]";
const CONNECTED: &str = "This session is connected already. Nothing was changed. Run /remote-rename \"New name\".";
const CLEAN: &str = "This disconnects the computer from push-messenger, ends remote control of all its sessions and \
                     deletes its key. The next connection starts with new chats. To do it, run /remote-clean yes.";
const CODE: &str = "Make a code in push-messenger, then run /remote-setup --code <code>.";

/// A command about the computer that runs beside the event loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Job {
    Setup,
    Clean,
}

/// What the start of remote control needs from the disk.
pub(super) struct Ready {
    server: String,
    bridge: PathBuf,
    reference: String,
    takes_tools: bool,
}

/// Reads the settings, and keeps the random value of the first start.
pub(super) fn ready(paths: &Paths, session: &str) -> Result<Ready, String> {
    let mut settings = Settings::load(paths).map_err(unreadable)?;
    let mut remote = RemoteSettings::of(&settings);
    let server = remote.server.clone().ok_or(NO_SERVER)?;
    let bridge = find(&remote)?;
    let reference = remote.reference(&mut settings, session);
    settings.save().map_err(unreadable)?;
    Ok(Ready { server, bridge, reference, takes_tools: !remote.tools_off })
}

fn unreadable(error: ConfigError) -> String {
    format!("Your settings cannot be read or written: {error}")
}

/// The words of `/remote-setup`: a new address, and a code (empty: none was given yet).
fn setup_words(args: &str) -> Result<(Option<String>, Option<String>), String> {
    let (mut server, mut code) = (None, None);
    let mut words = args.split_whitespace();
    while let Some(word) = words.next() {
        if word == "--code" {
            code = Some(words.next().unwrap_or_default().to_owned());
        } else if word.starts_with('-') || server.is_some() {
            return Err("Usage: /remote-setup [https://chat.example.com] [--code <code>]".to_owned());
        } else {
            server = Some(server_address(word)?);
        }
    }
    Ok((server, code))
}

/// The words of `/remote-control`.
#[derive(Debug, PartialEq, Eq)]
enum Control {
    Off,
    /// Connects, or shows the state. The value is for the requests of other sessions.
    On { name: Option<String>, value: Option<SessionRequests> },
}

/// The error is one line for the person.
fn control_words(args: &str) -> Result<Control, &'static str> {
    // Before, `yes` connected a session without approvals. It is still taken.
    let mut rest = match take_word(args) {
        ("yes", rest) => rest,
        _ => args,
    };
    if rest.trim() == "off" {
        return Ok(Control::Off);
    }
    let (mut name, mut value) = (None, None);
    loop {
        let (word, after) = take_word(rest);
        rest = match word {
            "" => return Ok(Control::On { name, value }),
            "--name" if name.is_none() => {
                let (text, after) = take_name(after).ok_or(CONTROL)?;
                name = Some(coda_proto::session_name(text)?);
                after
            }
            "--session-requests" if value.is_none() => {
                let (word, after) = take_word(after);
                value = Some(SessionRequests::parse(word).ok_or(CONTROL)?);
                after
            }
            _ => return Err(CONTROL),
        };
    }
}

impl App {
    pub(in crate::app) async fn cmd_remote_setup(&mut self, args: &str) {
        let (given, code) = match setup_words(args) {
            Ok(words) => words,
            Err(why) => return self.notice(why, NoticeLevel::Warning),
        };
        if code.as_deref() == Some("") {
            return self.notice(CODE, NoticeLevel::Info);
        }
        let Some((settings, bridge)) = self.remote_settings().await else { return };
        let Some(server) = given.or(settings.server) else {
            return self.notice(NO_SERVER, NoticeLevel::Info);
        };
        let command = code.map_or(ComputerCommand::Connect, ComputerCommand::ConnectWithCode);
        if command == ComputerCommand::Connect {
            self.notice(format!("Your browser opens {server}. Click Connect there."), NoticeLevel::Info);
        }
        self.remote_job(Job::Setup, bridge, server, command, None);
    }

    pub(in crate::app) async fn cmd_remote_clean(&mut self, args: &str) {
        if args.trim() != "yes" {
            return self.notice(CLEAN, NoticeLevel::Warning);
        }
        let Some((settings, bridge)) = self.remote_settings().await else { return };
        let Some(server) = settings.server else {
            return self.notice("This computer was never connected.", NoticeLevel::Info);
        };
        let not_started = self.remote_takes_back().await;
        // First, so that nothing that happens to the job or to Coda brings them back.
        // This session can be connected to another server than the one of the settings.
        let change = Change::DropServer { server: server.clone(), session: self.state.session_id.clone() };
        let saved = self.remote_forgets(change).await;
        self.remote.has_forgotten = saved.is_ok();
        // The bridge of this session holds its files until it has signed out.
        let gone = self.remote_stops().and_then(|active| active.link.end());
        self.remote_ends();
        self.tell_not_started(not_started);
        if let Err(why) = saved {
            self.tell_sessions_not_forgotten(&why);
        }
        self.remote_job(Job::Clean, bridge, server, ComputerCommand::Clean, gone);
    }

    async fn remote_settings(&mut self) -> Option<(RemoteSettings, PathBuf)> {
        if self.remote.job.is_some() {
            self.notice("A remote control command still runs. Wait for its answer.", NoticeLevel::Warning);
            return None;
        }
        let paths = self.paths.clone();
        let reading = move || {
            let settings = RemoteSettings::of(&Settings::load(&paths).map_err(unreadable)?);
            find(&settings).map(|bridge| (settings, bridge))
        };
        match tokio::task::spawn_blocking(reading).await {
            Ok(Ok(found)) => Some(found),
            Ok(Err(why)) => {
                self.notice(why, NoticeLevel::Warning);
                None
            }
            Err(_) => None,
        }
    }

    fn remote_job(
        &mut self,
        job: Job,
        bridge: PathBuf,
        server: String,
        command: ComputerCommand,
        after: Option<JoinHandle<()>>,
    ) {
        self.remote.job = Some(job);
        let tx = self.remote.tx.clone();
        tokio::spawn(async move {
            if let Some(after) = after {
                let _ = tokio::time::timeout(SIGN_OUT_WAIT, after).await;
            }
            let waits = tx.clone();
            let approve = move |thumbprint| {
                let _ = waits.send(RemoteEvent { run: 0, what: Happened::Approve(thumbprint) });
            };
            let result = computer(&bridge, &server, command, approve).await;
            let _ = tx.send(RemoteEvent { run: 0, what: Happened::Computer { job, server, result } });
        });
    }

    pub(super) fn on_remote_approval(&mut self, thumbprint: &str) {
        let text = format!(
            "Approve this computer in push-messenger within ten minutes. It must show this key there: {thumbprint}"
        );
        self.notice(text, NoticeLevel::Info);
    }

    pub(super) fn on_remote_computer(&mut self, job: Job, server: String, result: Result<Computer, Refusal>) {
        self.remote.job = None;
        match (job, result) {
            (Job::Clean, Err(Refusal(code))) if self.remote.has_forgotten => {
                let text = "Sessions that are still connected will not come back by themselves when you resume them.";
                self.notice(format!("{} {text}", bridge::explain(&code)), NoticeLevel::Warning);
            }
            (_, Err(Refusal(code))) => self.notice(bridge::explain(&code), NoticeLevel::Warning),
            (Job::Clean, Ok(_)) => {
                self.remote_was_cleaned();
                let text = "This computer is disconnected and its key is deleted.";
                self.notice(text, NoticeLevel::Info);
            }
            (Job::Setup, Ok(computer)) => {
                let name = computer.name.unwrap_or_else(|| "This computer".to_owned());
                // To compare with what the web page shows.
                let key: String = computer.thumbprint.unwrap_or_default().chars().take(12).collect();
                let text = format!("{name} is connected to {server} (key {key}…). Run /remote-control to connect this session.");
                self.notice(text, NoticeLevel::Info);
                self.remote.new_server = Some(server);
            }
        }
    }

    /// Keeps the address that worked.
    pub(super) async fn keep_remote_server(&mut self) {
        let Some(server) = self.remote.new_server.take() else { return };
        let saved = self
            .persist_client_local(move |settings| settings.set_remote("server", Value::String(server)))
            .await;
        if let crate::app::settings::Saved::Failed(why) = saved {
            self.notice(format!("The server's address could not be saved: {why}"), NoticeLevel::Warning);
        }
    }

    pub(in crate::app) async fn cmd_remote_control(&mut self, args: &str) {
        let words = match control_words(args) {
            Ok(words) => words,
            Err(why) => return self.notice(why, NoticeLevel::Warning),
        };
        match (words, self.remote_status()) {
            (Control::Off, None) => {
                self.remote_is_off("Remote control is off.").await;
            }
            (Control::Off, Some(_)) => {
                let not_started = self.remote_takes_back().await;
                let text = "Remote control is off. This session goes on here; its chat stays in push-messenger.";
                self.remote_is_off(text).await;
                self.tell_not_started(not_started);
            }
            (Control::On { name: Some(_), .. }, Some(_)) => self.notice(CONNECTED, NoticeLevel::Warning),
            (Control::On { name, value }, None) => {
                self.start_remote(false, value.unwrap_or_default(), name).await;
                if value.is_some() && self.remote.active.is_some() {
                    self.tell_session_requests();
                }
            }
            (Control::On { value: Some(value), .. }, Some(_)) => {
                self.set_session_requests(value).await;
                self.tell_session_requests();
            }
            (Control::On { .. }, Some(state)) => self.show_remote_state(state).await,
        }
    }

    /// The user reads `text` only when it also holds the next time.
    async fn remote_is_off(&mut self, text: &str) {
        let saved = match self.state.session_id.clone() {
            Some(session) => self.remote_forgets(Change::Drop { session }).await,
            None => Ok(()),
        };
        // After that: another window that waits for the chat must not find the session in the list.
        self.remote_ends();
        match saved {
            Ok(()) => self.notice(text, NoticeLevel::Info),
            Err(why) => self.tell_not_forgotten("Remote control is off now", &why),
        }
    }

    fn tell_not_started(&mut self, line: Option<String>) {
        if let Some(line) = line {
            self.notice(line, NoticeLevel::Warning);
        }
    }

    fn tell_session_requests(&mut self) {
        let asks = if self.remote.approvals_are_off() || self.remote.gate.value == SessionRequests::Refuse {
            ""
        } else {
            " Approvals are on here, so each command is still asked for."
        };
        let text = format!("Session requests: {}.{asks}", self.remote.gate.value.name());
        self.notice(text, NoticeLevel::Info);
    }

    async fn show_remote_state(&mut self, state: &str) {
        self.learn_the_mode().await;
        let mode = match self.remote.users_mode() {
            _ if self.remote.has_goal => "yolo (a goal is set)",
            "default" => "ask",
            "acceptEdits" => "accept edits",
            "plan" => "plan",
            _ => "yolo",
        };
        let title = self.remote.active.as_ref().map(|active| active.link.name.as_str());
        let name = self.state.session_name().or(title).unwrap_or_default();
        let mut text = format!(
            "{state}\nName: {name}\nYour requests: {mode}\nSession requests: {}",
            self.remote.gate.value.name(),
        );
        match self.requests_come_back() {
            0 => {}
            1 => text.push_str("\n1 request waits for your answer."),
            count => text.push_str(&format!("\n{count} requests wait for your answer.")),
        }
        text.push_str("\nRun /remote-control off to end it.");
        self.notice(text, NoticeLevel::Info);
    }

    /// At the start of Coda, and for another session: a resumed one that was connected, and each one when the
    /// user's settings ask for it.
    pub(in crate::app) async fn remote_connects_by_itself(&mut self) {
        if self.remote_looks_back(Otherwise::Starts) {
            return;
        }
        let paths = self.paths.clone();
        let read = move || Settings::load(&paths).is_ok_and(|settings| RemoteSettings::of(&settings).auto_connect);
        if self.engine_connected && tokio::task::spawn_blocking(read).await.unwrap_or(false) {
            self.start_remote(true, SessionRequests::default(), None).await;
        }
    }

    async fn start_remote(&mut self, by_itself: bool, value: SessionRequests, name: Option<String>) {
        if !self.require_engine("/remote-control") {
            return;
        }
        // The engine says what holds now; what was seen last can be old.
        match self.ask::<StateSnapshot>(method::GET_STATE, Some(json!({}))).await {
            Ok(state) if self.remote.lent().is_none() => self.remote.mode = Some(state.config.next.permission_mode),
            Ok(_) => {}
            Err(error) => {
                let text = format!("The engine did not say how approvals are set, so nothing was connected: {error}");
                return self.notice(text, NoticeLevel::Warning);
            }
        }
        let is_off = self.remote.approvals_are_off();
        if is_off && by_itself {
            return self.notice(NOT_BY_ITSELF, NoticeLevel::Warning);
        }
        let Some(session) = self.state.session_id.clone().filter(|id| !id.is_empty()) else {
            return self.notice("This session has no id yet. Try again in a moment.", NoticeLevel::Warning);
        };
        // What the user says now counts, and not what was before.
        self.remote_tries_no_more();
        self.remote_is_asked(&session);
        self.remote.restarts = 1;
        self.remote.gate = Gate::of(value);
        self.link_session(session, name).await;
        if is_off && self.remote.active.is_some() {
            if let Some(back) = &mut self.remote.comes_back {
                back.is_warned = true;
            }
            self.notice(WARNING, NoticeLevel::Warning);
        }
    }

    /// Starts the bridge for this session. `name`: the one that the person gives it now.
    pub(super) async fn link_session(&mut self, session: String, name: Option<String>) {
        let paths = self.paths.clone();
        let read = tokio::task::spawn_blocking(move || ready(&paths, &session)).await;
        let ready = match read {
            Ok(Ok(ready)) => ready,
            Ok(Err(why)) => return self.not_connected(why),
            Err(_) => return,
        };
        if self.remote.again_server.as_ref().is_some_and(|server| *server != ready.server) {
            return self.tell_that_it_is_gone();
        }
        if let Some(name) = name {
            self.name_session(name, false).await;
        }
        self.link(ready);
    }

    pub(super) fn link(&mut self, ready: Ready) {
        if let Some(back) = &mut self.remote.comes_back {
            back.server = Some(ready.server.clone());
            back.failed = 0;
        }
        let hello = self.remote_hello(ready.reference);
        match Link::start(&ready.bridge, &ready.server, &hello) {
            Ok((link, events)) => self.remote_begins(link, events, ready.server, ready.takes_tools),
            Err(_) => self.not_connected(bridge::explain("cannot_start")),
        }
    }

    pub(super) fn remote_hello(&self, reference: String) -> Hello {
        let folder = self.paths.project_root.clone();
        Hello {
            reference,
            title: self.remote_title(&folder),
            folder,
            permission_mode: self.remote.users_mode().to_owned(),
            has_goal: self.remote.has_goal,
            images: self.view.steering_images_capable(),
        }
    }

    /// The name of the session. Without one, the folder and how the session began: several sessions can
    /// have the same folder.
    fn remote_title(&self, folder: &std::path::Path) -> String {
        if let Some(name) = self.state.session_name() {
            return name.to_owned();
        }
        let folder = folder.file_name().unwrap_or_default().to_string_lossy();
        let first = self.state.transcript.blocks().iter().find_map(|block| match block {
            Block::User { text, .. } => text.lines().find(|line| !line.trim().is_empty()),
            _ => None,
        });
        let title = first.map_or_else(|| folder.to_string(), |first| format!("{folder}: {}", first.trim()));
        title.chars().filter(|letter| !letter.is_control()).take(TITLE_CHARS).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::serve::tests::{app_with, notices, warnings, Harness};
    use crate::local::AccessMode;

    /// A session whose user has these settings.
    fn session(settings: Value, mode: &'static str) -> (tempfile::TempDir, Harness) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().join("shop")).with_user_root(dir.path().join("user"));
        std::fs::create_dir_all(&paths.user_root).unwrap();
        std::fs::write(paths.settings(), settings.to_string()).unwrap();
        let mut harness = app_with(AccessMode::TrustedLocal, move |method, _| match method {
            "session/getState" => crate::app::remote::tests::snapshot(mode),
            _ => json!({ "ok": true }),
        });
        harness.app.paths = paths;
        (dir, harness)
    }

    /// A program that is there and is no bridge.
    fn with_program(server: Option<&str>) -> Value {
        json!({ "remote": { "bridgePath": std::env::current_exe().unwrap(), "server": server } })
    }

    fn last(app: &App) -> String {
        notices(app).last().cloned().unwrap_or_default()
    }

    #[test]
    fn the_words_of_setup() {
        let server = Some("https://chat.example.com".to_owned());
        assert_eq!(setup_words(""), Ok((None, None)));
        assert_eq!(setup_words("https://chat.example.com/"), Ok((server.clone(), None)));
        assert_eq!(setup_words("--code abc https://chat.example.com"), Ok((server, Some("abc".to_owned()))));
        assert_eq!(setup_words("--code"), Ok((None, Some(String::new()))));
        for bad in ["http://chat.example.com", "--force", "https://a.example https://b.example"] {
            assert!(setup_words(bad).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn nothing_starts_without_a_server_or_a_bridge() {
        let (_dir, mut harness) = session(json!({}), "default");
        harness.app.cmd_remote_control("").await;
        assert!(last(&harness.app).contains("/remote-setup https://"));

        let missing = json!({ "remote": { "server": "https://chat.example.com", "bridgePath": "C:/none/bridge.exe" } });
        let (_dir, mut harness) = session(missing, "default");
        harness.app.cmd_remote_control("").await;
        assert!(last(&harness.app).contains("There is no program at"), "{}", last(&harness.app));
    }

    #[tokio::test]
    async fn without_approvals_it_connects_at_once_with_one_warning() {
        for (mode, has_goal) in [("bypassPermissions", false), ("default", true)] {
            for args in ["", "yes", "--session-requests yolo"] {
                let (_dir, mut harness) = session(with_program(Some("https://chat.example.com")), mode);
                harness.app.remote.has_goal = has_goal;
                harness.app.cmd_remote_control(args).await;
                assert_eq!(harness.app.remote_status(), Some("remote: connecting"), "{mode} {args}");
                let warned = warnings(&harness.app);
                assert_eq!(warned.len(), 1, "{warned:?}");
                assert!(warned[0].starts_with("Approvals are off in this session."), "{warned:?}");
                assert!(!warned[0].contains('\n'));
            }
        }
    }

    #[tokio::test]
    async fn the_state_names_the_session_its_own_mode_and_the_requests() {
        for (mode, own) in [
            ("default", "ask"), ("acceptEdits", "accept edits"), ("plan", "plan"), ("bypassPermissions", "yolo"),
        ] {
            let (_dir, mut harness) = session(with_program(Some("https://chat.example.com")), mode);
            harness.app.cmd_remote_control("").await;
            harness.app.cmd_remote_control("").await;
            let state = last(&harness.app);
            let lines: Vec<&str> = state.lines().collect();
            let own = format!("Your requests: {own}");
            assert_eq!(lines[..4], ["remote: connecting", "Name: shop", &own, "Session requests: automatic"], "{state}");
        }
        let (_dir, mut harness) = session(with_program(Some("https://chat.example.com")), "default");
        harness.app.remote.has_goal = true;
        harness.app.cmd_remote_control("").await;
        harness.app.cmd_remote_control("").await;
        assert!(last(&harness.app).contains("Your requests: yolo (a goal is set)"));
    }

    #[tokio::test]
    async fn the_value_changes_live_and_ends_with_the_connection() {
        let (_dir, mut harness) = session(with_program(Some("https://chat.example.com")), "default");
        let app = &mut harness.app;
        app.cmd_remote_control("--session-requests refuse").await;
        let run = app.remote.active.as_ref().unwrap().run;
        for (args, value) in [("", "refuse"), ("--session-requests yolo", "yolo"), ("--session-requests auto", "automatic"), ("yes --session-requests ask", "ask")] {
            app.cmd_remote_control(args).await;
            app.cmd_remote_control("").await;
            assert!(last(app).contains(&format!("Session requests: {value}")), "{}", last(app));
        }
        assert_eq!(app.remote.active.as_ref().unwrap().run, run, "it was not connected again");
        // A bridge that is started again belongs to the same connection.
        app.on_link_event(LinkEvent::Ended { code: None });
        app.remote_step().await;
        app.cmd_remote_control("").await;
        assert!(last(app).contains("Session requests: ask"));
        app.cmd_remote_control("off").await;
        app.cmd_remote_control("").await;
        app.cmd_remote_control("").await;
        assert!(last(app).contains("Session requests: automatic"), "{}", last(app));
        // And with another session.
        app.cmd_remote_control("--session-requests yolo").await;
        app.state.session_id = Some("s2".into());
        app.remote_step().await;
        app.cmd_remote_control("").await;
        app.cmd_remote_control("").await;
        assert!(last(app).contains("Session requests: automatic"), "{}", last(app));
    }

    #[tokio::test]
    async fn a_wrong_word_changes_nothing() {
        for args in [
            "--session-requests", "--session-requests all", "--session-requests automatic", "on", "off --session-requests yolo",
            "--session-requests yolo --session-requests ask", "--session-request yolo", "off --name Shop",
            "--name \"Shop", "--name \"Shop\" two", "--name Shop --name Two", "--name Shop --session-request yolo",
        ] {
            let (_dir, mut harness) = session(with_program(Some("https://chat.example.com")), "default");
            harness.app.cmd_remote_control(args).await;
            let usage = "Usage: /remote-control [off] [--name \"Name\"] [--session-requests auto|ask|yolo|refuse]";
            assert_eq!(last(&harness.app), usage, "{args}");
            assert!(harness.app.remote_status().is_none());
        }
    }

    #[tokio::test]
    async fn a_name_goes_with_the_other_words_in_each_order() {
        for (args, name, value) in [
            ("--name \"Release notes\"", "Release notes", "automatic"),
            ("--name Release   notes", "Release notes", "automatic"),
            ("--name \"Fix --now\" --session-requests yolo", "Fix --now", "yolo"),
            ("--session-requests ask --name Fix - the -- cart", "Fix - the -- cart", "ask"),
            ("yes --name Release notes --session-requests refuse", "Release notes", "refuse"),
        ] {
            let (_dir, mut harness) = session(with_program(Some("https://chat.example.com")), "default");
            harness.app.state.named = Some(("s1".into(), "Old".into()));
            harness.app.cmd_remote_control(args).await;
            assert_eq!(harness.app.state.session_name(), Some(name), "{args}");
            harness.app.cmd_remote_control("").await;
            let state = last(&harness.app);
            assert!(state.contains(&format!("\nName: {name}\n")), "{state}");
            assert!(state.contains(&format!("Session requests: {value}")), "{state}");
        }
    }

    #[tokio::test]
    async fn a_session_that_does_not_connect_gets_no_name() {
        let (_dir, mut harness) = session(json!({}), "default");
        harness.app.cmd_remote_control("--name Shop").await;
        assert!(last(&harness.app).contains("/remote-setup https://"));
        assert_eq!(harness.app.state.session_name(), None);
        assert!(!harness.calls.lock().unwrap().contains(&"session/setName".to_owned()));
    }

    #[tokio::test]
    async fn no_file_sets_the_value() {
        let mut settings = with_program(Some("https://chat.example.com"));
        for key in ["sessionRequests", "runSessionRequests", "session-requests", "name", "sessionName", "title"] {
            settings["remote"][key] = json!("yolo");
        }
        settings["name"] = json!("yolo");
        let (_dir, mut harness) = session(settings.clone(), "default");
        let project = harness.app.paths.project_root.join(".coda");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("settings.json"), settings.to_string()).unwrap();
        harness.app.cmd_remote_control("").await;
        harness.app.cmd_remote_control("").await;
        assert!(last(&harness.app).contains("Session requests: automatic"));
        assert_eq!(harness.app.state.session_name(), None);
    }

    #[tokio::test]
    async fn the_user_turns_the_tools_off_and_a_project_cannot() {
        for (is_users, takes_tools) in [(true, false), (false, true)] {
            let mut settings = with_program(Some("https://chat.example.com"));
            let off = json!({ "remote": { "tools": false } });
            if is_users {
                settings["remote"]["tools"] = json!(false);
            }
            let (_dir, mut harness) = session(settings, "default");
            let project = harness.app.paths.project_root.join(".coda");
            std::fs::create_dir_all(&project).unwrap();
            std::fs::write(project.join("settings.json"), if is_users { json!({}) } else { off }.to_string()).unwrap();
            harness.app.cmd_remote_control("").await;
            assert_eq!(harness.app.remote.active.as_ref().unwrap().takes_tools, takes_tools);
        }
    }

    #[tokio::test]
    async fn the_status_line_and_off() {
        let (_dir, mut harness) = session(with_program(Some("https://chat.example.com")), "default");
        harness.app.cmd_remote_control("").await;
        assert_eq!(harness.app.state.remote, Some("remote: connecting"));
        harness.app.cmd_remote_control("").await;
        assert!(last(&harness.app).starts_with("remote: connecting\n"));
        harness.app.cmd_remote_control("off").await;
        assert_eq!(harness.app.state.remote, None);
        assert!(last(&harness.app).starts_with("Remote control is off."));
    }

    #[tokio::test]
    async fn a_bridge_that_dies_is_started_again_once() {
        let (_dir, mut harness) = session(with_program(Some("https://chat.example.com")), "default");
        let app = &mut harness.app;
        app.cmd_remote_control("").await;
        let first = app.remote.active.as_ref().unwrap().run;
        app.on_link_event(LinkEvent::Ended { code: None });
        crate::app::remote::tests::tries(app).await;
        assert_eq!(app.remote.active.as_ref().unwrap().run, first + 1);
        assert!(notices(app).is_empty(), "{:?}", notices(app));
        app.on_link_event(LinkEvent::Ended { code: None });
        app.remote_step().await;
        assert!(app.remote_status().is_none());
        assert!(last(app).contains("This session goes on."));

        // With a reason, another start would end in the same way.
        app.cmd_remote_control("").await;
        app.on_link_event(LinkEvent::Ended { code: Some("not_connected".into()) });
        app.remote_step().await;
        assert!(app.remote_status().is_none());
        assert_eq!(last(app), "This computer isn't connected. Run /remote-setup.");
    }

    #[tokio::test]
    async fn the_key_is_shown_while_the_computer_waits() {
        let (_dir, mut harness) = session(json!({}), "default");
        harness.app.on_remote_event(RemoteEvent { run: 0, what: Happened::Approve("abc-key".into()) });
        assert!(last(&harness.app).ends_with("this key there: abc-key"));
    }

    #[tokio::test]
    async fn only_the_users_setting_connects_a_session_by_itself() {
        let mut settings = with_program(Some("https://chat.example.com"));
        let (_dir, mut harness) = session(settings.clone(), "default");
        harness.app.remote_connects_by_itself().await;
        assert!(harness.app.remote_status().is_none() && notices(&harness.app).is_empty());
        settings["remote"]["autoConnect"] = json!(true);
        let (_dir, mut harness) = session(settings.clone(), "default");
        harness.app.remote_connects_by_itself().await;
        assert!(harness.app.remote_status().is_some());
        // Not even then without approvals.
        let (_dir, mut harness) = session(settings, "bypassPermissions");
        harness.app.remote_connects_by_itself().await;
        assert!(harness.app.remote_status().is_none());
        assert!(last(&harness.app).contains("did not connect by itself. Run /remote-control"), "{}", last(&harness.app));
    }

    #[tokio::test]
    async fn the_address_is_kept_once_it_worked() {
        let (_dir, mut harness) = session(with_program(None), "default");
        harness.app.cmd_remote_setup("https://chat.example.com").await;
        harness.app.cmd_remote_setup("https://chat.example.com").await;
        assert!(last(&harness.app).contains("still runs"));
        let server = |app: &App| RemoteSettings::of(&Settings::load(&app.paths).unwrap()).server;
        let refused = Err(Refusal("timed_out".to_owned()));
        harness.app.on_remote_computer(Job::Setup, "https://chat.example.com".into(), refused);
        harness.app.remote_step().await;
        assert_eq!(server(&harness.app), None);
        let computer = Computer { connected: true, name: Some("DESK".into()), thumbprint: Some("abcdefghijklmnop".into()) };
        harness.app.on_remote_computer(Job::Setup, "https://chat.example.com".into(), Ok(computer));
        harness.app.remote_step().await;
        assert_eq!(server(&harness.app).as_deref(), Some("https://chat.example.com"));
        assert!(last(&harness.app).starts_with("DESK is connected to https://chat.example.com (key abcdefghijkl…)"));
    }

    #[tokio::test]
    async fn cleaning_asks_first_and_ends_this_sessions_remote_control() {
        let (_dir, mut harness) = session(with_program(Some("https://chat.example.com")), "default");
        harness.app.cmd_remote_control("").await;
        harness.app.cmd_remote_clean("").await;
        assert!(last(&harness.app).contains("/remote-clean yes"));
        assert!(harness.app.remote_status().is_some() && harness.app.remote.job.is_none());
        harness.app.cmd_remote_clean("yes").await;
        assert!(harness.app.remote_status().is_none());
        assert_eq!(harness.app.remote.job, Some(Job::Clean));
    }

    #[tokio::test]
    async fn the_title_names_the_folder_and_the_first_prompt() {
        let (_dir, mut harness) = session(json!({}), "default");
        let folder = std::path::Path::new("/work/shop");
        assert_eq!(harness.app.remote_title(folder), "shop");
        harness.app.apply(UiEvent::Submitted { text: format!("\nFix the cart\nplease{}", "x".repeat(99)) });
        assert_eq!(harness.app.remote_title(folder), "shop: Fix the cart");
    }
}
