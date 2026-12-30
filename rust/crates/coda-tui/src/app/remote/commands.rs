//! `/remote-setup`, `/remote-control` and `/remote-clean`.

use std::path::PathBuf;

use coda_client::EngineCommand;
use coda_proto::state::StateSnapshot;
use tokio::task::JoinHandle;

use super::*;
use crate::config::{ConfigError, Paths, Settings};
use crate::remote::bridge::{computer, find, Computer, ComputerCommand, Refusal};
use crate::remote::link::Hello;
use crate::remote::settings::server_address;
use crate::app::restart::RestartKind;
use crate::remote::tools::engine_with_tools;
use crate::remote::RemoteSettings;
use crate::transcript::Block;

/// How long a bridge may need to sign out.
const SIGN_OUT_WAIT: Duration = Duration::from_secs(15);
const TITLE_CHARS: usize = 60;

const NO_SERVER: &str = "Remote control needs your push-messenger server once: /remote-setup https://chat.example.com";
const TRUST: &str = "Approvals are off in this session. Whoever controls your push-messenger account could run commands \
                     on this computer. To connect it all the same, run /remote-control yes.";
const CLEAN: &str = "This disconnects the computer from push-messenger, ends remote control of all its sessions and \
                     deletes its key. The next connection starts with new chats. To do it, run /remote-clean yes.";
const CODE: &str = "Make a code in push-messenger, then run /remote-setup --code <code>.";

const TOOLS: &str = "This session cannot see your other sessions or write to them yet. That needs a restart of the \
                     engine, which keeps the conversation: /remote-control tools";

/// A command about the computer that runs beside the event loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Job {
    Setup,
    Clean,
}

/// What the start of remote control needs from the disk.
struct Ready {
    server: String,
    bridge: PathBuf,
    reference: String,
}

