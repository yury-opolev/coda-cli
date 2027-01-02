//! The live connection to `push-agent-bridge attach`. The terminal is in the role of `coda serve`
//! here: it sends events and requests, and the bridge sends prompts and answers.
//!
//! The bridge gets a short list of methods. Everything else is refused, so nothing in the chat
//! can change the permission mode or the session. A bridge that is gone never answers for the
//! user: its requests stay open in the terminal.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use coda_client::{connect, Connection, Inbound, Responder};
use coda_proto::jsonrpc::{error_codes, RequestId};
use coda_proto::messages::{method, PromptSender, WireImage};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::bridge::without_window;
use super::requests::{own_session, Standing};

/// The version of the attach protocol.
const PROTOCOL: u32 = 1;
/// How many ids of taken prompts are remembered. A repeated one is not run again.
const REMEMBERED: usize = 256;

/// How the session introduces itself.
#[derive(Debug, Clone)]
pub struct Hello {
    pub reference: String,
    pub folder: PathBuf,
    pub title: String,
    pub permission_mode: String,
    pub has_goal: bool,
    /// The engine takes images, with a steer too.
    pub images: bool,
}

/// Who wrote a prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Terminal,
    /// The user, in push-messenger.
    Remote,
    /// Another agent of the user.
    Agent,
    Schedule,
}

impl Origin {
    fn wire(self) -> &'static str {
        match self {
            Self::Terminal => "terminal",
            Self::Remote => "remote",
            Self::Agent => "agent",
            Self::Schedule => "schedule",
        }
    }
}

/// The connection of the bridge to push-messenger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Connecting,
    Online,
    /// The bridge tries again by itself.
    Offline,
}

/// A prompt from the chat.
#[derive(Debug)]
pub struct RemotePrompt {
    pub id: String,
    pub text: String,
    pub images: Vec<WireImage>,
    pub origin: Origin,
    /// Who wrote it, when the bridge says so.
    pub sender: Option<PromptSender>,
    /// The bridge saw a turn running.
    pub is_steer: bool,
    pub standing: Standing,
    /// Answered when the prompt's turn ends.
    pub responder: Responder,
}

impl RemotePrompt {
    /// The handle of the person's other session that wrote it.
    pub fn session(&self) -> Option<String> {
        own_session(self.sender.as_ref()).filter(|_| self.origin == Origin::Agent)
    }
}

/// What comes from the bridge.
#[derive(Debug)]
pub enum LinkEvent {
    State { state: State, code: Option<String> },
    /// An MCP server for the engine: `{name, command, args, env}`.
    Tools(Value),
    Prompt(RemotePrompt),
    Interrupt(Responder),
    GetState(Responder),
    History { after: Option<String>, limit: usize, responder: Responder },
    /// The chat answered the request `key`.
    Answer { key: String, answer: Value },
    /// What became of the last message to another session.
    Delivery { handle: String, title: String, state: String },
    /// The bridge did not pass on a text of another session.
    Refused { handle: String, title: String },
    /// The bridge is gone, or cannot go on; `None`: it gave no reason.
    Ended { code: Option<String> },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PromptParams {
    #[serde(default)]
    text: String,
    prompt_id: String,
    origin: String,
    #[serde(default)]
    images: Vec<WireImage>,
    /// Read apart: one that cannot be read must not lose the text.
    #[serde(default)]
    sender: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HistoryParams {
    after_id: Option<String>,
    limit: usize,
}

/// The requests that are open in the chat too, by our own key.
type Open = Arc<Mutex<HashMap<String, RequestId>>>;

/// The bridge of this session. Dropping it closes the pipes, and the bridge then goes offline in
/// order and ends by itself.
#[derive(Debug)]
pub struct Link {
    connection: Connection,
    events: mpsc::UnboundedSender<LinkEvent>,
    open: Open,
    /// The name that the session has in push-messenger.
    pub name: String,
    /// What the bridge knows; there after its greeting.
    features: Arc<OnceLock<Vec<String>>>,
    /// Ends when the program has ended.
    gone: Option<JoinHandle<()>>,
}

impl Drop for Link {
    fn drop(&mut self) {
        self.connection.close();
    }
}

impl Link {
    /// Starts the bridge for the session of `hello`.
    pub fn start(
        bridge: &Path,
        server: &str,
        hello: &Hello,
    ) -> std::io::Result<(Self, mpsc::UnboundedReceiver<LinkEvent>)> {
        let mut process = Command::new(bridge);
        // Not killed on drop: it has to sign out. A terminal that crashes closes the pipe too.
        process
            .args(["attach", "--server", server])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        without_window(&mut process);
        let mut child = process.spawn()?;
        let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(std::io::ErrorKind::BrokenPipe.into());
        };
        let gone = tokio::spawn(async move {
            let _ = child.wait().await;
        });
        let (mut link, events) = Self::over(output, input, hello);
        link.gone = Some(gone);
        Ok((link, events))
    }

    pub(crate) fn over<R, W>(output: R, input: W, hello: &Hello) -> (Self, mpsc::UnboundedReceiver<LinkEvent>)
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (connection, inbound, _tasks) = connect(output, input);
        let (events, received) = mpsc::unbounded_channel();
        let params = json!({
            "protocolVersion": PROTOCOL,
            "sessionRef": hello.reference,
            "folder": hello.folder,
            "title": hello.title,
            "permissionMode": hello.permission_mode,
            "hasGoal": hello.has_goal,
            "images": hello.images,
            "gatesSessions": true,
        });
        let features = Arc::default();
        tokio::spawn(read(connection.clone(), params, inbound, events.clone(), Arc::clone(&features)));
        let name = hello.title.clone();
        (Self { connection, events, open: Open::default(), name, features, gone: None }, received)
    }

