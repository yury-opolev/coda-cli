//! A session that was connected to push-messenger connects again when Coda resumes it.
//!
//! The real `coda` runs under a real console host (ConPTY) with a PowerShell script in the place of
//! `push-agent-bridge`. The script is "online" at once. Like the server, it gives a session's place to one
//! program only.
#![cfg(windows)]

coda_test_home::guard!();

#[path = "support/conpty.rs"]
mod conpty;
mod support;

use std::time::{Duration, Instant};

use conpty::{Pty, HELPER_ENV, SERIAL};
use serde_json::{json, Value};

const SERVER: &str = "https://chat.example.com";
const AGAIN: &str = "Connected to push-messenger again. Session requests: automatic. Run /remote-control off to disconnect.";
const OFF: &str = "Approvals are off in this session. Whoever controls your push-messenger account can run commands on \
                   this computer.";
const HELD: &str = "push-messenger still has this session in use: it is open elsewhere, or its last run is not \
                    released yet. Coda goes on trying for about two minutes.";

const BRIDGE: &str = r#"
$in = [Console]::OpenStandardInput(); $out = [Console]::OpenStandardOutput()
function Tell($message) {
    $body = [Text.Encoding]::UTF8.GetBytes(($message | ConvertTo-Json -Compress -Depth 9))
    $head = [Text.Encoding]::ASCII.GetBytes("Content-Length: $($body.Length)`r`n`r`n")
    $out.Write($head, 0, $head.Length); $out.Write($body, 0, $body.Length); $out.Flush()
}
function Hear {
    $head = ''
    while (-not $head.EndsWith("`r`n`r`n")) {
        $byte = $in.ReadByte(); if ($byte -lt 0) { return $null }
        $head += [char]$byte
    }
    $length = [int]([regex]::Match($head, 'Content-Length: (\d+)').Groups[1].Value)
    $body = New-Object byte[] $length; $read = 0
    while ($read -lt $length) { $read += $in.Read($body, $read, $length - $read) }
    [Text.Encoding]::UTF8.GetString($body) | ConvertFrom-Json
}
$hello = Hear
Add-Content -LiteralPath (Join-Path $PSScriptRoot 'hellos.txt') -Value $hello.params.sessionRef
Tell @{ jsonrpc = '2.0'; id = $hello.id; result = @{ protocolVersion = 1; features = @('title', 'sender', 'gate', 'delivery') } }
try { $place = [IO.File]::Open((Join-Path $PSScriptRoot ($hello.params.sessionRef + '.place')), 'OpenOrCreate', 'ReadWrite', 'None') }
catch {
    Tell @{ jsonrpc = '2.0'; method = 'attach/state'; params = @{ state = 'failed'; code = 'session_in_use' } }
    while ($null -ne (Hear)) { }
    exit 1
}
# The server needs a moment for a new device. The bridge then says what it says of a server that is away.
Tell @{ jsonrpc = '2.0'; method = 'attach/state'; params = @{ state = 'offline'; code = 'server_away' } }
Start-Sleep -Milliseconds 1500
Tell @{ jsonrpc = '2.0'; method = 'attach/state'; params = @{ state = 'online' } }
while ($null -ne (Hear)) { }
"#;

/// Not a test of its own: the console helper the screen reader runs.
#[test]
fn console_helper() {
    if let Ok(mode) = std::env::var(HELPER_ENV) {
        conpty::helper_main(&mode);
    }
}

const GONE: &str = "This session was disconnected from push-messenger meanwhile, or the server was changed, so it does not \
                    connect again.";
const WENT_ON: &str = "This session went on elsewhere, and this window does not have that part. So it is not \
                       connected here. Load it with /resume";

struct World {
    sandbox: support::Sandbox,
    bridge: tempfile::TempDir,
    endpoint: String,
}

impl World {
    fn new(endpoint: String) -> Self {
        let world = Self { sandbox: support::Sandbox::new(), bridge: tempfile::tempdir().unwrap(), endpoint };
        let folder = world.bridge.path();
        std::fs::write(folder.join("bridge.ps1"), BRIDGE).unwrap();
        let start = "@powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File \"%~dp0bridge.ps1\"\r\n";
        std::fs::write(folder.join("bridge.cmd"), start).unwrap();
        let settings = json!({ "remote": { "server": SERVER, "bridgePath": folder.join("bridge.cmd") } });
        std::fs::create_dir(world.profile()).unwrap();
        std::fs::write(world.profile().join("settings.json"), settings.to_string()).unwrap();
        world
    }

