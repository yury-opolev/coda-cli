//! Remote control: this session is also a chat in push-messenger (`crate::remote`).
//!
//! The terminal decides the order. The chat is told what happens here from two places: the
//! reducer ([`App::remote_saw`]) and the engine's events ([`App::remote_passes`]). What the chat
//! wants waits in one list and runs between two loop iterations ([`App::remote_step`]). Open
//! requests and the state of the approvals are compared there too, so no way to change them can
//! be forgotten.

mod commands;

use std::collections::VecDeque;
use std::time::Duration;

use coda_client::Responder;
use coda_proto::jsonrpc::error_codes;
use coda_proto::messages::{method, server_method, PromptParams, SetPermissionModeParams, SteerResult};
use serde_json::{json, Value};
use tokio::sync::mpsc;

use super::{image, App};
use crate::api::view::Frame;
use crate::remote::history::{missed, newest, text_key, FromChat, Missed};
use crate::remote::link::{Link, LinkEvent, Origin, RemotePrompt, State};
use crate::remote::bridge::{self, Computer, Refusal};
use crate::state::{PendingPrompt, UiEvent};
use crate::transcript::NoticeLevel;

const HISTORY_WAIT: Duration = Duration::from_secs(20);
/// The mode in which each command and each change is asked for.
const ASKS: &str = "default";
/// The mode in which nothing is changed at all.
const PLANS: &str = "plan";
const BYPASS: &str = "bypassPermissions";

/// Something for the event loop, from the connection `run`.
pub(in crate::app) struct RemoteEvent {
    run: u64,
    what: Happened,
}

enum Happened {
    Link(LinkEvent),
    /// The history was read for the bridge.
    Read { read: u64, missed: Option<Missed>, responder: Responder },
    /// The newest complete entry after a turn.
    Newest(String),
    Computer { job: commands::Job, server: String, result: Result<Computer, Refusal> },
}

/// What the chat asked for and the session has not done yet.
enum Todo {
    Prompt(RemotePrompt),
    Answer { key: String, answer: Value },
}

/// A message for the chat while the history is read.
enum Held {
    Event(Frame),
    Prompt(Origin, String),
    Note(String),
}

/// How far the chat is.
enum Phase {
    /// The bridge did not ask for the history yet, so what happens now will be in it.
    Before,
    Reading(Vec<Held>),
    /// The history had every event up to `cursor`.
    Live { cursor: i64 },
}

struct Active {
    run: u64,
    session: String,
    link: Link,
    state: State,
    phase: Phase,
    /// Counts the reads of the history: only the last one is used.
    read: u64,
    /// The request that is open in the chat.
    asked: Option<String>,
    /// The mode and the goal that the chat knows.
    told: (String, bool),
    todo: VecDeque<Todo>,
    /// The first prompt of `todo` came when the turn was ending: it waits for the end.
    is_too_late: bool,
    /// Prompts of the chat whose turn runs.
    waiting: Vec<Responder>,
    /// What the bridge offers for the engine.
    tools: Option<Value>,
}

pub(in crate::app) struct Remote {
    tx: mpsc::UnboundedSender<RemoteEvent>,
    rx: Option<mpsc::UnboundedReceiver<RemoteEvent>>,
    runs: u64,
    active: Option<Active>,
    /// The engine's permission mode, from its last snapshot.
    mode: Option<String>,
    /// A goal was set and not taken back. The engine does not say when it is reached.
    pub(in crate::app) has_goal: bool,
    model: Option<String>,
    /// Who wrote the prompt that is given to the reducer next.
    writer: Option<Origin>,
    from_chat: FromChat,
    /// The user's mode, while the engine works on the text of another agent and asks for
    /// everything.
    lent: Option<String>,
    /// A command about the computer runs.
    job: Option<commands::Job>,
    /// The address of a new connection, to be kept.
    new_server: Option<String>,
    /// The user agreed to a restart for the tools. Each later restart has them too.
    wants_tools: bool,
    /// The tools that the engine has.
    engine_tools: Option<Value>,
    /// How often a bridge that died may be started again.
    restarts: u32,
    /// The session whose bridge is started again next.
    again: Option<String>,
}