    /// Whether the bridge knows `feature`. `None`: it did not greet yet.
    pub fn offers(&self, feature: &str) -> Option<bool> {
        self.features.get().map(|features| features.iter().any(|known| known == feature))
    }

    /// The person gave the session another name. Without a connection the bridge keeps it.
    pub fn title(&self, title: &str) {
        self.tell("attach/title", json!({ "title": title }));
    }

    /// Whether the bridge leaves the requests of other sessions to this session. `false`: a bridge
    /// of before. `None`: it did not greet yet.
    pub fn gates(&self) -> Option<bool> {
        self.offers("gate")
    }

    /// Whether the bridge shows a text of each length to its end before its card can allow anything.
    pub fn takes_long_texts(&self) -> bool {
        self.offers("longTexts") == Some(true)
    }

    /// Tells what becomes of the prompt `id` of another session. A bridge of before gets nothing.
    pub fn prompt_state(&self, id: &str, state: &str) {
        if self.gates() == Some(true) {
            self.tell("attach/promptState", json!({ "promptId": id, "state": state }));
        }
    }

    /// Ends the bridge. The answer ends when the program has signed out and is gone.
    pub fn end(mut self) -> Option<JoinHandle<()>> {
        self.gone.take()
    }

    fn tell(&self, method: &str, params: Value) {
        let _ = self.connection.notify(method, Some(params));
    }

    /// Passes an event of the engine on as it is.
    pub fn event(&self, method: &str, params: Option<Value>) {
        let _ = self.connection.notify(method, params);
    }

    /// A prompt began. It has no id: it is not in the engine's history yet, so it is no progress.
    pub fn prompt(&self, origin: Origin, text: &str) {
        self.tell("attach/prompt", json!({ "origin": origin.wire(), "text": text }));
    }

    /// The chat has all of the transcript up to the entry `id`.
    pub fn entry(&self, id: &str) {
        self.tell("attach/entry", json!({ "id": id }));
    }

    pub fn note(&self, text: &str) {
        self.tell("attach/note", json!({ "text": text }));
    }

    pub fn approvals(&self, permission_mode: &str, has_goal: bool) {
        let params = json!({ "permissionMode": permission_mode, "hasGoal": has_goal });
        self.tell("attach/approvals", params);
    }

    /// Opens a request in the chat too. An answer comes as [`LinkEvent::Answer`]. No answer, a
    /// refusal or a lost bridge says nothing: the terminal still asks.
    pub fn ask(&self, key: &str, method: &str, params: Value) {
        let Ok((id, answer)) = self.connection.send_request_with_id(method, Some(params)) else {
            return;
        };
        lock(&self.open).insert(key.to_owned(), id);
        let (events, open, key) = (self.events.clone(), Arc::clone(&self.open), key.to_owned());
        tokio::spawn(async move {
            let answer = answer.await;
            // Closed here meanwhile: then the answer is late and changes nothing.
            let was_open = lock(&open).remove(&key).is_some();
            if let (true, Ok(Ok(answer))) = (was_open, answer) {
                let _ = events.send(LinkEvent::Answer { key, answer });
            }
        });
    }

    /// The request `key` was answered in the terminal, or is gone: its card closes.
    pub fn resolved(&self, key: &str) {
        if let Some(id) = lock(&self.open).remove(key) {
            self.tell("attach/requestResolved", json!({ "id": id }));
        }
    }
}

