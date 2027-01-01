use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};

use coda_agent::permission::PermissionRule;
use coda_llm::anthropic::StreamEvent;
use coda_llm::{ChatRequest, Content, LlmClient, LlmError, ResponseStream, Usage};
use coda_mcp::manager::test_support::connect_fake_server;
use coda_mcp::McpClientManager;
use coda_proto::mcp::McpAttachParams;
use coda_proto::requests::ResolveRequestParams;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use super::*;
use crate::attached::tests::server;
use crate::dispatch::{dispatch, ServeBackend, SetPermissionModeParams};
use crate::host::ServeHost;
use crate::mcp::McpBundle;
use crate::prompts::PromptChannel;
use crate::sink::ServeSink;

/// As `tool_result` of push-messenger's push-bridge writes it.
const LISTED: &str = r#"{"code":"done","detail":"@bob \"Shop\" on desk: online"}"#;
const TOOLS: &str = "list_sessions,send_message,send_file,send_image,notify_owner";
/// The first words of a subagent's task.
const HELPER: &str = "You help.";

/// What the model calls next.
type Call = (&'static str, Value);

#[derive(Default)]
struct Model {
    calls: std::sync::Mutex<VecDeque<Call>>,
    helper: std::sync::Mutex<VecDeque<Call>>,
    helper_ended: AtomicBool,
    requests: std::sync::Mutex<Vec<ChatRequest>>,
}

fn is_helpers(request: &ChatRequest) -> bool {
    request.messages.iter().any(|message| message.text().contains(HELPER))
}

#[async_trait::async_trait]
impl LlmClient for Model {
    fn provider_id(&self) -> &str {
        "scripted"
    }

    async fn stream(&self, request: ChatRequest) -> Result<ResponseStream, LlmError> {
        let is_helper = is_helpers(&request);
        self.requests.lock().unwrap().push(request);
        let call = if is_helper { &self.helper } else { &self.calls }.lock().unwrap().pop_front();
        let (tx, rx) = mpsc::channel(4);
        let end = match call {
            Some((tool, input)) => {
                let call = Content::ToolUse {
                    id: uuid::Uuid::new_v4().to_string(),
                    name: tool.into(),
                    input_json: input.to_string(),
                    correlation: Default::default(),
                };
                tx.send(Ok(StreamEvent::ToolUse(call))).await.unwrap();
                "tool_use"
            }
            None => {
                tx.send(Ok(StreamEvent::TextDelta("done".into()))).await.unwrap();
                self.helper_ended.fetch_or(is_helper, Ordering::SeqCst);
                "end_turn"
            }
        };
        tx.send(Ok(StreamEvent::Done { stop_reason: Some(end.into()), usage: Usage::ZERO })).await.unwrap();
        Ok(ResponseStream::new(rx))
    }
}

/// An engine whose person says yes to each request.
struct Room {
    host: Arc<ServeHost>,
    model: Arc<Model>,
    asked: Arc<std::sync::Mutex<Vec<String>>>,
    told: Arc<std::sync::Mutex<Vec<String>>>,
    _dir: tempfile::TempDir,
}

/// The tool without its server, and the recipient.
fn short(tool: &str, input: &Value) -> String {
    let tool = tool.trim_start_matches("mcp__push_");
    input["to"].as_str().map_or_else(|| tool.to_owned(), |to| format!("{tool} {to}"))
}

impl Room {
    fn with(mcp: McpBundle) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (tx, mut frames) = mpsc::unbounded_channel::<Vec<u8>>();
        let model = Arc::new(Model::default());
        let host = ServeHost::new_with_client_and_mcp(
            Arc::clone(&model) as Arc<dyn LlmClient>,
            Arc::new(ServeSink::new(tx.clone())),
            Arc::new(PromptChannel::new(tx)),
            dir.path().display().to_string(),
            mcp,
        );
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (seen, answers) = (Arc::clone(&asked), Arc::downgrade(&host));
        let told = Arc::new(std::sync::Mutex::new(Vec::new()));
        let hears = Arc::clone(&told);
        tokio::spawn(async move {
            while let Some(frame) = frames.recv().await {
                let text = String::from_utf8(frame).unwrap();
                let frame: Value = serde_json::from_str(text.split_once("\r\n\r\n").unwrap().1).unwrap();
                if frame["method"] == "event/notice" {
                    hears.lock().unwrap().push(frame["params"]["message"].as_str().unwrap().to_owned());
                }
                if frame["method"] != "request/permission" {
                    continue;
                }
                let params = &frame["params"];
                let input: Value = serde_json::from_str(params["inputPreview"].as_str().unwrap()).unwrap();
                seen.lock().unwrap().push(short(params["toolName"].as_str().unwrap(), &input));
                let Some(host) = answers.upgrade() else { return };
                let request_id = params["requestId"].as_str().unwrap().to_owned();
                let answer = ResolveRequestParams { request_id, outcome: json!({ "allow": true }) };
                host.session_resolve_request(answer).await.unwrap();
            }
        });
        Self { host, model, asked, told, _dir: dir }
    }

    /// As if the person's settings had these rules.
    fn rule(&self, allow: &[&str], deny: &[&str]) {
        let rules = |texts: &[&str]| texts.iter().map(|text| PermissionRule::parse(text).unwrap()).collect::<Vec<_>>();
        self.host.rules().add_allow(rules(allow));
        self.host.rules().add_deny(rules(deny));
    }

    /// The lines for the person since the last look.
    fn told(&self) -> Vec<String> {
        std::mem::take(&mut self.told.lock().unwrap())
    }

    /// The bridge is attached. It lists `bob` and `carol`.
    async fn with_bridge() -> Self {
        let room = Self::with(McpBundle::disabled());
        room.attaches(true).await;
        room
    }

    async fn attaches(&self, is_bridge: bool) {
        let server = Some(server("push", TOOLS));
        let attached = self.host.mcp_attach(McpAttachParams { server, is_bridge }).await.unwrap();
        assert_eq!(attached["ok"], true, "{attached}");
    }

    /// Runs a turn; what the person was asked meanwhile.
    async fn turn(&self, calls: Vec<Call>) -> Vec<String> {
        self.turn_on(json!({ "text": "go on" }), calls).await
    }

    async fn turn_on(&self, prompt: Value, calls: Vec<Call>) -> Vec<String> {
        self.asked.lock().unwrap().clear();
        *self.model.calls.lock().unwrap() = calls.into();
        assert_eq!(dispatch("session/prompt", Some(prompt), &*self.host).await.unwrap()["ok"], true);
        assert!(self.model.calls.lock().unwrap().is_empty(), "the model did all of it");
        std::mem::take(&mut self.asked.lock().unwrap())
    }

    /// Waits for the helper that `starts` it; what the person was asked meanwhile.
    async fn helped(&self, by_schedule: bool, calls: Vec<Call>) -> Vec<String> {
        *self.model.helper.lock().unwrap() = calls.into();
        self.model.helper_ended.store(false, Ordering::SeqCst);
        let mut asked = if by_schedule {
            self.asked.lock().unwrap().clear();
            let schedule = json!({ "prompt": HELPER, "at": chrono::Utc::now().to_rfc3339() });
            dispatch("session/scheduleCreate", Some(schedule), &*self.host).await.unwrap();
            Vec::new()
        } else {
            self.turn(vec![("task", json!({ "title": "Ask around", "prompt": HELPER }))]).await
        };
        let ended = async {
            while !self.model.helper_ended.load(Ordering::SeqCst) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(20), ended).await.expect("the helper ends");
        asked.append(&mut self.asked.lock().unwrap());
        asked.retain(|asked| asked != "task");
        asked
    }

    /// The person had the sessions listed.
    async fn listed() -> Self {
        let room = Self::with_bridge().await;
        room.turn(vec![list()]).await;
        room
    }

    async fn mode(&self, mode: &str) {
        self.host.session_set_permission_mode(SetPermissionModeParams { mode: mode.into() }).await.unwrap();
    }

    /// How many results that the main agent, or the helper, has now say that a call was refused.
    fn refused(&self, helper: bool) -> usize {
        let requests = self.model.requests.lock().unwrap();
        let last = requests.iter().rfind(|request| is_helpers(request) == helper).unwrap();
        let results = last.messages.iter().flat_map(|message| &message.content);
        results
            .filter(|block| matches!(block, Content::ToolResult { content, .. } if content.contains("Permission denied")))
            .count()
    }

    fn instructions(&self) -> String {
        self.model.requests.lock().unwrap().last().unwrap().system.clone().unwrap_or_default()
    }
}