    fn profile(&self) -> std::path::PathBuf {
        self.sandbox.home.path().join(".coda")
    }

    fn env(&self) -> Vec<(String, String)> {
        let home = self.sandbox.home.path().display().to_string();
        let scrubbed = support::scrubbed_env_vars().into_iter().map(|name| (name, String::new()));
        [("CODA_HOME".to_owned(), home.clone()), ("CODA_USER_MCP_DIR".to_owned(), home)].into_iter().chain(scrubbed).collect()
    }

    fn engine(&self) -> String {
        format!("--engine-arg=--api-key --engine-arg=sk-fixture-not-a-real-key --engine-arg=--endpoint --engine-arg={}", self.endpoint)
    }

    fn coda(&self, args: &str) -> Coda {
        let line = format!("\"{}\" {args} {}", support::coda_exe().display(), self.engine());
        let env = self.env();
        let env: Vec<_> = env.iter().map(|(name, value)| (name.as_str(), value.clone())).collect();
        let coda = Coda(Pty::spawn(&line, &env, Some(self.sandbox.cwd.path()), 200, 40));
        coda.shows("ready");
        coda
    }

    /// The sessions that connect again.
    fn kept(&self) -> Vec<String> {
        let list = std::fs::read_to_string(self.profile().join("remote-sessions.json")).unwrap_or_default();
        let list: Value = serde_json::from_str(&list).unwrap_or_default();
        list[SERVER].as_object().map(|sessions| sessions.keys().cloned().collect()).unwrap_or_default()
    }

    fn hellos(&self) -> usize {
        std::fs::read_to_string(self.bridge.path().join("hellos.txt")).unwrap_or_default().lines().count()
    }
}

struct Coda(Pty);

impl Coda {
    /// The rows as one text: a long line goes over several of them.
    fn text(screen: &[String]) -> String {
        screen.join(" ").split_whitespace().collect::<Vec<_>>().join(" ")
    }

    fn shows(&self, text: &str) -> String {
        match self.0.wait_for_screen(Duration::from_secs(90), |screen| Self::text(screen).contains(text)) {
            Ok(screen) => Self::text(&screen),
            Err(screen) => panic!("not shown: {text}\n{}", screen.join("\n")),
        }
    }

    fn says(&self, text: &str) {
        self.0.send(format!("\x1b[200~{text}\x1b[201~").as_bytes());
        std::thread::sleep(Duration::from_millis(300));
        self.0.send(b"\x1b[13;28;13;1;0;1_\x1b[13;28;13;0;0;1_");
    }

    fn closes(self) {
        self.says("/exit");
        assert_eq!(self.0.wait_exit(Duration::from_secs(30)), Some(0));
    }
}

