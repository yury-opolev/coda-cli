//! What the engine says before it answers `initialize` must reach the terminal: the real front-end, under a
//! real console host (ConPTY), with the real engine. A rule with a mistake and a server that cannot start are
//! told of once for each start of the engine.
#![cfg(windows)]

coda_test_home::guard!();

#[path = "support/conpty.rs"]
mod conpty;
mod support;

use std::time::Duration;

use conpty::{Pty, HELPER_ENV, SERIAL};

/// Not a test of its own: the console helper the screen reader runs.
#[test]
fn console_helper() {
    if let Ok(mode) = std::env::var(HELPER_ENV) {
        conpty::helper_main(&mode);
    }
}

struct Terminal(Pty);

impl Terminal {
    fn start(sandbox: &support::Sandbox, endpoint: &str, args: &str) -> Self {
        let command_line = format!(
            "\"{}\" {args} --engine-arg=--api-key --engine-arg=sk-fixture-not-a-real-key --engine-arg=--endpoint --engine-arg={endpoint}",
            support::coda_exe().display()
        );
        let home = sandbox.home.path().display().to_string();
        let removed = support::scrubbed_env_vars();
        let mut env: Vec<(&str, String)> = removed.iter().map(|name| (name.as_str(), String::new())).collect();
        env.extend([("CODA_HOME", home.clone()), ("CODA_USER_MCP_DIR", home), ("CODA_DISABLE_PROJECT_MCP", String::new())]);
        Self(Pty::spawn(&command_line, &env, Some(sandbox.cwd.path()), 150, 50))
    }

    fn wait(&self, what: &str, check: impl Fn(&str) -> bool) -> String {
        let text = |screen: &[String]| screen.join("\n");
        match self.0.wait_for_screen(Duration::from_secs(90), |screen| check(&text(screen))) {
            Ok(screen) => text(&screen),
            Err(screen) => panic!("{what}\n{}", text(&screen)),
        }
    }

    fn enters(&self, text: &str) {
        self.0.send(format!("\x1b[200~{text}\x1b[201~").as_bytes());
        std::thread::sleep(Duration::from_millis(300));
        self.0.send(b"\x1b[13;28;13;1;0;1_\x1b[13;28;13;0;0;1_");
    }

    /// Both lines are there, and once.
    fn warns_once(&self, when: &str) {
        self.wait(&format!("{when}: no warning"), |screen| count(screen, RULE) > 0 && count(screen, SERVER) > 0);
        // What comes twice comes soon after the first.
        std::thread::sleep(Duration::from_secs(2));
        let screen = self.wait("not ready", is_ready);
        assert_eq!((count(&screen, RULE), count(&screen, SERVER)), (1, 1), "{when}\n{screen}");
    }

    fn ends(self) {
        for _ in 0..2 {
            self.0.send(b"\x1b[67;46;3;1;8;1_\x1b[67;46;3;0;8;1_");
            std::thread::sleep(Duration::from_millis(300));
        }
        assert!(self.0.wait_exit(Duration::from_secs(30)).is_some(), "coda did not exit");
    }
}

const RULE: &str = "no_such_tool";
const SERVER: &str = "MCPserver'broken-fixture'";

/// A long line is wrapped, so the spaces do not count.
fn count(screen: &str, text: &str) -> usize {
    screen.split_whitespace().collect::<String>().matches(text).count()
}

fn is_ready(screen: &str) -> bool {
    screen.lines().any(|row| row.trim_start().starts_with("ready"))
}

#[test]
fn each_start_of_the_engine_warns_once_about_a_wrong_rule_and_a_broken_server() {
    if std::env::var(HELPER_ENV).is_ok() {
        return;
    }
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
    // It answers the questions for the models in the same way, and they do not matter.
    let replies = vec![support::text_turn("FIXTURE-REPLY"); 20];
    let provider = runtime.block_on(support::scripted_provider(replies));
    let sandbox = support::Sandbox::new();
    let settings = sandbox.home.path().join(".coda");
    std::fs::create_dir_all(&settings).unwrap();
    std::fs::write(settings.join("settings.json"), r#"{"permissions":{"deny":["no_such_tool"]}}"#).unwrap();
    let servers = r#"{"mcpServers":{"broken-fixture":{"command":"no-such-program-for-coda-tests"}}}"#;
    std::fs::write(sandbox.cwd.path().join(".mcp.json"), servers).unwrap();

    let terminal = Terminal::start(&sandbox, &provider.endpoint, "");
    terminal.warns_once("at the start");
    terminal.enters("hello");
    terminal.wait("no reply", |screen| screen.contains("FIXTURE-REPLY") && is_ready(screen));
    terminal.warns_once("after a turn");
    terminal.enters("/plugin reload");
    terminal.wait("no reload", |screen| screen.contains("Reloaded; the new engine"));
    terminal.warns_once("after /plugin reload");
    let sessions = sandbox.cwd.path().join(".coda").join("sessions");
    let ids = std::fs::read_dir(sessions).unwrap().filter_map(|file| {
        let path = file.unwrap().path();
        path.extension().is_some_and(|end| end == "json").then(|| path.file_stem().unwrap().to_string_lossy().into_owned())
    });
    let id = ids.min_by_key(String::len).expect("a saved session");
    terminal.enters(&format!("/resume {id}"));
    terminal.wait("no resume", |screen| screen.contains(&format!("Resumed session {id}")));
    terminal.warns_once("after /resume");
    terminal.ends();

    let terminal = Terminal::start(&sandbox, &provider.endpoint, "--continue");
    terminal.wait("no history", |screen| screen.contains("FIXTURE-REPLY"));
    terminal.warns_once("after --continue");
    terminal.ends();
}