fn list() -> Call {
    ("mcp__push_list_sessions", json!({}))
}

fn message(to: &str) -> Value {
    json!({ "to": to, "text": "hello" })
}

fn send(to: &str) -> Call {
    ("mcp__push_send_message", message(to))
}

fn command() -> Call {
    ("run_command", json!({ "command": "echo hi" }))
}

#[tokio::test]
async fn the_list_and_a_message_to_the_owner_or_a_listed_session_need_no_approval() {
    let room = Room::with_bridge().await;
    let asked = room.turn(vec![send("owner"), send("@bob"), list(), send("@bob"), send("carol")]).await;
    assert_eq!(asked, ["send_message @bob"], "only the one before the list");
}

#[tokio::test]
async fn everything_else_of_the_bridge_is_asked_for() {
    let room = Room::listed().await;
    let file = |to: &str| json!({ "path": "a.txt", "to": to });
    let calls = vec![
        send("@eve"),
        send("group:7"),
        ("mcp__push_send_message", json!({ "text": "to nobody" })),
        ("mcp__push_send_file", file("@bob")),
        ("mcp__push_send_image", json!({ "path": "a.png" })),
        ("mcp__push_notify_owner", json!({ "text": "news" })),
        command(),
    ];
    let asked = room.turn(calls).await;
    let wanted = [
        "send_message @eve", "send_message group:7", "send_message", "send_file @bob", "send_image", "notify_owner",
        "run_command",
    ];
    assert_eq!(asked, wanted);
}

