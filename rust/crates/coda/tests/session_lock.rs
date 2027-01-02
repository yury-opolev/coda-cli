//! The same session is active only once on a computer, shown with real `coda` processes: two windows, a kill, a
//! close, a restart, and a child process that goes on without Coda.

coda_test_home::guard!();

mod support;

use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use coda_boot::SessionIntent;
use coda_client::{ClientError, Connection, Engine, Inbound};
use coda_proto::messages::{method, InitializeParams, PromptParams};
use coda_tui::api::boot::{boot, BootError, Booted};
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

/// Starts a program that goes on for a minute without Coda, and writes its process ID in `child.txt`.
fn dev_server() -> String {
    let command = if cfg!(windows) {
        "powershell -NoProfile -Command \"(Start-Process ping -ArgumentList '-n','60','127.0.0.1' \
         -WindowStyle Hidden -PassThru).Id | Set-Content child.txt\""
    } else {
        "nohup setsid sleep 60 >/dev/null 2>&1 & echo $! > child.txt"
    };
    let tool = json!({ "type": "tool_use", "id": "toolu_1", "name": "run_command", "input": {} });
    let input = json!({ "command": command }).to_string();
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
        let world = World::scripted(vec![text_turn("HELLO"), dev_server(), text_turn("STARTED")]).await;
        let first = world.window("FIRST").await;
        let id = first.session_id.clone();
        close(first).await;
        // The session has its lock before the program starts.
        let mut window = world.resume(&id).await.unwrap();
        let mode = json!({ "mode": "bypassPermissions" });
        window.connection.request(method::SET_PERMISSION_MODE, Some(mode)).await.unwrap();
        prompt(&mut window, "START").await;
        let file = world.sandbox.cwd.path().join("child.txt");
        let child: u32 = std::fs::read_to_string(&file).unwrap().trim().parse().unwrap();
        if is_killed {
            kill(process_id(&window));
            drop(window);
        } else {
            close(window).await;
        }
        assert!(is_running(child), "the test needs a program that goes on");
        let again = world.resume(&id).await;
        let was_running = is_running(child);
        kill(child);
        assert!(was_running, "the test needs a program that goes on");
        close(again.unwrap()).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn without_locks_it_opens_as_before_and_says_so_once() {
    let world = World::new().await;
    let first = world.window("FIRST").await;
    let id = first.session_id.clone();
    close(first).await;
    // A folder cannot be locked.
    let lock = world.file(&format!("{id}.lock"));
    let _ = std::fs::remove_file(&lock);
    std::fs::create_dir(&lock).unwrap();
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
