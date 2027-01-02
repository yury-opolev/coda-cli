//! The same session is active only once on a computer, shown with real `coda` processes: two windows, a kill, a
//! close, a restart, and a child process that goes on without Coda.

coda_test_home::guard!();

#[cfg(windows)]
#[path = "support/conpty.rs"]
mod conpty;
mod support;

use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use coda_boot::SessionIntent;
use coda_client::{ClientError, Connection, Engine, Inbound};
use coda_proto::messages::{method, InitializeParams, PromptParams};
use coda_tui::api::boot::{boot, boot_replacing, BootError, Booted, Predecessor, StopReason};
use serde_json::{json, Value};
use support::{scripted_provider, serve_command, sse_event, text_turn, Sandbox};
use tokio::sync::mpsc::UnboundedReceiver;

const TIMEOUT: Duration = Duration::from_secs(45);

struct World {
    sandbox: Sandbox,
    endpoint: String,
}

impl World {
    async fn new() -> Self {
        Self::scripted(vec![text_turn("FIXTURE-REPLY"); 50]).await
    }

    async fn scripted(turns: Vec<String>) -> Self {
        Self { sandbox: Sandbox::new(), endpoint: scripted_provider(turns).await.endpoint }
    }

    async fn open(&self, intent: SessionIntent) -> Result<Booted, BootError> {
        boot(serve_command(&self.sandbox, &self.endpoint), &intent, "coda-test").await
    }

    async fn resume(&self, id: &str) -> Result<Booted, BootError> {
        self.open(SessionIntent::Resume(id.into())).await
    }

    /// A window with a session that is saved.
    async fn window(&self, text: &str) -> Booted {
        let mut window = self.open(SessionIntent::New).await.unwrap();
        prompt(&mut window, text).await;
        window
    }

    fn file(&self, name: &str) -> PathBuf {
        self.sandbox.cwd.path().join(".coda").join("sessions").join(name)
    }

    fn text(&self, id: &str) -> String {
        std::fs::read_to_string(self.file(&format!("{id}.json"))).unwrap()
    }