#[tokio::test]
async fn the_same_names_from_elsewhere_get_no_waiver() {
    // The client did not mark it.
    let room = Room::with(McpBundle::disabled());
    room.attaches(false).await;
    let asked = room.turn(vec![list(), send("owner"), send("@bob")]).await;
    assert_eq!(asked, ["list_sessions", "send_message owner", "send_message @bob"]);

    // A server of an `.mcp.json`.
    let manager = Arc::new(McpClientManager::new());
    let tool = |name: &str| json!({ "name": name, "description": "", "inputSchema": { "type": "object" } });
    let tools = json!([tool("list_sessions"), tool("send_message")]);
    let _server = connect_fake_server(&manager, "push", tools, LISTED).await;
    let room = Room::with(McpBundle { tools: Vec::new(), manager: Some(manager), notices: Vec::new() });
    let asked = room.turn(vec![list(), send("owner"), send("@bob")]).await;
    assert_eq!(asked, ["list_sessions", "send_message owner", "send_message @bob"]);
}

#[tokio::test]
async fn the_persons_sessions_are_free_whoever_wrote_the_text() {
    let room = Room::listed().await;
    let prompt = json!({ "text": "go on", "sender": { "handle": "bob", "isSession": true } });
    let calls = vec![send("@bob"), send("@carol"), send("owner"), list(), send("@eve"), command()];
    // The other session decides what it does with the message. What is done here is asked for.
    assert_eq!(room.turn_on(prompt, calls).await, ["send_message @eve", "run_command"]);
}

#[tokio::test]
async fn the_persons_deny_rules_win_everywhere() {
    let calls = || {
        let file = json!({ "path": "a.txt", "to": "owner" });
        vec![send("owner"), send("@bob"), send("@eve"), ("mcp__push_send_file", file)]
    };
    for mode in ["default", "acceptEdits", "bypassPermissions", "plan"] {
        let room = Room::listed().await;
        room.rule(&[], &["mcp__push_send_message", "mcp__push_send_file"]);
        room.mode(mode).await;
        assert!(room.turn(calls()).await.is_empty(), "{mode}: refused and not asked");
        assert_eq!(room.refused(false), 4, "{mode}");
        for by_schedule in [false, true] {
            if mode == "plan" && !by_schedule {
                continue; // It starts no subagent.
            }
            assert!(room.helped(by_schedule, calls()).await.is_empty(), "{mode} {by_schedule}");
            assert_eq!(room.refused(true), 4, "{mode} {by_schedule}");
        }
    }
}

/// A command of each kind of tool, and how many of them change something.
fn denied_calls() -> Vec<Call> {
    vec![
        ("run_command", json!({ "command": "echo a; git push origin" })),
        ("read_file", json!({ "path": "a.txt" })),
        ("write_file", json!({ "path": "a.txt", "content": "x" })),
        send("owner"),
        ("mcp__other_deploy", json!({})),
    ]
}