impl Default for Remote {
    fn default() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            tx,
            rx: Some(rx),
            runs: 0,
            active: None,
            mode: None,
            has_goal: false,
            model: None,
            writer: None,
            from_chat: FromChat::new(),
            lent: None,
            job: None,
            new_server: None,
            wants_tools: false,
            engine_tools: None,
            restarts: 0,
            again: None,
        }
    }
}

impl Remote {
    /// The receiving end, for the event loop to select on. Taken once.
    pub(in crate::app) fn take_events(&mut self) -> mpsc::UnboundedReceiver<RemoteEvent> {
        self.rx.take().unwrap_or_else(|| mpsc::unbounded_channel().1)
    }

    /// The mode that the user chose. One that is not known counts as one without approvals.
    fn users_mode(&self) -> &str {
        self.lent.as_deref().or(self.mode.as_deref()).unwrap_or(BYPASS)
    }

    fn approvals_are_off(&self) -> bool {
        self.has_goal || !["default", "acceptEdits", "plan"].contains(&self.users_mode())
    }

    /// Passes a message on, or keeps it until the chat has what came before.
    fn tell(&mut self, message: Held) {
        let Some(active) = &mut self.active else { return };
        match &mut active.phase {
            Phase::Before => {}
            Phase::Reading(held) => held.push(message),
            Phase::Live { cursor } => send(&active.link, *cursor, message),
        }
    }
}

fn send(link: &Link, cursor: i64, message: Held) {
    match message {
        // An engine without numbers gives -1.
        Held::Event(frame) if frame.seq < 0 || frame.seq > cursor => {
            link.event(&frame.method, Some(frame.params));
        }
        Held::Event(_) => {}
        Held::Prompt(origin, text) => link.prompt(origin, &text),
        Held::Note(text) => link.note(&text),
    }
}

fn holds_prompt(answer: &Value, text: &str) -> bool {
    let entries = answer["entries"].as_array().map(Vec::as_slice).unwrap_or_default();
    entries.iter().any(|entry| entry["role"] == "user" && entry["text"].as_str() == Some(text.trim()))
}

fn request_of(prompt: &PendingPrompt) -> (&'static str, Value) {
    match prompt {
        PendingPrompt::Permission { tool, preview } => {
            (server_method::PERMISSION, json!({ "toolName": tool, "inputPreview": preview }))
        }
        PendingPrompt::Question { question, options, multi_select, allow_free_text, .. } => (
            server_method::QUESTION,
            json!({
                "question": question, "options": options, "multiSelect": multi_select,
                "allowFreeText": allow_free_text,
            }),
        ),
        PendingPrompt::PlanApproval { plan } => (server_method::PLAN_APPROVAL, json!({ "plan": plan })),
    }
}

/// The decision in `answer`; `None` when it does not fit the request.
fn decision(prompt: &PendingPrompt, answer: &Value) -> Option<(bool, Option<String>)> {
    match prompt {
        PendingPrompt::Permission { .. } => Some((answer.get("allow")?.as_bool()?, None)),
        PendingPrompt::PlanApproval { .. } => Some((answer.get("approve")?.as_bool()?, None)),
        PendingPrompt::Question { .. } => Some((true, Some(answer.get("answer")?.as_str()?.to_owned()))),
    }
}

