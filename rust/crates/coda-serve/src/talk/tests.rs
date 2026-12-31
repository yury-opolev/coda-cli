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
        tokio::spawn(async move {
            while let Some(frame) = frames.recv().await {
                let text = String::from_utf8(frame).unwrap();
                let frame: Value = serde_json::from_str(text.split_once("\r\n\r\n").unwrap().1).unwrap();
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
        Self { host, model, asked, _dir: dir }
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
        room.host.deny_rules().add_deny(["mcp__push_send_message", "mcp__push_send_file"].map(PermissionRule::parse));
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

#[test]
fn the_deny_rules_are_read_from_the_settings() {
    let rules = deny_rules(&json!({ "permissions": { "deny": ["mcp__push_list_sessions", 7], "allow": ["x"] } }));
    assert!(rules.find_matched_rule("mcp__push_list_sessions", "{}").is_some());
    assert!(rules.find_matched_rule("x", "{}").is_none());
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