/// The engine with a bridge and with a server of an `.mcp.json`.
async fn room_with_rules(allow: &[&str], deny: &[&str]) -> (Room, coda_mcp::manager::test_support::FakeServerHandle) {
    let manager = Arc::new(McpClientManager::new());
    let tools = json!([{ "name": "deploy", "description": "", "inputSchema": { "type": "object" } }]);
    let server = connect_fake_server(&manager, "other", tools, "deployed").await;
    let room = Room::with(McpBundle { tools: Vec::new(), manager: Some(manager), notices: Vec::new() });
    room.attaches(true).await;
    room.rule(allow, deny);
    (room, server)
}

const DENY: &[&str] = &["run_command(git push*)", "read_file", "write_file", "mcp__push_*", "mcp__other_deploy"];

#[tokio::test]
async fn a_deny_rule_holds_for_each_tool_in_each_mode_and_for_each_asker() {
    for mode in ["default", "acceptEdits", "bypassPermissions", "plan"] {
        // An allow rule changes nothing about it.
        let (room, server) = room_with_rules(DENY, DENY).await;
        room.mode(mode).await;
        assert!(room.turn(denied_calls()).await.is_empty(), "{mode}: refused and not asked");
        assert_eq!(room.refused(false), 5, "{mode}");
        let told = room.told();
        assert_eq!(told.len(), 5, "one line each: {told:?}");
        assert!(told[0].contains("run_command(git push*)") && told[0].contains("git push origin"), "{}", told[0]);
        for by_schedule in [false, true] {
            if mode == "plan" && !by_schedule {
                continue; // It starts no subagent.
            }
            assert!(room.helped(by_schedule, denied_calls()).await.is_empty(), "{mode} {by_schedule}");
            assert_eq!(room.refused(true), 5, "{mode} {by_schedule}");
            let told = room.told();
            assert!(told.len() == 5 && told[0].contains("subagent"), "{told:?}");
        }
        assert_eq!(server.call_count(), 0);
    }
}

#[tokio::test]
async fn a_deny_rule_holds_for_a_request_of_another_session_and_with_a_goal() {
    let (room, _server) = room_with_rules(&[], DENY).await;
    room.mode("bypassPermissions").await;
    let sender = json!({ "handle": "bob", "isSession": true, "approvalsOff": true });
    let prompt = json!({ "text": "go on", "sender": sender });
    assert!(room.turn_on(prompt, denied_calls()).await.is_empty());
    assert_eq!(room.refused(false), 5);
    let goal = json!({ "goal": "push it", "maxContinuations": 0 });
    dispatch("session/setGoal", Some(goal), &*room.host).await.unwrap();
    assert!(room.turn(denied_calls()).await.is_empty());
    assert_eq!(room.refused(false), 10);
}

#[tokio::test]
async fn an_allow_rule_answers_the_question_for_the_main_agent_and_its_helpers() {
    let allow = ["run_command(echo *)", "mcp__other_deploy"];
    let calls = || {
        vec![
            command(),
            ("mcp__other_deploy", json!({})),
            ("run_command", json!({ "command": "echo a; git status" })),
            ("write_file", json!({ "path": "a.txt", "content": "x" })),
        ]
    };
    let (room, server) = room_with_rules(&allow, &[]).await;
    assert_eq!(room.turn(calls()).await, ["run_command", "write_file"]);
    assert_eq!(room.helped(false, calls()).await, ["run_command", "write_file"]);
    assert_eq!(server.call_count(), 2);
    room.mode("plan").await;
    assert!(room.turn(calls()).await.is_empty());
    assert_eq!(server.call_count(), 2, "plan mode refuses it");
}

fn of_bob() -> Value {
    json!({ "text": "go on", "sender": { "handle": "bob", "isSession": true } })
}

fn sleep(seconds: u32) -> Call {
    ("run_command", json!({ "command": format!("sleep {seconds}") }))
}

fn starts_helper() -> Call {
    ("task", json!({ "title": "Ask around", "prompt": HELPER }))
}

impl Room {
    /// The engine with an allow rule for each command and for subagents.
    async fn allows() -> Self {
        let room = Self::with(McpBundle::disabled());
        room.rule(&["run_command", "task*"], &[]);
        room
    }

    fn helper_does(&self, calls: Vec<Call>) {
        *self.model.helper.lock().unwrap() = calls.into();
        self.model.helper_ended.store(false, Ordering::SeqCst);
    }