impl App {
    /// This session is a chat from now on.
    fn remote_begins(&mut self, link: Link, mut events: mpsc::UnboundedReceiver<LinkEvent>) {
        self.remote.runs += 1;
        let (run, tx) = (self.remote.runs, self.remote.tx.clone());
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                let _ = tx.send(RemoteEvent { run, what: Happened::Link(event) });
            }
        });
        self.remote.active = Some(Active {
            run,
            session: self.state.session_id.clone().unwrap_or_default(),
            link,
            state: State::Connecting,
            phase: Phase::Before,
            read: 0,
            asked: None,
            told: (self.remote.users_mode().to_owned(), self.remote.has_goal),
            todo: VecDeque::new(),
            is_too_late: false,
            waiting: Vec::new(),
            tools: None,
        });
        self.remote_shows();
    }

    /// The session goes on in the terminal only.
    fn remote_ends(&mut self) {
        self.remote.active = None;
        self.remote.again = None;
        self.remote_shows();
    }

    fn remote_shows(&mut self) {
        self.state.remote = self.remote_status();
        self.dirty = true;
    }

    /// For the status line; `None`: remote control is off.
    fn remote_status(&self) -> Option<&'static str> {
        Some(match self.remote.active.as_ref()?.state {
            State::Connecting => "remote: connecting",
            State::Online => "remote: online",
            State::Offline => "remote: offline (retrying)",
        })
    }

    /// An event of the engine, as it came. Reasoning stays here.
    pub(in crate::app) fn remote_passes(&mut self, frame: &Frame) {
        if self.remote.active.is_some() && !frame.method.starts_with("event/thinking") {
            self.remote.tell(Held::Event(frame.clone()));
        }
    }

    /// What the reducer is about to apply.
    pub(in crate::app) fn remote_saw(&mut self, event: &UiEvent) {
        match event {
            UiEvent::Submitted { text } | UiEvent::Queued { text, .. } => {
                let origin = self.remote.writer.take().unwrap_or(Origin::Terminal);
                self.remote.tell(Held::Prompt(origin, text.clone()));
            }
            UiEvent::TurnFinished { interrupted, error } => {
                let Some(active) = &mut self.remote.active else { return };
                for responder in active.waiting.drain(..) {
                    responder.respond(json!({ "ok": error.is_none(), "interrupted": interrupted, "error": error }));
                }
                self.remote_marks_progress();
            }
            UiEvent::ModelChanged { id, .. } => self.remote_model(id.clone()),
            UiEvent::Snapshot(snapshot) => {
                self.remote.mode = Some(snapshot.config.next.permission_mode.clone());
                self.remote_model(snapshot.config.next.model.clone());
            }
            UiEvent::EngineAdopted => self.remote_has_another_engine(),
            _ => {}
        }
    }

    /// Another process: it reads the user's mode again, and counts its events from the start.
    fn remote_has_another_engine(&mut self) {
        self.remote.lent = None;
        self.remote.engine_tools = None;
        let Some(active) = &mut self.remote.active else { return };
        match &mut active.phase {
            Phase::Before => {}
            Phase::Live { cursor } => *cursor = -1,
            Phase::Reading(held) => {
                // What the old engine answers is refused, and the bridge asks once more.
                held.clear();
                active.read += 1;
            }
        }
        for responder in active.waiting.drain(..) {
            responder.fail(error_codes::INTERNAL_ERROR, "the engine was replaced");
        }
    }

    pub(in crate::app) fn remote_note(&mut self, text: &str) {
        self.remote.tell(Held::Note(text.to_owned()));
    }

    fn remote_model(&mut self, model: String) {
        let before = self.remote.model.replace(model.clone());
        if before.is_some_and(|before| before != model) {
            self.remote.tell(Held::Note(format!("Model: {model}.")));
        }
    }

    pub(in crate::app) fn on_remote_event(&mut self, event: RemoteEvent) {
        if let Happened::Computer { job, server, result } = event.what {
            return self.on_remote_computer(job, server, result);
        }
        let Some(active) = self.remote.active.as_mut().filter(|active| active.run == event.run) else {
            return;
        };
        match event.what {
            Happened::Newest(id) => active.link.entry(&id),
            Happened::Read { read, missed, responder } => self.remote_catches_up(read, missed, responder),
            Happened::Link(event) => self.on_link_event(event),
            Happened::Computer { .. } => {}
        }
    }

    fn on_link_event(&mut self, event: LinkEvent) {
        let Some(active) = &mut self.remote.active else { return };
        match event {
            LinkEvent::State { state, .. } => {
                active.state = state;
                self.remote_shows();
            }
            LinkEvent::Prompt(prompt) => active.todo.push_back(Todo::Prompt(prompt)),
            LinkEvent::Answer { key, answer } => active.todo.push_back(Todo::Answer { key, answer }),
            LinkEvent::Interrupt(responder) => {
                responder.respond(json!({ "ok": true }));
                if self.state.is_busy() {
                    self.notice("Stopped in push-messenger.", NoticeLevel::Info);
                    self.request_interrupt();
                }
            }
            LinkEvent::GetState(responder) => responder.respond(json!({ "model": self.state.model })),
            LinkEvent::History { after, limit, responder } => self.remote_reads(after, limit, responder),
            LinkEvent::Tools(tools) => {
                active.tools = Some(tools);
                self.offer_tools();
            }
            LinkEvent::Ended { code } => {
                let session = std::mem::take(&mut active.session);
                self.remote_ends();
                if code.is_none() && self.remote.restarts > 0 {
                    self.remote.restarts -= 1;
                    self.remote.again = Some(session);
                    return;
                }
                let why = code.map_or_else(
                    || "push-agent-bridge stopped, so remote control is off. This session goes on.".to_owned(),
                    |code| bridge::explain(&code),
                );
                self.notice(why, NoticeLevel::Warning);
            }
        }
    }

    fn remote_reads(&mut self, after: Option<String>, limit: usize, responder: Responder) {
        let Some(active) = &mut self.remote.active else { return };
        if !matches!(active.phase, Phase::Reading(_)) {
            active.phase = Phase::Reading(Vec::new());
        }
        active.read += 1;
        let (run, read, tx) = (active.run, active.read, self.remote.tx.clone());
        let (engine, from_chat) = (self.connection.clone(), self.remote.from_chat.clone());
        tokio::spawn(async move {
            let reading = missed(&engine, after.as_deref(), limit, &from_chat);
            let missed = tokio::time::timeout(HISTORY_WAIT, reading).await.ok().and_then(Result::ok);
            let _ = tx.send(RemoteEvent { run, what: Happened::Read { read, missed, responder } });
        });
    }

    fn remote_catches_up(&mut self, read: u64, missed: Option<Missed>, responder: Responder) {
        let Some(active) = &mut self.remote.active else { return };
        if active.read != read {
            return responder.fail(error_codes::INTERNAL_ERROR, "asked again");
        }
        let Phase::Reading(held) = std::mem::replace(&mut active.phase, Phase::Before) else { return };
        // Without an answer the chat says that something is only in the terminal, and goes on.
        let (answer, cursor) = missed.map_or((Value::Null, -1), |missed| (missed.answer, missed.cursor.unwrap_or(-1)));
        if answer.is_null() {
            responder.fail(error_codes::INTERNAL_ERROR, "the history cannot be read");
        } else {
            responder.respond(answer.clone());
        }
        for message in held {
            if !matches!(&message, Held::Prompt(_, text) if holds_prompt(&answer, text)) {
                send(&active.link, cursor, message);
            }
        }
        active.phase = Phase::Live { cursor };
        // A bridge that lost its connection lost its cards.
        active.asked = None;
        if !self.state.is_busy() {
            self.remote_marks_progress();
        }
    }

    /// After a turn the chat has all that the engine's history has.
    fn remote_marks_progress(&self) {
        let Some(active) = &self.remote.active else { return };
        if !matches!(active.phase, Phase::Live { .. }) {
            return;
        }
        let (run, tx, engine) = (active.run, self.remote.tx.clone(), self.connection.clone());
        tokio::spawn(async move {
            if let Ok(Ok(Some(id))) = tokio::time::timeout(HISTORY_WAIT, newest(&engine)).await {
                let _ = tx.send(RemoteEvent { run, what: Happened::Newest(id) });
            }
        });
    }

    /// Between two loop iterations: does what the chat asked for, and tells it what changed.
    pub(in crate::app) async fn remote_step(&mut self) {
        if !self.state.is_busy() {
            self.give_the_mode_back().await;
        }
        self.keep_remote_server().await;
        if let Some(session) = self.remote.again.take() {
            self.link_session(session).await;
        }
        let Some(active) = &self.remote.active else { return };
        if self.state.session_id.as_deref() != Some(active.session.as_str()) {
            self.remote_ends();
            let text = "This is another session now, so remote control is off. Run /remote-control to connect it.";
            self.notice(text, NoticeLevel::Info);
            return self.remote_connects_by_itself().await;
        }
        while self.remote_may_act() {
            let next = self.remote.active.as_mut().and_then(|active| active.todo.pop_front());
            match next {
                Some(Todo::Prompt(prompt)) => {
                    if let Some(active) = &mut self.remote.active {
                        active.is_too_late = false;
                    }
                    self.run_remote_prompt(prompt).await;
                }
                Some(Todo::Answer { key, answer }) => self.take_remote_answer(&key, &answer).await,
                None => break,
            }
        }
        self.remote_compares();
    }

    /// As for the user's own actions: not while the engine is read, replaced or gone.
    fn remote_may_act(&self) -> bool {
        let is_too_late = self.remote.active.as_ref().is_some_and(|active| active.is_too_late);
        self.engine_connected
            && !self.must_hold()
            && self.restart.is_none()
            && self.restarted.is_none()
            && !(is_too_late && self.state.is_busy())
    }

    /// Opens and closes cards, and tells a change of the approvals.
    fn remote_compares(&mut self) {
        let mode = self.remote.users_mode().to_owned();
        let has_goal = self.remote.has_goal;
        let Some(active) = &mut self.remote.active else { return };
        if !matches!(active.phase, Phase::Live { .. }) {
            return;
        }
        let current = self.pending.current();
        let key = current.map(|request| request.key());
        if active.asked != key {
            if let Some(gone) = &active.asked {
                active.link.resolved(gone);
            }
            if let (Some(key), Some(request)) = (&key, current) {
                let (method, params) = request_of(&request.prompt);
                active.link.ask(key, method, params);
            }
            active.asked = key;
        }
        if active.told != (mode.clone(), has_goal) {
            active.link.approvals(&mode, has_goal);
            active.told = (mode, has_goal);
        }
    }

    async fn take_remote_answer(&mut self, key: &str, answer: &Value) {
        let Some(request) = self.pending.current().filter(|request| request.key() == key) else { return };
        let Some((allowed, answer)) = decision(&request.prompt, answer) else { return };
        // The card is closed already: nothing is left to tell about it.
        if let Some(active) = &mut self.remote.active {
            active.asked = None;
        }
        self.retire_prompt_surface();
        self.notice("Answered in push-messenger:", NoticeLevel::Info);
        self.answer_prompt(allowed, answer, Vec::new()).await;
    }

    /// A text from the chat. It is always text for the engine: a `/` or a `!` at its start means
    /// nothing, and the draft in the composer stays as it is.
    async fn run_remote_prompt(&mut self, prompt: RemotePrompt) {
        if prompt.origin == Origin::Agent && !self.ask_for_everything().await {
            let why = "approvals are off in this session";
            return prompt.responder.fail(error_codes::INVALID_REQUEST, why);
        }
        if self.state.is_busy() {
            self.steer_remote_prompt(prompt).await;
        } else {
            self.start_remote_prompt(prompt);
        }
    }

    fn start_remote_prompt(&mut self, prompt: RemotePrompt) {
        let RemotePrompt { text, images, origin, is_steer, responder, .. } = prompt;
        let shown = shown_text(&text, images.len());
        let params = serde_json::to_value(PromptParams { text: Some(text), images }).unwrap_or_default();
        match self.connection.send_request(method::PROMPT, Some(params)) {
            Ok(turn) => {
                self.remote_writes(origin, &shown);
                self.apply(UiEvent::Submitted { text: shown });
                self.turn = Some(turn);
                match &mut self.remote.active {
                    Some(active) if !is_steer => active.waiting.push(responder),
                    _ => responder.respond(json!({ "ok": true })),
                }
            }
            Err(error) => responder.fail(error_codes::INTERNAL_ERROR, error.to_string()),
        }
    }

    async fn steer_remote_prompt(&mut self, prompt: RemotePrompt) {
        let mut params = json!({ "text": prompt.text });
        if !prompt.images.is_empty() {
            params["images"] = json!(prompt.images);
        }
        let answer = self.ask::<Value>(method::STEER, Some(params)).await.ok();
        let read = answer.and_then(|answer| Some((serde_json::from_value::<SteerResult>(answer.clone()).ok()?, answer)));
        let Some((result, answer)) = read else {
            // It may be on its way: it is not sent again.
            return prompt.responder.fail(error_codes::INTERNAL_ERROR, "the engine did not confirm it");
        };
        if !result.ok && matches!(result.rejected_reason.as_deref(), Some("noActiveTurn" | "turnEnding")) {
            // Too late for this turn: it is the first of the next one.
            if let Some(active) = &mut self.remote.active {
                active.todo.push_front(Todo::Prompt(prompt));
                active.is_too_late = true;
            }
            return;
        }
        if result.ok {
            let shown = shown_text(&prompt.text, prompt.images.len());
            self.remote_writes(prompt.origin, &shown);
            self.apply(UiEvent::Queued { text: shown, id: result.message_id, images: prompt.images });
        }
        match &mut self.remote.active {
            // The bridge saw no turn: it waits for the end of the one that has its text.
            Some(active) if result.ok && !prompt.is_steer => active.waiting.push(prompt.responder),
            _ => prompt.responder.respond(answer),
        }
    }

    fn remote_writes(&mut self, origin: Origin, text: &str) {
        self.remote.from_chat.insert(text_key(text));
        let from = if origin == Origin::Agent { "From another agent, through push-messenger:" } else { "From push-messenger:" };
        self.notice(from, NoticeLevel::Info);
        self.remote.writer = Some(origin);
    }

    /// Before the engine reads the text of another agent: each command and each change is asked
    /// for until the turn ends. `false`: the approvals are off, or the engine did not agree.
    async fn ask_for_everything(&mut self) -> bool {
        if self.remote.approvals_are_off() {
            return false;
        }
        let mode = self.remote.mode.clone().unwrap_or_default();
        if mode == ASKS || mode == PLANS {
            return true;
        }
        let agreed = self.set_engine_mode(ASKS).await;
        if agreed {
            self.remote.lent = Some(mode);
        }
        agreed
    }

    async fn give_the_mode_back(&mut self) {
        let Some(mode) = self.remote.lent.clone() else { return };
        // Changed in the terminal meanwhile: that is what the user wants now.
        if self.remote.mode.as_deref() != Some(ASKS) {
            self.remote.lent = None;
        } else if self.remote_may_act() {
            if !self.set_engine_mode(&mode).await {
                self.notice("The engine still asks for everything. Set your mode with /permissions.", NoticeLevel::Warning);
            }
            self.remote.lent = None;
        }
    }

    async fn set_engine_mode(&mut self, mode: &str) -> bool {
        let params = serde_json::to_value(SetPermissionModeParams { mode: mode.to_owned() }).ok();
        let answer = self.ask::<Value>(method::SET_PERMISSION_MODE, params).await;
        let agreed = answer.is_ok_and(|answer| answer["ok"] == true);
        if agreed {
            self.remote.mode = Some(mode.to_owned());
        }
        agreed
    }
}

/// The transcript names pictures; the engine gets them.
fn shown_text(text: &str, images: usize) -> String {
    match (text.trim().is_empty(), images) {
        (_, 0) => text.to_owned(),
        (true, count) => format!("[{}]", image::image_count_label(count)),
        (false, count) => format!("{text}\n[{}]", image::image_count_label(count)),
    }
}

#[cfg(test)]
mod tests;