fn lock(open: &Open) -> std::sync::MutexGuard<'_, HashMap<String, RequestId>> {
    open.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Greets the bridge and reads what it sends until it is gone.
async fn read(
    connection: Connection,
    hello: Value,
    mut inbound: mpsc::UnboundedReceiver<Inbound>,
    events: mpsc::UnboundedSender<LinkEvent>,
    features: Arc<OnceLock<Vec<String>>>,
) {
    let Ok(greeting) = connection.request("attach/hello", Some(hello)).await else {
        // A bridge without `attach` ends at once; one with another protocol refuses.
        let _ = events.send(LinkEvent::Ended { code: Some("too_old".to_owned()) });
        return connection.close();
    };
    let known = greeting.get("features").and_then(Value::as_array);
    let known = known.into_iter().flatten().filter_map(Value::as_str).map(str::to_owned);
    let _ = features.set(known.collect());
    let mut taken = VecDeque::new();
    let mut code = None;
    while let Some(message) = inbound.recv().await {
        let event = match message {
            Inbound::Notification { method, params } => notified(&method, params.unwrap_or_default()),
            Inbound::Request { method, params, responder } => {
                asked(&method, params.unwrap_or_default(), responder, &mut taken)
            }
        };
        match event {
            // It waits for us to read this, and then it ends.
            Some(LinkEvent::Ended { code: why }) => {
                code = why;
                connection.close();
                break;
            }
            Some(event) => {
                let _ = events.send(event);
            }
            None => {}
        }
    }
    let _ = events.send(LinkEvent::Ended { code });
}

fn notified(method: &str, params: Value) -> Option<LinkEvent> {
    match method {
        "attach/state" => {
            let code = params.get("code").and_then(Value::as_str).map(str::to_owned);
            let state = match params.get("state")?.as_str()? {
                "online" => State::Online,
                "connecting" => State::Connecting,
                "failed" => return Some(LinkEvent::Ended { code }),
                _ => State::Offline,
            };
            Some(LinkEvent::State { state, code })
        }
        "attach/tools" => Some(LinkEvent::Tools(params)),
        "attach/delivery" | "attach/refused" => {
            let text = |key: &str| params.get(key).and_then(Value::as_str).unwrap_or_default().to_owned();
            let (handle, title) = (text("handle"), text("title"));
            Some(match method {
                "attach/delivery" => LinkEvent::Delivery { handle, title, state: text("state") },
                _ => LinkEvent::Refused { handle, title },
            })
        }
        _ => None,
    }
}

fn asked(
    method: &str,
    params: Value,
    responder: Responder,
    taken: &mut VecDeque<String>,
) -> Option<LinkEvent> {
    let is_steer = method == method::STEER;
    match method {
        method::PROMPT | method::STEER => {
            let read = serde_json::from_value::<PromptParams>(params).ok();
            let origin = read.as_ref().and_then(|params| origin_of(&params.origin));
            let (Some(params), Some(origin)) = (read, origin) else {
                responder.fail(error_codes::INVALID_PARAMS, "not a prompt");
                return None;
            };
            if taken.contains(&params.prompt_id) {
                responder.respond(json!({ "ok": true, "duplicate": true }));
                return None;
            }
            if taken.len() == REMEMBERED {
                taken.pop_front();
            }
            taken.push_back(params.prompt_id.clone());
            let PromptParams { text, prompt_id: id, images, mut sender, .. } = params;
            // What the bridge does not know is `null`: it counts as missing.
            if let Some(sender) = sender.as_object_mut() {
                sender.retain(|_, value| !value.is_null());
            }
            let sender = serde_json::from_value(sender).ok();
            let standing = Standing::default();
            Some(LinkEvent::Prompt(RemotePrompt { id, text, images, origin, sender, is_steer, standing, responder }))
        }
        method::INTERRUPT => Some(LinkEvent::Interrupt(responder)),
        method::GET_STATE => Some(LinkEvent::GetState(responder)),
        method::GET_HISTORY => match serde_json::from_value::<HistoryParams>(params) {
            Ok(HistoryParams { after_id: after, limit }) => {
                Some(LinkEvent::History { after, limit, responder })
            }
            Err(_) => {
                responder.fail(error_codes::INVALID_PARAMS, "not a history request");
                None
            }
        },
        _ => {
            responder.fail(error_codes::METHOD_NOT_FOUND, "method not allowed");
            None
        }
    }
}

/// Only the user and the user's agents write from the chat.
fn origin_of(text: &str) -> Option<Origin> {
    match text {
        "remote" => Some(Origin::Remote),
        "agent" => Some(Origin::Agent),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