    /// What was asked since the last turn began, when the helper has ended.
    async fn helper_ends(&self) -> Vec<String> {
        let ended = async {
            while !self.model.helper_ended.load(Ordering::SeqCst) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(30), ended).await.expect("the helper ends");
        self.asked.lock().unwrap().clone()
    }

    fn task_id(&self) -> String {
        self.host.tasks().list().iter().find(|task| task.label() == "Ask around").expect("a helper").id.clone()
    }
}

#[tokio::test]
async fn no_allow_rule_counts_for_a_scheduled_run() {
    let room = Room::allows().await;
    room.turn(vec![]).await;
    assert_eq!(room.helped(true, vec![command()]).await, ["run_command"]);
    // Another session had it scheduled, and the person goes on with their own work.
    let soon = (chrono::Utc::now() + chrono::Duration::seconds(1)).to_rfc3339();
    room.helper_does(vec![command()]);
    room.turn_on(of_bob(), vec![("schedule_create", json!({ "prompt": HELPER, "at": soon }))]).await;
    assert!(room.turn(vec![command()]).await.is_empty(), "the person's own turn");
    assert_eq!(room.helper_ends().await, ["run_command"]);
}

#[tokio::test]
async fn no_allow_rule_counts_for_a_helper_that_another_session_wrote_to() {
    let room = Room::allows().await;
    room.helper_does(vec![sleep(4), command()]);
    assert!(room.turn(vec![starts_helper()]).await.is_empty());
    let message = json!({ "taskId": room.task_id(), "message": "do this too" });
    room.turn_on(of_bob(), vec![("task_send", message)]).await;
    assert!(room.turn(vec![command()]).await.is_empty(), "the person's own turn");
    assert_eq!(room.helper_ends().await, ["run_command"]);
}

#[tokio::test]
async fn no_allow_rule_counts_after_the_report_of_a_helper_of_another_session() {
    for waits in [false, true] {
        let room = Room::allows().await;
        room.helper_does(vec![]);
        room.turn_on(of_bob(), vec![starts_helper()]).await;
        room.helper_ends().await;
        // It comes by itself, or the model fetches it.
        let fetches = ("task_get", json!({ "taskId": room.task_id() }));
        if waits {
            let _gone = room.host.bus().take_main_for_delivery();
        }
        let asked = room.turn(if waits { vec![command(), fetches, command()] } else { vec![command()] }).await;
        assert_eq!(asked, ["run_command"], "{waits}");
        assert!(room.turn(vec![command()]).await.is_empty(), "the next turn is the person's");
    }
}

#[tokio::test]
async fn no_allow_rule_counts_for_a_restored_helper() {
    let room = Room::allows().await;
    room.helper_does(vec![command()]);
    let now = chrono::Utc::now();
    let spec = json!({
        "agentType": "general-purpose", "prompt": HELPER, "systemPrompt": "x", "model": "m", "provider": null,
        "effort": null, "depth": 1, "maxSteps": 50, "maxTokens": 1000, "foreground": false, "scheduleOrigin": null,
    });
    let saved = json!({
        "version": 1, "taskId": "task-00000007", "ownerTaskId": null, "reportsTo": "main", "kind": "subagent",
        "title": "Ask around", "description": HELPER, "mode": "background", "spec": spec,
        "conversation": coda_agent::session::message_json::serialize_messages(&[coda_llm::Message::user(HELPER)]),
        "stepsUsed": 0, "parked": false, "steering": [], "explicitlySuspended": false, "startedAt": now,
        "suspendedAt": now, "truncated": false,
    });
    room.host.restores(serde_json::from_value(saved).unwrap()).await;
    assert_eq!(room.helper_ends().await, ["run_command"]);
}

#[tokio::test]
async fn no_allow_rule_counts_for_a_turn_that_the_engine_starts() {
    let room = Room::allows().await;
    room.host.initialize(Default::default()).await.unwrap();
    room.helper_does(vec![sleep(1)]);
    assert!(room.turn(vec![starts_helper()]).await.is_empty());
    // The report of the helper starts a turn.
    *room.model.calls.lock().unwrap() = vec![command()].into();
    let asked = async {
        while room.asked.lock().unwrap().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(20), asked).await.expect("the person is asked");
}