/// A session that waits for its place in the chat: a program that does not know the lock of a session has it,
/// as an older Coda does.
fn waits(world: &World) -> (Coda, std::fs::File, String) {
    let first = world.coda("");
    first.says("hello");
    first.shows("FIXTURE-REPLY");
    first.says("/remote-control");
    first.shows("remote: online");
    let deadline = Instant::now() + Duration::from_secs(10);
    while world.kept().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let [session] = world.kept().try_into().unwrap();
    first.closes();
    let hellos = std::fs::read_to_string(world.bridge.path().join("hellos.txt")).unwrap();
    let place = world.bridge.path().join(format!("{}.place", hellos.lines().last().unwrap().trim_start_matches('\u{feff}')));
    let place = loop {
        use std::os::windows::fs::OpenOptionsExt;
        // The bridge of the first window needs a moment to end.
        match std::fs::OpenOptions::new().read(true).share_mode(0).open(&place) {
            Ok(place) => break place,
            Err(error) => assert!(Instant::now() < deadline + Duration::from_secs(20), "{error}"),
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let window = world.coda(&format!("--resume {session}"));
    window.shows(HELD);
    (window, place, session)
}

#[test]
fn what_an_older_coda_does_meanwhile_counts_for_the_window_that_waits() {
    if std::env::var(HELPER_ENV).is_ok() {
        return;
    }
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
    let provider = runtime.block_on(support::scripted_provider(vec![support::text_turn("FIXTURE-REPLY"); 50]));

    // It disconnects the session.
    let world = World::new(provider.endpoint.clone());
    let (window, place, _) = waits(&world);
    std::fs::write(world.profile().join("remote-sessions.json"), "{}").unwrap();
    drop(place);
    window.shows(GONE);
    assert!(world.kept().is_empty());
    let hellos = world.hellos();
    std::thread::sleep(Duration::from_secs(12));
    assert_eq!(world.hellos(), hellos, "nobody tries any more");
    drop(window);

    // It goes on with the session.
    let world = World::new(provider.endpoint.clone());
    let (window, place, session) = waits(&world);
    let file = world.sandbox.cwd.path().join(".coda").join("sessions").join(format!("{session}.json"));
    let saved = std::fs::read_to_string(&file).unwrap();
    assert!(saved.contains("\"hello\""), "{saved}");
    std::fs::write(&file, saved.replace("\"hello\"", "\"MORE-WORK\"")).unwrap();
    drop(place);
    window.shows(WENT_ON);
    window.says(&format!("/resume {session}"));
    let text = window.shows(AGAIN);
    assert!(text.contains("MORE-WORK"), "{text}");
    drop(window);
    assert!(std::fs::read_to_string(file).unwrap().contains("MORE-WORK"));
}

#[test]
fn only_a_resumed_session_connects_again_and_only_until_off() {
    if std::env::var(HELPER_ENV).is_ok() {
        return;
    }
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
    // It answers each request in the same way, also the one for the models.
    let turns = vec![support::text_turn("FIXTURE-REPLY"); 50];
    let provider = runtime.block_on(support::scripted_provider(turns));
    let world = World::new(provider.endpoint.clone());

    let first = world.coda("");
    first.says("hello");
    first.shows("FIXTURE-REPLY");
    first.says("/remote-control");
    first.shows("remote: online");
    let deadline = Instant::now() + Duration::from_secs(10);
    while world.kept().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let [session] = world.kept().try_into().unwrap();
    first.closes();

    let again = world.coda("--continue");
    let text = again.shows(AGAIN);
    assert!(!text.contains(OFF), "{text}");
    assert!(!text.contains("cannot be reached"), "{text}");
    // Killed, as in a crash.
    drop(again);
    assert_eq!(world.kept(), [session.as_str()]);

    let yolo = world.coda(&format!("--resume {session} --yolo"));
    yolo.shows(&format!("{AGAIN} {OFF}"));

    yolo.closes();
    let second = world.coda(&format!("--resume {session}"));
    second.shows(AGAIN);
    drop(second);

    let hellos = world.hellos();
    for args in ["", "--yolo", &format!("--fork {session}")] {
        let new = world.coda(args);
        new.says("/status");
        std::thread::sleep(Duration::from_secs(2));
        let text = Coda::text(&new.0.screen());
        assert!(!text.contains("remote:") && !text.contains("push-messenger"), "{args}: {text}");
        drop(new);
    }
    let mut command = std::process::Command::new(support::coda_exe());
    command.args(["run", "-p", "hello", "--resume", &session]).current_dir(world.sandbox.cwd.path());
    for (name, value) in world.env() {
        if value.is_empty() { command.env_remove(name) } else { command.env(name, value) };
    }
    command.env("CODA_SERVE_API_KEY", "sk-fixture-not-a-real-key").env("CODA_SERVE_ENDPOINT", &world.endpoint);
    let run = command.output().unwrap();
    assert!(String::from_utf8_lossy(&run.stdout).contains("FIXTURE-REPLY"), "{run:?}");
    assert_eq!(world.hellos(), hellos, "no new session, no fork and no headless run starts the bridge");

    // `/resume` in Coda, from a new session.
    let other = world.coda("");
    other.says(&format!("/resume {session}"));
    other.shows(AGAIN);
    other.says("/remote-control off");
    other.shows("Remote control is off. This session goes on here");
    // The window closes at once.
    drop(other);
    assert!(world.kept().is_empty());
    let hellos = world.hellos();
    let last = world.coda("--continue");
    last.says("/status");
    std::thread::sleep(Duration::from_secs(2));
    assert!(!Coda::text(&last.0.screen()).contains("remote:"));
    assert_eq!(world.hellos(), hellos);
    drop(last);
    drop(runtime);
}