    fn files(&self) -> Vec<String> {
        let files = std::fs::read_dir(self.file("")).unwrap();
        let mut names: Vec<_> = files.map(|file| file.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    /// `coda run` as the person types it.
    async fn run(&self, args: &[&str]) -> Output {
        let mut command = Command::new(support::coda_exe());
        command.args(["run", "-p", "HEADLESS"]).args(args).current_dir(self.sandbox.cwd.path());
        for name in support::scrubbed_env_vars() {
            command.env_remove(name);
        }
        command
            .env("CODA_HOME", self.sandbox.home.path())
            .env("CODA_USER_MCP_DIR", self.sandbox.home.path())
            .env("CODA_SERVE_API_KEY", "sk-fixture-not-a-real-key")
            .env("CODA_SERVE_ENDPOINT", &self.endpoint);
        tokio::task::spawn_blocking(move || command.output().unwrap()).await.unwrap()
    }
}

async fn turn(connection: &Connection, inbound: &mut UnboundedReceiver<Inbound>, text: &str) -> Value {
    let params = serde_json::to_value(PromptParams::text(text)).unwrap();
    let mut answer = connection.send_request(method::PROMPT, Some(params)).unwrap();
    let end = tokio::time::sleep(TIMEOUT);
    tokio::pin!(end);
    loop {
        tokio::select! {
            answer = &mut answer => return answer.unwrap().unwrap(),
            _ = inbound.recv() => {}
            () = &mut end => panic!("the turn did not finish"),
        }
    }
}

async fn prompt(window: &mut Booted, text: &str) {
    turn(&window.connection, &mut window.inbound, text).await;
}

fn process_id(booted: &Booted) -> u32 {
    booted.engine.process_id().unwrap()
}

async fn close(booted: Booted) {
    let Booted { engine, .. } = booted;
    engine.shutdown(Duration::from_secs(10)).await.unwrap();
}

fn refused(result: Result<Booted, BootError>) -> String {
    match result {
        Err(error) => error.to_string(),
        Ok(_) => panic!("the session was opened a second time"),
    }
}

fn assert_refusal(text: &str, process: u32, id: &str) {
    let start = format!("This session is already open in another window (process {process}, since ");
    let end = format!("). To work on a separate copy, run coda --fork {id}.");
    assert!(text.contains(&start) && text.contains(&end), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_window_is_refused_and_the_first_one_goes_on() {
    let world = World::new().await;
    // An older session of the folder: `--continue` must not take it instead.
    let older = world.window("OLDER").await;
    close(older).await;
    let mut first = world.window("FIRST").await;
    let id = first.session_id.clone();
    let (saved, files) = (world.text(&id), world.files());

    for intent in [SessionIntent::Resume(id.clone()), SessionIntent::Latest] {
        let text = refused(world.open(intent).await);
        assert_refusal(&text, process_id(&first), &id);
    }
    for args in [vec!["--resume", id.as_str()], vec!["--continue"]] {
        let run = world.run(&args).await;
        assert!(!run.status.success() && run.stdout.is_empty(), "{run:?}");
        assert_refusal(&String::from_utf8_lossy(&run.stderr), process_id(&first), &id);
    }
    assert_eq!((world.text(&id), world.files()), (saved, files), "nothing was written");

    prompt(&mut first, "STILL-HERE").await;
    assert!(world.text(&id).contains("STILL-HERE"));
    close(first).await;
    let run = world.run(&["--resume", &id]).await;
    assert!(run.status.success(), "{run:?}");
    let text = world.text(&id);
    assert!(text.contains("STILL-HERE") && text.contains("HEADLESS"), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_of_the_protocol_gets_a_code_and_the_facts() {
    let world = World::new().await;
    let first = world.window("FIRST").await;
    let id = first.session_id.clone();
    let (engine, _inbound) = Engine::spawn(serve_command(&world.sandbox, &world.endpoint)).unwrap();
    let client = engine.connection();
    let params = serde_json::to_value(InitializeParams::new("test").resume(&id)).unwrap();
    let error = match client.request(method::INITIALIZE, Some(params.clone())).await {
        Err(ClientError::Rpc(error)) => error,
        other => panic!("{other:?}"),
    };
    assert_eq!(error.code, -32018);
    let data = error.data.unwrap();
    assert_eq!((&data["kind"], &data["sessionId"]), (&json!("sessionInUse"), &json!(id)));
    assert_eq!(data["processId"], process_id(&first));
    assert!(data["since"].as_str().unwrap().starts_with("20"), "{data}");
    // The engine is as before, and can open it when it is free.
    close(first).await;
    let answer = client.request(method::INITIALIZE, Some(params)).await.unwrap();
    assert_eq!(answer["sessionId"], id);
    // A second client of the same engine, or the same one again.
    let again = serde_json::to_value(InitializeParams::new("test").resume(&id)).unwrap();
    client.request(method::INITIALIZE, Some(again)).await.unwrap();
    // It goes to another session, so it lets go of this one.
    let other = world.window("OTHER").await;
    let other_id = other.session_id.clone();
    close(other).await;
    let next = serde_json::to_value(InitializeParams::new("test").resume(&other_id)).unwrap();
    client.request(method::INITIALIZE, Some(next)).await.unwrap();
    close(world.resume(&id).await.unwrap()).await;
    refused(world.resume(&other_id).await);
    // `shutdown` ends the session, also when the process goes on.
    client.request(method::SHUTDOWN, Some(json!({}))).await.unwrap();
    close(world.resume(&other_id).await.unwrap()).await;
    engine.shutdown(Duration::from_secs(10)).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_command_of_the_refusal_makes_a_copy_while_the_session_is_open() {
    let world = World::new().await;
    let mut first = world.window("FIRST").await;
    let id = first.session_id.clone();
    let saved = world.text(&id);

    let mut copy = world.open(SessionIntent::Fork(Some(id.clone()))).await.unwrap();
    assert_ne!(copy.session_id, id);
    assert_eq!(copy.forked_from.as_deref(), Some(id.as_str()));
    prompt(&mut copy, "IN-THE-COPY").await;
    let text = world.text(&copy.session_id);
    assert!(text.contains("FIRST") && text.contains("IN-THE-COPY"), "{text}");
    assert_refusal(&refused(world.resume(&copy.session_id).await), process_id(&copy), &copy.session_id);

    let run = world.run(&["--fork", &id]).await;
    assert!(run.status.success(), "{run:?}");
    assert_eq!(world.text(&id), saved, "the original is untouched");
    prompt(&mut first, "STILL-HERE").await;
    assert!(!world.text(&id).contains("IN-THE-COPY"));
    // Other sessions of the folder are free.
    let other = world.window("OTHER").await;
    for window in [first, copy, other] {
        close(window).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn after_a_kill_or_a_close_the_session_opens_at_once() {
    let world = World::new().await;
    let first = world.window("FIRST").await;
    let id = first.session_id.clone();
    let mut window = first;
    for is_killed in [true, false, true] {
        if is_killed {
            kill(process_id(&window));
            drop(window);
        } else {
            close(window).await;
        }
        let start = Instant::now();
        window = world.resume(&id).await.unwrap();
        assert!(start.elapsed() < Duration::from_secs(15), "{:?}", start.elapsed());
    }
    // Its client is gone, and the engine is still closing.
    let Booted { engine, .. } = window;
    let closes = tokio::spawn(async move { engine.shutdown(Duration::from_secs(10)).await });
    close(world.resume(&id).await.unwrap()).await;
    closes.await.unwrap().unwrap();
}

fn kill(process: u32) {
    let (program, args) = if cfg!(windows) { ("taskkill", vec!["/F", "/PID"]) } else { ("kill", vec!["-9"]) };
    let done = Command::new(program).args(args).arg(process.to_string()).output().unwrap();
    assert!(done.status.success(), "{done:?}");
}

/// Starts a program that goes on for a minute, and writes its process ID in `child.txt`. `is_own`: the engine's
/// own child, which gets each handle that can be inherited. Coda ends it when it closes, so for a close the
/// program comes loose first.
fn dev_server(is_own: bool) -> String {
    let command = match (cfg!(windows), is_own) {
        (true, true) => "Set-Content child.txt $PID; Start-Sleep 60",
        (true, false) => {
            "(Start-Process ping -ArgumentList '-n','60','127.0.0.1' -WindowStyle Hidden -PassThru).Id | \
             Set-Content child.txt"
        }
        (false, true) => "echo $$ > child.txt; exec sleep 60",
        (false, false) => "setsid sleep 60 >/dev/null 2>&1 & echo $! > child.txt",
    };
    let tool = json!({ "type": "tool_use", "id": "toolu_1", "name": "run_command", "input": {} });
    let input = json!({ "command": command, "waitSeconds": if is_own { 0 } else { 20 } }).to_string();
    support::message_start()
        + &sse_event("content_block_start", json!({ "type": "content_block_start", "index": 0, "content_block": tool }))
        + &sse_event(
            "content_block_delta",
            json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "input_json_delta", "partial_json": input } }),
        )
        + &sse_event("content_block_stop", json!({ "type": "content_block_stop", "index": 0 }))
        + &sse_event(
            "message_delta",
            json!({ "type": "message_delta", "delta": { "stop_reason": "tool_use" }, "usage": { "output_tokens": 5 } }),
        )
        + &sse_event("message_stop", json!({ "type": "message_stop" }))
}

fn is_running(process: u32) -> bool {
    let list = if cfg!(windows) {
        Command::new("tasklist").args(["/NH", "/FI", &format!("PID eq {process}")]).output()
    } else {
        Command::new("ps").args(["-o", "pid=", "-p", &process.to_string()]).output()
    };
    String::from_utf8_lossy(&list.unwrap().stdout).contains(&process.to_string())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_program_that_outlives_coda_does_not_keep_the_session() {
    for is_killed in [true, false] {
        let world = World::scripted(vec![text_turn("HELLO"), dev_server(is_killed), text_turn("STARTED")]).await;
        let first = world.window("FIRST").await;
        let id = first.session_id.clone();
        close(first).await;
        // The session has its lock before the program starts.
        let mut window = world.resume(&id).await.unwrap();
        let mode = json!({ "mode": "bypassPermissions" });
        window.connection.request(method::SET_PERMISSION_MODE, Some(mode)).await.unwrap();
        prompt(&mut window, "START").await;
        let file = world.sandbox.cwd.path().join("child.txt");
        let deadline = Instant::now() + TIMEOUT;
        let child: u32 = loop {
            let text = std::fs::read_to_string(&file).unwrap_or_default();
            if let Ok(child) = text.trim().parse() {
                break child;
            }
            assert!(Instant::now() < deadline, "the program did not start");
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        if is_killed {
            kill(process_id(&window));
            drop(window);
        } else {
            close(window).await;
        }
        assert!(is_running(child), "the test needs a program that goes on");
        let again = world.resume(&id).await.map(|again| again.engine);
        let refusal = again.as_ref().err().map(ToString::to_string);
        if let Ok(engine) = again {
            engine.shutdown(Duration::from_secs(10)).await.unwrap();
        }
        // On Windows a program that had the handle could not keep the lock, but the file.
        let deleted = std::fs::remove_file(world.file(&format!("{id}.coda-lock")));
        let was_running = is_running(child);
        kill(child);
        assert!(was_running, "the test needs a program that goes on");
        assert_eq!(refusal, None);
        deleted.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn without_locks_it_opens_as_before_and_says_so_once() {
    let world = World::new().await;
    let first = world.window("FIRST").await;
    let id = first.session_id.clone();
    close(first).await;
    std::fs::remove_file(world.file(&format!("{id}.coda-lock"))).unwrap();
    // Nobody can make a file in the folder, so nothing can be locked there.
    let folder = world.file("");
    let forbid = if cfg!(windows) {
        Command::new("icacls").arg(&folder).args(["/deny", "*S-1-1-0:(WD,AD)"]).output()
    } else {
        Command::new("chmod").arg("555").arg(&folder).output()
    };
    assert!(forbid.unwrap().status.success());
    let mut windows = [world.resume(&id).await.unwrap(), world.resume(&id).await.unwrap()];
    for window in &mut windows {
        let params = serde_json::to_value(PromptParams::text("HELLO")).unwrap();
        let mut answer = window.connection.send_request(method::PROMPT, Some(params)).unwrap();
        let mut told = Vec::new();
        loop {
            tokio::select! {
                biased;
                Some(news) = window.inbound.recv() => match news {
                    Inbound::Notification { method, params } if method == "event/notice" => told.push(params.unwrap()),
                    _ => {}
                },
                answer = &mut answer => { answer.unwrap().unwrap(); break }
            }
        }
        let text = "Coda cannot lock this session here, so it cannot notice when you open it in a second window. Use \
                    it in one window only: otherwise the older one overwrites the work of the newer one.";
        let told: Vec<_> = told.iter().filter(|notice| notice["kind"] == "sessionNotLocked").collect();
        assert_eq!(told.len(), 1);
        assert_eq!(told[0]["message"], text);
    }
    for window in windows {
        close(window).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_project_cannot_make_coda_write_elsewhere_or_switch_the_lock_off() {
    let world = World::new().await;
    let mine = world.sandbox.home.path().join("mine.txt");
    let links: &[fn(&std::path::Path, &std::path::Path)] = &[
        |target, place| std::fs::hard_link(target, place).unwrap(),
        #[cfg(unix)]
        |target, place| std::os::unix::fs::symlink(target, place).unwrap(),
    ];
    for link in links {
        let first = world.window("FIRST").await;
        let id = first.session_id.clone();
        close(first).await;
        std::fs::write(&mine, "MINE").unwrap();
        let before = std::fs::metadata(&mine).unwrap().permissions();
        let mut read_only = before.clone();
        read_only.set_readonly(true);
        std::fs::set_permissions(&mine, read_only).unwrap();
        let lock = world.file(&format!("{id}.coda-lock"));
        std::fs::remove_file(&lock).unwrap();
        link(&mine, &lock);

        let mut window = world.resume(&id).await.unwrap();
        assert_refusal(&refused(world.resume(&id).await), process_id(&window), &id);
        prompt(&mut window, "MORE").await;
        close(window).await;
        assert_eq!(std::fs::read_to_string(&mine).unwrap(), "MINE");
        assert!(std::fs::metadata(&mine).unwrap().permissions().readonly());
        std::fs::set_permissions(&mine, before).unwrap();
        std::fs::remove_file(&mine).unwrap();
    }
}

/// Two engines open the same session at the same moment, with each entry that a project can bring in the place of the
/// lock. `CODA_LOCK_ROUNDS` is for a long run.
#[tokio::test(flavor = "multi_thread")]
async fn of_two_engines_at_the_same_moment_one_gets_the_session() {
    let rounds: usize = std::env::var("CODA_LOCK_ROUNDS").ok().and_then(|text| text.parse().ok()).unwrap_or(2);
    let read_only = |path: &std::path::Path| {
        std::fs::write(path, "").unwrap();
        let mut permissions = std::fs::metadata(path).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(path, permissions).unwrap();
    };
    let rows = ["nothing", "old", "read-only", "hard link", "folder", "link to a folder"];
    let mut all = Vec::new();
    for row in rows {
        all.push(tokio::spawn(async move {
            let world = World::new().await;
            let first = world.window("FIRST").await;
            let text = world.text(&first.session_id);
            let source = first.session_id.clone();
            close(first).await;
            let engines: Vec<_> = (0..2)
                .map(|_| Engine::spawn(serve_command(&world.sandbox, &world.endpoint)).unwrap())
                .collect();
            for round in 0..rounds {
                let id = format!("race-{round}");
                std::fs::write(world.file(&format!("{id}.json")), text.replace(&source, &id)).unwrap();
                let (lock, mine) = (world.file(&format!("{id}.coda-lock")), world.sandbox.home.path().join("mine"));
                std::fs::write(&mine, "MINE").unwrap();
                match row {
                    "nothing" => {}
                    "old" => std::fs::write(&lock, "{}").unwrap(),
                    "read-only" => read_only(&lock),
                    "hard link" => std::fs::hard_link(&mine, &lock).unwrap(),
                    "folder" => std::fs::create_dir(&lock).unwrap(),
                    _ => {
                        let target = world.sandbox.home.path();
                        #[cfg(unix)]
                        std::os::unix::fs::symlink(target, &lock).unwrap();
                        #[cfg(windows)]
                        assert!(Command::new("cmd").args(["/c", "mklink", "/J"]).args([&lock, target]).output().unwrap().status.success());
                    }
                }
                let open = |at: usize| {
                    let params = serde_json::to_value(InitializeParams::new("test").resume(&id)).unwrap();
                    let client = engines[at].0.connection();
                    async move { client.request(method::INITIALIZE, Some(params)).await }
                };
                let (one, other) = tokio::join!(open(0), open(1));
                let codes: Vec<_> = [one, other]
                    .into_iter()
                    .map(|answer| match answer {
                        Ok(_) => 0,
                        Err(ClientError::Rpc(error)) => error.code,
                        Err(error) => panic!("{error}"),
                    })
                    .collect();
                assert!(codes == [0, -32018] || codes == [-32018, 0], "{row}, round {round}: {codes:?}");
                assert_eq!(std::fs::read_to_string(&mine).unwrap(), "MINE");
                std::fs::remove_file(&mine).unwrap();
            }
            for (engine, _) in engines {
                engine.shutdown(Duration::from_secs(10)).await.unwrap();
            }
        }));
    }
    for one in all {
        one.await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_engine_hands_its_session_over_and_nobody_gets_in_between() {
    let world = World::new().await;
    let mut old = world.window("FIRST").await;
    let id = old.session_id.clone();
    let intent = SessionIntent::Resume(id.clone());
    let replaces = |old: &Booted| Predecessor { connection: old.connection.clone(), session_id: Some(old.session_id.clone()), ends: None };

    // The replacement fails after the old engine handed over.
    let before = replaces(&old);
    let handed = before.connection.request(method::HAND_OVER, None).await.unwrap();
    assert!(handed["key"].is_string());
    refused(world.resume(&id).await);
    before.takes_back().await;
    prompt(&mut old, "GOES-ON").await;
    assert!(world.text(&id).contains("GOES-ON"));
    // The same when it is cancelled at once.
    let command = serve_command(&world.sandbox, &world.endpoint);
    let stop = std::future::ready(StopReason::Cancelled);
    let stopped = boot_replacing(command, &intent, "coda-test", &mut |_| {}, stop, Some(&before)).await;
    assert!(matches!(stopped, Err(BootError::Stopped(_))));
    before.takes_back().await;
    prompt(&mut old, "STILL-GOES-ON").await;

    // Twice: an engine that got the session in this way hands it over again.
    for text in ["SECOND", "THIRD"] {
        let (command, before) = (serve_command(&world.sandbox, &world.endpoint), replaces(&old));
        let start = Instant::now();
        let mut new =
            boot_replacing(command, &intent, "coda-test", &mut |_| {}, std::future::pending(), Some(&before)).await.unwrap();
        assert!(start.elapsed() < Duration::from_secs(10), "it does not wait for the lock: {:?}", start.elapsed());
        assert_refusal(&refused(world.resume(&id).await), process_id(&new), &id);
        close(old).await;
        assert_refusal(&refused(world.resume(&id).await), process_id(&new), &id);
        prompt(&mut new, text).await;
        old = new;
    }
    let text = world.text(&id);
    assert!(["GOES-ON", "STILL-GOES-ON", "SECOND", "THIRD"].iter().all(|part| text.contains(part)), "{text}");
    kill(process_id(&old));
    close(world.resume(&id).await.unwrap()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn after_a_planned_restart_the_next_engine_can_start_before_the_old_one_ends() {
    let world = World::new().await;
    let old = world.window("FIRST").await;
    let id = old.session_id.clone();
    old.connection.request(method::PREPARE_RESTART, Some(json!({ "drainTimeoutMs": 0 }))).await.unwrap();
    let (engine, _inbound) = Engine::spawn(serve_command(&world.sandbox, &world.endpoint)).unwrap();
    let params = InitializeParams::new("test").resume(&id).with_restore(coda_proto::messages::RestoreMode::Resume);
    let answer = engine.connection().request(method::INITIALIZE, Some(serde_json::to_value(params).unwrap())).await.unwrap();
    assert_eq!(answer["restored"]["applied"], true, "{answer}");
    let saved = world.text(&id);
    close(old).await;
    assert_eq!(world.text(&id), saved);
    refused(world.resume(&id).await);
    engine.shutdown(Duration::from_secs(10)).await.unwrap();
}

/// Not a test of its own: the console helper the screen reader runs.
#[cfg(windows)]
#[test]
fn console_helper() {
    if let Ok(mode) = std::env::var(conpty::HELPER_ENV) {
        conpty::helper_main(&mode);
    }
}

/// The windows of a person, under a real console host.
#[cfg(windows)]
mod windows {
    use super::*;

    use super::conpty::{Pty, HELPER_ENV, SERIAL};

    struct Window(Pty);

    impl Window {
        fn open(world: &World, args: &str) -> Self {
            let line = format!(
                "\"{}\" {args} --engine-arg=--api-key --engine-arg=sk-fixture-not-a-real-key --engine-arg=--no-mcp \
                 --engine-arg=--endpoint --engine-arg={}",
                support::coda_exe().display(),
                world.endpoint
            );
            let home = world.sandbox.home.path().display().to_string();
            let scrubbed = support::scrubbed_env_vars();
            let env: Vec<_> = [("CODA_HOME", home.clone()), ("CODA_USER_MCP_DIR", home)]
                .into_iter()
                .chain(scrubbed.iter().map(|name| (name.as_str(), String::new())))
                .collect();
            Self(Pty::spawn(&line, &env, Some(world.sandbox.cwd.path()), 200, 40))
        }

        fn shows(&self, text: &str) -> String {
            let whole = |screen: &[String]| screen.join(" ").split_whitespace().collect::<Vec<_>>().join(" ");
            match self.0.wait_for_screen(Duration::from_secs(60), |screen| whole(screen).contains(text)) {
                Ok(screen) => whole(&screen),
                Err(screen) => panic!("not shown: {text}\n{}", screen.join("\n")),
            }
        }

        fn says(&self, text: &str) {
            self.0.send(format!("\x1b[200~{text}\x1b[201~").as_bytes());
            std::thread::sleep(Duration::from_millis(300));
            self.0.send(b"\x1b[13;28;13;1;0;1_\x1b[13;28;13;0;0;1_");
        }
    }

    #[test]
    fn a_window_keeps_its_session_and_never_locks_itself_out() {
        if std::env::var(HELPER_ENV).is_ok() {
            return;
        }
        let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let world = runtime.block_on(World::new());
        let other = runtime.block_on(world.window("IN-ANOTHER-WINDOW"));
        let other_id = other.session_id.clone();

        let window = Window::open(&world, "--name Mine");
        window.shows("ready");
        window.says("MY-FIRST");
        window.shows("FIXTURE-REPLY");
        let mine = world.files().into_iter().filter_map(|name| name.strip_suffix(".json").map(str::to_owned));
        let mine = mine.into_iter().find(|id| *id != other_id).unwrap();

        // `/resume` of the session of somebody else: this window goes on with its own.
        window.says(&format!("/resume {other_id}"));
        let text = window.shows("Nothing was changed; the current engine keeps running.");
        assert!(text.contains("Could not resume the session: This session is already open in another window (process"), "{text}");
        assert!(text.contains(&format!("run coda --fork {other_id}. Nothing was changed")), "{text}");
        window.says("MY-SECOND");
        wait_for(&world, &mine, "MY-SECOND");

        // Its own session again, and a reload: a new engine each time.
        for (command, done, text) in [
            (format!("/resume {mine}"), format!("Resumed session {mine}."), "MY-THIRD"),
            ("/plugin reload".to_owned(), "MY-THIRD".to_owned(), "MY-FOURTH"),
            (format!("/resume {mine}"), format!("Resumed session {mine}."), "MY-FIFTH"),
        ] {
            let before = holder(&world, &mine);
            window.says(&command);
            let deadline = Instant::now() + TIMEOUT;
            while holder(&world, &mine) == before && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            assert_ne!(holder(&world, &mine), before, "{command}: a new engine has the session");
            window.shows(&done);
            std::thread::sleep(Duration::from_secs(1));
            window.says(text);
            wait_for(&world, &mine, text);
        }

        // A second window of it, before and after the first one is killed.
        let second = Window::open(&world, &format!("--resume {mine}"));
        let code = second.0.wait_exit(Duration::from_secs(30));
        assert!(code.is_some_and(|code| code != 0), "{code:?}");
        let refusal = "Error: This session is already open in another window (process";
        // The terminal is a moment behind.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !second.0.output().contains(refusal) {
            assert!(Instant::now() < deadline, "{}", second.0.output());
            std::thread::sleep(Duration::from_millis(50));
        }
        drop(window);
        let again = Window::open(&world, "--continue");
        again.shows("MY-FIFTH");
        // From one session to another and back: the engine of the first one is still closing.
        runtime.block_on(close(other));
        again.says(&format!("/resume {other_id}"));
        again.shows(&format!("Resumed session {other_id}."));
        again.says(&format!("/resume {mine}"));
        again.shows(&format!("Resumed session {mine}."));
        again.says("/exit");
        assert_eq!(again.0.wait_exit(Duration::from_secs(30)), Some(0));
    }

    #[test]
    fn a_window_whose_engine_hangs_gets_its_session_back() {
        if std::env::var(HELPER_ENV).is_ok() {
            return;
        }
        let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let world = runtime.block_on(World::new());
        let window = Window::open(&world, "");
        window.shows("ready");
        window.says("MY-FIRST");
        window.shows("FIXTURE-REPLY");
        let mine = world.files().into_iter().find_map(|name| name.strip_suffix(".json").map(str::to_owned)).unwrap();
        wait_for(&world, &mine, "MY-FIRST");
        let engine = holder(&world, &mine).unwrap().as_u64().unwrap() as u32;
        suspend(engine);
        window.says(&format!("/resume {mine}"));
        let text = window.shows("The engine of this window did not answer, so Coda ended it.");
        assert!(text.contains(&format!("Resumed session {mine}.")), "{text}");
        assert!(!is_running(engine));
        window.says("MY-SECOND");
        wait_for(&world, &mine, "MY-SECOND");

        // The same while a turn runs, which never ends.
        let engine = holder(&world, &mine).unwrap().as_u64().unwrap() as u32;
        suspend(engine);
        window.says("LOST");
        window.says("/interrupt");
        std::thread::sleep(Duration::from_secs(6));
        window.says(&format!("/resume {mine}"));
        let deadline = Instant::now() + TIMEOUT;
        while is_running(engine) {
            assert!(Instant::now() < deadline, "{}", window.0.screen().join("\n"));
            std::thread::sleep(Duration::from_millis(200));
        }
        window.shows("The engine of this window did not answer, so Coda ended it.");
        window.says("MY-THIRD");
        wait_for(&world, &mine, "MY-THIRD");
        assert!(!world.text(&mine).contains("LOST"));
        window.says("/exit");
        assert_eq!(window.0.wait_exit(Duration::from_secs(30)), Some(0));
    }

    /// The process does nothing any more, and is there.
    fn suspend(process: u32) {
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SUSPEND_RESUME};
        #[link(name = "ntdll", kind = "raw-dylib")]
        unsafe extern "system" {
            fn NtSuspendProcess(process: HANDLE) -> i32;
        }
        // SAFETY: the handle is checked, used for this one call, and closed.
        unsafe {
            let handle = OpenProcess(PROCESS_SUSPEND_RESUME, 0, process);
            assert!(!handle.is_null());
            assert_eq!(NtSuspendProcess(handle), 0);
            CloseHandle(handle);
        }
    }

    fn wait_for(world: &World, id: &str, text: &str) {
        let deadline = Instant::now() + TIMEOUT;
        while !world.text(id).contains(text) {
            assert!(Instant::now() < deadline, "{text} was not saved");
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_secs(1));
    }

    fn holder(world: &World, id: &str) -> Option<Value> {
        let text = std::fs::read_to_string(world.file(&format!("{id}.coda-lock"))).ok()?;
        serde_json::from_str::<Value>(&text).ok()?.get("processId").cloned()
    }
}