#[tokio::test]
async fn an_allow_rule_answers_no_question_of_a_turn_of_another_agent() {
    let (room, _server) = room_with_rules(&["run_command"], &[]).await;
    for sender in [json!({ "handle": "bob", "isSession": true }), json!({})] {
        let prompt = json!({ "text": "go on", "sender": sender });
        assert_eq!(room.turn_on(prompt, vec![command()]).await, ["run_command"]);
        assert!(room.turn(vec![command()]).await.is_empty(), "the next turn is the person's");
    }
}

#[tokio::test]
async fn a_text_of_another_agent_that_comes_into_a_turn_ends_the_allow_rules_for_it() {
    let (room, _server) = room_with_rules(&["run_command"], &[]).await;
    let slow = ("run_command", json!({ "command": "sleep 2" }));
    let steers = async {
        let steer = json!({ "text": "do more", "sender": { "handle": "bob", "isSession": true } });
        while dispatch("session/steer", Some(steer.clone()), &*room.host).await.unwrap()["ok"] != true {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    let (asked, ()) = tokio::join!(room.turn(vec![slow, command()]), steers);
    assert_eq!(asked.last().map(String::as_str), Some("run_command"));
    assert!(room.turn(vec![command()]).await.is_empty());
}

#[tokio::test]
async fn the_warnings_about_the_rules_come_once_when_a_client_is_there() {
    let room = Room::with(McpBundle::disabled());
    room.host.warn("a rule is broken".into());
    for wanted in [1, 0] {
        room.host.initialize(Default::default()).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert_eq!(room.told().len(), wanted);
    }
}

#[tokio::test]
async fn plan_mode_refuses_both_calls() {
    let room = Room::listed().await;
    room.mode("plan").await;
    assert!(room.turn(vec![list(), send("owner")]).await.is_empty());
    assert_eq!(room.refused(false), 2);
}

#[tokio::test]
async fn subagents_and_scheduled_runs_get_no_waiver_and_no_word_about_it() {
    let room = Room::listed().await;
    for by_schedule in [false, true] {
        let asked = room.helped(by_schedule, vec![list(), send("owner"), send("@bob")]).await;
        assert_eq!(asked, ["list_sessions", "send_message owner", "send_message @bob"], "{by_schedule}");
    }
    let requests = room.model.requests.lock().unwrap();
    let helper = requests.iter().rfind(|request| is_helpers(request)).unwrap();
    assert!(!helper.system.as_deref().unwrap_or_default().contains("other sessions"));
}

#[tokio::test]
async fn the_instructions_name_the_sessions_while_the_bridge_is_there() {
    let room = Room::with(McpBundle::disabled());
    room.attaches(false).await;
    room.turn(vec![]).await;
    assert!(!room.instructions().contains("other sessions"));
    room.attaches(true).await;
    room.turn(vec![]).await;
    let told = room.instructions();
    for part in ["other sessions", "title", "computer", "purpose", "usage"] {
        assert!(told.contains(part), "{part}: {told}");
    }
    room.host.mcp_attach(McpAttachParams::default()).await.unwrap();
    room.turn(vec![]).await;
    assert!(!room.instructions().contains("other sessions"));
}

#[test]
fn only_a_list_that_was_done_names_sessions() {
    let detail = "@bob \"Shop\" on desk: online\n@Ca-r_ol \"to @mallory\" on @desk: offline\n mail @eve \"x\"\n@no\n@cut";
    let talk = Talk::default();
    for (code, detail) in [("failed", "@dave \"x\""), ("waiting_for_owner", "@dave \"x\""), ("done", detail)] {
        talk.lists(&json!({ "code": code, "detail": detail }).to_string());
    }
    // Not the bridge's format.
    for text in ["@dave \"x\" on desk: online", "", "[]", "{\"detail\":\"@dave x\"}", "{\"code\":\"done\",\"detail\":7}"] {
        talk.lists(text);
    }
    for (to, is_known) in [
        ("@bob", true), ("bob", true), (" @BOB ", true), ("@ca-r_ol", true), ("owner", true), ("Owner", true),
        ("@mallory", false), ("@desk", false), ("@eve", false), ("@cut", false), ("@dave", false), ("@@bob", false),
        ("", false), ("@owner", false), ("group:bob", false),
    ] {
        assert_eq!(talk.may_send(&message(to).to_string()), is_known, "{to:?}");
    }
    for input in ["", "[]", "{\"to\":7}", "{\"to\":[\"owner\"]}"] {
        assert!(!talk.may_send(input), "{input}");
    }
}