/// Reads the settings, and keeps the random value of the first start.
fn ready(paths: &Paths, session: &str) -> Result<Ready, String> {
    let mut settings = Settings::load(paths).map_err(unreadable)?;
    let mut remote = RemoteSettings::of(&settings);
    let server = remote.server.clone().ok_or(NO_SERVER)?;
    let bridge = find(&remote)?;
    let reference = remote.reference(&mut settings, session);
    settings.save().map_err(unreadable)?;
    Ok(Ready { server, bridge, reference })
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
        // The bridge of this session holds its files until it has signed out.
        let gone = self.remote.active.take().and_then(|active| active.link.end());
        self.remote_shows();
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
            let result = computer(&bridge, &server, command).await;
            let _ = tx.send(RemoteEvent { run: 0, what: Happened::Computer { job, server, result } });
        });
    }

    pub(super) fn on_remote_computer(&mut self, job: Job, server: String, result: Result<Computer, Refusal>) {
        self.remote.job = None;
        match (job, result) {
            (_, Err(Refusal(code))) => self.notice(bridge::explain(&code), NoticeLevel::Warning),
            (Job::Clean, Ok(_)) => {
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
        match (args.trim(), self.remote_status()) {
            ("off", None) => self.notice("Remote control is off.", NoticeLevel::Info),
            ("off", Some(_)) => {
                self.remote_ends();
                let text = "Remote control is off. This session goes on here; its chat stays in push-messenger.";
                self.notice(text, NoticeLevel::Info);
            }
            ("" | "yes", Some(state)) => {
                let text = format!("{state}. Run /remote-control off to end it.");
                self.notice(text, NoticeLevel::Info);
            }
            ("tools", _) => self.restart_with_tools(),
            ("", None) => self.start_remote(false).await,
            ("yes", None) => self.start_remote(true).await,
            _ => self.notice("Usage: /remote-control [off | tools]", NoticeLevel::Warning),
        }
    }

    fn offered_tools(&self) -> Option<&Value> {
        self.remote.active.as_ref()?.tools.as_ref()
    }

    /// Says once for each start of the bridge that the engine has no working tools.
    pub(super) fn offer_tools(&mut self) {
        if self.offered_tools() != self.remote.engine_tools.as_ref() {
            self.notice(TOOLS, NoticeLevel::Info);
        }
    }

    fn restart_with_tools(&mut self) {
        let session = self.remote.active.as_ref().map(|active| active.session.clone());
        let Some(session) = session.filter(|_| self.offered_tools().is_some()) else {
            let text = "There are no tools yet. Run /remote-control, and wait until it is online.";
            return self.notice(text, NoticeLevel::Info);
        };
        if self.offered_tools() == self.remote.engine_tools.as_ref() {
            return self.notice("This session has the tools already.", NoticeLevel::Info);
        }
        self.remote.wants_tools = self.start_restart(RestartKind::Tools, session) || self.remote.wants_tools;
    }

    /// The engine of a restart, and the tools that it gets; `None`: no restart, and the user knows
    /// why.
    pub(in crate::app) fn engine_for_restart(&mut self, kind: RestartKind) -> Option<(EngineCommand, Option<Value>)> {
        let plain = (self.engine_command.clone(), None);
        let is_wanted = self.remote.wants_tools || kind == RestartKind::Tools;
        let Some(tools) = self.offered_tools().filter(|_| is_wanted).cloned() else { return Some(plain) };
        match engine_with_tools(&self.paths, &self.engine_command, &tools) {
            Ok(command) => Some((command, Some(tools))),
            Err(why) => {
                self.notice(format!("The engine cannot have push-messenger's tools. {why}"), NoticeLevel::Warning);
                (kind != RestartKind::Tools).then_some(plain)
            }
        }
    }

    pub(in crate::app) fn remote_has_tools(&mut self, kind: RestartKind, tools: Option<Value>) {
        // A sign-in that came between can have stopped the new engine.
        if self.restarted.is_none() {
            return;
        }
        self.remote.engine_tools = tools;
        if kind == RestartKind::Tools {
            self.notice("This session can now see your other sessions and write to them.", NoticeLevel::Info);
        }
    }

    /// For a new session, when the user's settings ask for it.
    pub(in crate::app) async fn remote_connects_by_itself(&mut self) {
        let paths = self.paths.clone();
        let read = move || Settings::load(&paths).is_ok_and(|settings| RemoteSettings::of(&settings).auto_connect);
        if self.engine_connected && tokio::task::spawn_blocking(read).await.unwrap_or(false) {
            self.start_remote(false).await;
        }
    }

    async fn start_remote(&mut self, is_confirmed: bool) {
        if !self.require_engine("/remote-control") {
            return;
        }
        // The engine says what holds now; what was seen last can be old.
        match self.ask::<StateSnapshot>(method::GET_STATE, Some(json!({}))).await {
            Ok(state) if self.remote.lent.is_none() => self.remote.mode = Some(state.config.next.permission_mode),
            Ok(_) => {}
            Err(error) => {
                let text = format!("The engine did not say how approvals are set, so nothing was connected: {error}");
                return self.notice(text, NoticeLevel::Warning);
            }
        }
        if self.remote.approvals_are_off() && !is_confirmed {
            return self.notice(TRUST, NoticeLevel::Warning);
        }
        let Some(session) = self.state.session_id.clone().filter(|id| !id.is_empty()) else {
            return self.notice("This session has no id yet. Try again in a moment.", NoticeLevel::Warning);
        };
        self.remote.restarts = 1;
        self.link_session(session).await;
    }

    /// Starts the bridge for this session.
    pub(super) async fn link_session(&mut self, session: String) {
        let paths = self.paths.clone();
        let read = tokio::task::spawn_blocking(move || ready(&paths, &session)).await;
        let ready = match read {
            Ok(Ok(ready)) => ready,
            Ok(Err(why)) => return self.notice(why, NoticeLevel::Warning),
            Err(_) => return,
        };
        let folder = self.paths.project_root.clone();
        let hello = Hello {
            reference: ready.reference,
            title: self.remote_title(&folder),
            folder,
            permission_mode: self.remote.users_mode().to_owned(),
            has_goal: self.remote.has_goal,
            images: self.view.steering_images_capable(),
        };
        match Link::start(&ready.bridge, &ready.server, &hello) {
            Ok((link, events)) => self.remote_begins(link, events),
            Err(_) => self.notice(bridge::explain("cannot_start"), NoticeLevel::Warning),
        }
    }

    /// The folder and how the session began: several sessions can have the same folder.
    fn remote_title(&self, folder: &std::path::Path) -> String {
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
    use crate::app::serve::tests::{app_with, notices, Harness};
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
    async fn nothing_starts_without_a_server_a_bridge_or_a_yes() {
        let (_dir, mut harness) = session(json!({}), "default");
        harness.app.cmd_remote_control("").await;
        assert!(last(&harness.app).contains("/remote-setup https://"));

        let missing = json!({ "remote": { "server": "https://chat.example.com", "bridgePath": "C:/none/bridge.exe" } });
        let (_dir, mut harness) = session(missing, "default");
        harness.app.cmd_remote_control("").await;
        assert!(last(&harness.app).contains("There is no program at"), "{}", last(&harness.app));

        for (mode, has_goal) in [("bypassPermissions", false), ("default", true)] {
            let (_dir, mut harness) = session(with_program(Some("https://chat.example.com")), mode);
            harness.app.remote.has_goal = has_goal;
            harness.app.cmd_remote_control("").await;
            assert!(last(&harness.app).contains("/remote-control yes"), "{mode}");
            assert!(harness.app.remote_status().is_none());
            harness.app.cmd_remote_control("yes").await;
            assert_eq!(harness.app.remote_status(), Some("remote: connecting"));
        }
    }

    #[tokio::test]
    async fn the_status_line_and_off() {
        let (_dir, mut harness) = session(with_program(Some("https://chat.example.com")), "default");
        harness.app.cmd_remote_control("").await;
        assert_eq!(harness.app.state.remote, Some("remote: connecting"));
        harness.app.cmd_remote_control("").await;
        assert!(last(&harness.app).starts_with("remote: connecting."));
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
        app.remote_step().await;
        assert_eq!(app.remote.active.as_ref().unwrap().run, first + 1);
        assert!(notices(app).is_empty(), "{:?}", notices(app));
        app.on_link_event(LinkEvent::Ended { code: None });
        app.remote_step().await;
        assert!(app.remote_status().is_none());
        assert!(last(app).contains("This session goes on."));

        // With a reason, another start would end in the same way.
        app.cmd_remote_control("").await;
        app.on_link_event(LinkEvent::Ended { code: Some("session_in_use".into()) });
        app.remote_step().await;
        assert!(app.remote_status().is_none());
        assert_eq!(last(app), "This session is already open in another terminal.");
    }

    #[tokio::test]
    async fn the_tools_come_with_a_restart_that_the_user_asks_for() {
        use std::sync::{Arc, Mutex};
        let (_dir, mut harness) = session(with_program(Some("https://chat.example.com")), "default");
        let app = &mut harness.app;
        let started = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&started);
        app.restart_boot = Arc::new(move |command, _, _, _| {
            seen.lock().unwrap().push(command.env.clone());
            Box::pin(std::future::pending())
        });
        app.cmd_remote_control("tools").await;
        assert!(last(app).starts_with("There are no tools yet."));
        app.cmd_remote_control("").await;
        let tools = json!({ "name": "push", "command": "b", "args": [], "env": { "TOKEN": "t1" } });
        app.on_link_event(LinkEvent::Tools(tools.clone()));
        assert!(last(app).contains("/remote-control tools") && app.restart.is_none());

        // Another restart does not bring them: the user did not agree.
        let (command, without) = app.engine_for_restart(RestartKind::Reload).unwrap();
        assert!(without.is_none() && command.env.is_empty());

        app.cmd_remote_control("tools").await;
        assert_eq!(app.restart.as_ref().map(|restart| restart.kind), Some(RestartKind::Tools));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(started.lock().unwrap()[0].contains(&("CODA_REMOTE_TOKEN".into(), "t1".into())));
        assert!(app.engine_command.env.is_empty());
        let (_, with) = app.engine_for_restart(RestartKind::Reload).unwrap();
        assert_eq!(with, Some(tools));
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
