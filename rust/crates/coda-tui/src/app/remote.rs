//! Remote control: this session is also a chat in push-messenger (`crate::remote`).
//!
//! The terminal decides the order. The chat is told what happens here from two places: the
//! reducer ([`App::remote_saw`]) and the engine's events ([`App::remote_passes`]). What the chat
//! wants waits in one list and runs between two loop iterations ([`App::remote_step`]). Open
//! requests and the state of the approvals are compared there too, so no way to change them can
//! be forgotten.

mod again;
mod commands;
mod gate;
mod names;
mod news;
mod turns;

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use coda_client::Responder;
use coda_proto::events::event_method;
use coda_proto::jsonrpc::error_codes;
use coda_proto::state::StateSnapshot;
use coda_proto::messages::{method, server_method, PromptParams, PromptSender, SetPermissionModeParams, SteerResult};
use serde_json::{json, Value};
use tokio::sync::mpsc;

use super::{image, App};
use gate::Gate;
pub(in crate::app) use again::resumes;
use again::Otherwise;
pub(in crate::app) use names::named_by;
use names::Untold;
use news::News;
pub(in crate::app) use turns::Stop;
use turns::{send_turn, turn_at, Turns};
use crate::api::requests::RequestKey;
use crate::api::view::{parse_state_frame, Frame};
use crate::remote::history::{missed, newest, text_key, FromChat, Missed};
use crate::remote::kept::Change;
use crate::remote::link::{Link, LinkEvent, Origin, RemotePrompt, State};
use coda_client::Connection;
use coda_proto::mcp::{McpAttachResult, McpAttachedServer};
use crate::api::mcp_attach;
use crate::remote::requests::{label_of, visible_line, Pass, Verdict};
use crate::render::{untrusted, untrusted_line};
use crate::remote::bridge::{self, Computer, Refusal};
use crate::state::{PendingPrompt, UiEvent};
use crate::surface::question::QuestionView;
use crate::transcript::NoticeLevel;

const TOOLS_WAIT: Duration = Duration::from_secs(60);
const HISTORY_WAIT: Duration = Duration::from_secs(20);
/// The mode in which each command and each change is asked for.
const ASKS: &str = "default";
/// The mode in which nothing is changed at all.
const PLANS: &str = "plan";
const BYPASS: &str = "bypassPermissions";
const NO_PROVIDER: &str = "No provider is connected in this session, so nothing can run. Your text waits until somebody \
                           connects one at the computer, with /login. To take it back, send /stop.";
/// The whole text of a request follows its start within this.
const WHOLE_TEXT_WAIT: Duration = Duration::from_secs(3);
/// A steer that came too early or too late is tried again after this.
const STEER_AGAIN: Duration = Duration::from_millis(500);
/// The engine reads the report of a task at once. Without a turn after this, there is none.
const REPORT_WAIT: Duration = Duration::from_secs(3);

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
    /// A time is up: the step after this looks again.
    Look,
    Computer { job: commands::Job, server: String, result: Result<Computer, Refusal> },
    /// Whether the session of before was connected.
    Looked(again::Looked),
    /// A change of the list of the sessions that connect again.
    Saved { change: Change, result: Result<bool, String> },
    /// Whether another window went on with the session.
    Checked { check: u64, result: Result<bool, String> },
    /// Whether the engine took the tools.
    Tools(Result<McpAttachResult, String>),
    /// The computer waits until its user approves the key with this thumbprint.
    Approve(String),
}

/// A message for the chat while the history is read.
enum Held {
    Event(Frame),
    Prompt(Origin, String),
    Note(String),
    /// The first activity of a turn that ran when the reading began.
    Turn(Value),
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
    server: String,
    /// It is in the list of the sessions that connect again.
    is_kept: bool,
    /// It is online, and nobody knows yet whether it may have the chat.
    is_unsure: bool,
    /// Counts the checks of that: only the last one is used.
    checks: u64,
    /// How many of them in a row had no answer.
    failed_checks: u8,
    /// The next one is due then, and nothing of the chat begins before it.
    check_at: Option<Instant>,
    /// The bridge asked for the history meanwhile.
    history: Option<(Option<String>, usize, Responder)>,
    link: Link,
    state: State,
    phase: Phase,
    /// Counts the reads of the history: only the last one is used.
    read: u64,
    /// The request that is open in the chat.
    asked: Option<String>,
    /// The mode and the goal that the chat knows.
    told: (String, bool),
    prompts: VecDeque<RemotePrompt>,
    /// Requests of other sessions that wait for the person, in the order in which they came.
    requests: VecDeque<RemotePrompt>,
    /// The request whose question is open in the chat.
    question: Option<String>,
    /// The sessions whose requests the person allowed until the end of the connection.
    allowed: HashSet<String>,
    /// Apart from the prompts: a turn can wait for an answer while a prompt waits for the turn.
    answers: VecDeque<(String, Value)>,
    /// The first prompt is not steered before this.
    not_before: Option<Instant>,
    /// The engine whose events the chat gets, and the number of the last one.
    engine: Option<String>,
    last_seen: i64,
    /// The turn that the chat knows to run.
    told_turn: Option<String>,
    /// Messages of the chat that the model did not get, and the chat knows it.
    unsent: HashSet<String>,
    /// Prompts of the chat whose turn runs.
    waiting: Vec<Responder>,
    /// The user did not turn the tools off.
    takes_tools: bool,
    /// Whether the chat was there before this connection. `None`: the bridge did not say yet.
    is_known: Option<bool>,
    /// The bridge's tools for the engine: with them the session sees the user's other sessions.
    tools: Option<McpAttachedServer>,
}

struct ToolChange {
    run: u64,
    engine: Connection,
    /// `None`: the engine loses them.
    tools: Option<McpAttachedServer>,
}

/// The user's mode, while the engine has another one.
struct Lent {
    mode: String,
    /// The one that the engine has: each command is asked for, or refused.
    to: &'static str,
}

/// Whom a turn or a task works for.
///
/// The default is a turn that the engine began by itself, or one whose beginning nobody saw: it earns
/// nothing. Only a prompt of the person and a text of another session make one that earns.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct WorksFor {
    /// Another agent, as the person reads it; `None`: the person, or nobody knows.
    who: Option<String>,
    /// The sessions behind it. What goes back to one of them answers it, and earns no free text.
    behind: BTreeSet<String>,
    /// Where it came from is known, also of all that it got since. Then a message to a session earns one free
    /// text of it.
    earns: bool,
}

/// A text of another agent on its way into a turn.
struct Joins {
    who: String,
    session: Option<String>,
    behind: BTreeSet<String>,
    is_answer: bool,
}

impl WorksFor {
    fn begun_by_a_known_one() -> Self {
        Self { earns: true, ..Self::default() }
    }

    /// The model got a text in this turn. An answer adds nobody to the person's own turn but the sessions
    /// that it was fetched for.
    fn add(&mut self, text: Joins) {
        let only_answers = text.is_answer && self.who.is_none();
        if only_answers && text.behind.is_empty() {
            return;
        }
        self.behind.extend(text.behind);
        self.behind.extend(text.session.filter(|_| !only_answers));
        self.who = Some(text.who);
    }

    fn join(&mut self, other: &Self) {
        self.behind.extend(other.behind.iter().cloned());
        self.who = other.who.clone().or(self.who.take());
        self.earns &= other.earns;
    }
}

/// The time of a lent mode: from the first text of another agent until the work on it and its tasks end. It
/// can outlast the turn, and a turn of the person can begin meanwhile.
struct Visit {
    lent: Option<Lent>,
    /// For what its tasks do and ask.
    works_for: WorksFor,
    /// One of the texts is from another session of the user.
    is_session: bool,
    /// A task began meanwhile.
    had_tasks: bool,
    quiet_since: Option<Instant>,
}

pub(in crate::app) struct Remote {
    tx: mpsc::UnboundedSender<RemoteEvent>,
    rx: Option<mpsc::UnboundedReceiver<RemoteEvent>>,
    runs: u64,
    active: Option<Active>,
    /// The engine's permission mode, from its last snapshot.
    mode: Option<String>,
    /// The engine keeps a goal until it is cleared, also when it was reached.
    has_goal: bool,
    /// The goal was cleared, and the turn that runs still has it.
    goal_is_ending: bool,
    /// The outcome of a turn is on its way to the reducer.
    pub(in crate::app) outcome_is_due: bool,
    pub(in crate::app) turns: Turns,
    /// The request of which only the start is here, when the chat hears of it, and whether it did.
    short_since: Option<(u64, Instant, bool)>,
    /// The chat was told that nothing can run now.
    is_signed_out_told: bool,
    /// A turn ran at the last look, also one that the engine started by itself.
    was_busy: bool,
    model: Option<String>,
    /// Who wrote the prompt that is given to the reducer next.
    writer: Option<Origin>,
    from_chat: FromChat,
    visit: Option<Visit>,
    /// Whom the turn that runs works for; between turns, whom the next one of the engine's own would.
    works_for: WorksFor,
    /// For whom each task works, by its number, also after its end.
    owners: HashMap<String, WorksFor>,
    /// Texts in the engine's queue that the model did not read yet.
    unread: Vec<(String, Joins)>,
    gate: Gate,
    /// How many texts came since the start of Coda. An answer to an old question fits no new one.
    came: u64,
    news: News,
    /// When the person last pressed a key or pasted.
    pub(in crate::app) last_key: Option<Instant>,
    /// A question came up while the person was typing: the next one waits longer.
    is_typing: bool,
    /// What was typed then is in the message box, and the person may not know it: the first Enter does
    /// not send it.
    holds_enter: bool,
    /// That Enter came.
    has_held_enter: bool,
    /// The question that the person closed, with what they ticked, wrote and attached, by its key.
    kept: Option<(RequestKey, QuestionView)>,
    /// The request on the screen: that of `state.prompt`. An answer goes to this one or to none.
    pub(in crate::app) shown: Option<RequestKey>,
    /// The person closed the dialog of the engine without an answer.
    is_prompt_aside: bool,
    /// The person wants to see the requests that wait now.
    is_called: bool,
    /// The loop looks again at this time whether the keyboard rests.
    looks_at: Option<Instant>,
    /// The texts of other agents that went into the running turn, by their number in the engine's
    /// queue, and the session that wrote each.
    steered: Vec<(String, Option<String>)>,
    /// The person gave a name that the chat may not have yet.
    untold: Option<Untold>,
    /// The sessions that were a chat since the start of Coda.
    chats: HashSet<String>,
    /// The user read that the bridge is too old for the requests of other sessions.
    is_update_told: bool,
    /// The running tasks, from each event of the engine. The terminal's own list can miss one that
    /// a snapshot covers.
    tasks: BTreeSet<String>,
    /// A command about the computer runs.
    job: Option<commands::Job>,
    /// The last `/remote-clean` took its sessions out of the list.
    has_forgotten: bool,
    /// The address of a new connection, to be kept.
    new_server: Option<String>,
    /// To the task that gives the engine its tools and takes them away.
    tool_changes: Option<mpsc::UnboundedSender<ToolChange>>,
    /// How often a bridge that died may be started again.
    restarts: u32,
    /// The session whose bridge is started again next.
    again: Option<String>,
    /// Not before this.
    again_at: Option<Instant>,
    /// The user opened a session of before, and nobody looked yet whether it was connected.
    pub(in crate::app) is_resumed: bool,
    /// The session of before that connects again, until it did.
    comes_back: Option<again::ComesBack>,
    looked: Option<again::Looked>,
    /// Counts them: only the last one is used.
    looks: u64,
    /// The server of the connection whose bridge is started again.
    again_server: Option<String>,
    /// The connection whose bridge is started again was in the list. What was taken out since stays out.
    was_kept: bool,
    /// To the list of the sessions that connect again.
    saves: Option<again::Saves>,
    /// The user read that the list cannot be written.
    is_loss_told: bool,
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
            goal_is_ending: false,
            outcome_is_due: false,
            turns: Turns::default(),
            short_since: None,
            is_signed_out_told: false,
            was_busy: false,
            model: None,
            writer: None,
            from_chat: FromChat::new(),
            visit: None,
            works_for: WorksFor::default(),
            owners: HashMap::new(),
            unread: Vec::new(),
            gate: Gate::default(),
            came: 0,
            news: News::default(),
            last_key: None,
            is_typing: false,
            holds_enter: false,
            has_held_enter: false,
            kept: None,
            shown: None,
            is_prompt_aside: false,
            is_called: false,
            looks_at: None,
            steered: Vec::new(),
            untold: None,
            chats: HashSet::new(),
            is_update_told: false,
            tasks: BTreeSet::new(),
            job: None,
            has_forgotten: false,
            new_server: None,
            tool_changes: None,
            restarts: 0,
            again: None,
            again_at: None,
            is_resumed: false,
            comes_back: None,
            looked: None,
            looks: 0,
            again_server: None,
            was_kept: false,
            saves: None,
            is_loss_told: false,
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
        self.lent().map(|lent| lent.mode.as_str()).or(self.mode.as_deref()).unwrap_or(BYPASS)
    }

    fn lent(&self) -> Option<&Lent> {
        self.visit.as_ref()?.lent.as_ref()
    }

    fn set_lent(&mut self, lent: Option<Lent>) {
        if let Some(visit) = &mut self.visit {
            visit.lent = lent;
        }
    }

    fn approvals_are_off(&self) -> bool {
        self.has_goal || !["default", "acceptEdits", "plan"].contains(&self.users_mode())
    }

    /// Wakes the event loop after `time`.
    fn look_after(&self, time: Duration) {
        let tx = self.tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(time).await;
            let _ = tx.send(RemoteEvent { run: 0, what: Happened::Look });
        });
    }

    /// Passes a message on, or keeps it until the chat has what came before.
    fn tell(&mut self, message: Held) {
        let Some(active) = &mut self.active else { return };
        match &mut active.phase {
            Phase::Before => {}
            Phase::Reading(held) => held.push(message),
            Phase::Live { cursor } => send(&active.link, &mut active.told_turn, *cursor, message),
        }
    }
}

fn send(link: &Link, told_turn: &mut Option<String>, cursor: i64, message: Held) {
    match message {
        Held::Event(frame) if [event_method::ACTIVITY, event_method::TURN_ENDED].contains(&frame.method.as_str()) => {
            send_turn(link, told_turn, cursor, frame);
        }
        // An engine without numbers gives -1.
        Held::Event(frame) if frame.seq < 0 || frame.seq > cursor => {
            link.event(&frame.method, Some(frame.params));
        }
        Held::Event(_) => {}
        Held::Prompt(origin, text) => link.prompt(origin, &text),
        Held::Note(text) => link.note(&text),
        Held::Turn(first) => send_turn(link, told_turn, cursor, Frame::new(event_method::ACTIVITY, Some(first))),
    }
}

/// Whether the answer has the prompt already. Each new entry of it stands for one prompt.
fn holds_prompt(recent: &mut Vec<String>, text: &str) -> bool {
    let place = recent.iter().position(|recent| recent == text.trim());
    place.map(|place| recent.remove(place)).is_some()
}

/// The engine's name of a mode that the user chose here.
fn wire_mode(chosen: &str) -> &'static str {
    match chosen {
        "default" => ASKS,
        "acceptEdits" => "acceptEdits",
        "plan" => PLANS,
        _ => BYPASS,
    }
}

/// A request for the chat: all of its text, with a mark for each hidden character. The options stay as they
/// are, because the answer is one of them.
fn request_of(prompt: &PendingPrompt) -> (&'static str, Value) {
    let visible = |text: &str| coda_render::text::visible(text).0;
    match prompt {
        PendingPrompt::Permission { tool, preview } => {
            (server_method::PERMISSION, json!({ "toolName": visible(tool), "inputPreview": visible(preview) }))
        }
        PendingPrompt::Question { question, options, multi_select, allow_free_text, .. } => (
            server_method::QUESTION,
            json!({
                "question": visible(question), "options": options, "multiSelect": multi_select,
                "allowFreeText": allow_free_text,
            }),
        ),
        PendingPrompt::PlanApproval { plan } => (server_method::PLAN_APPROVAL, json!({ "plan": visible(plan) })),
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
    fn remote_begins(
        &mut self,
        link: Link,
        mut events: mpsc::UnboundedReceiver<LinkEvent>,
        server: String,
        takes_tools: bool,
    ) {
        self.remote.runs += 1;
        let was_kept = self.remote.was_kept;
        self.remote_tries_no_more();
        let (run, tx) = (self.remote.runs, self.remote.tx.clone());
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                let _ = tx.send(RemoteEvent { run, what: Happened::Link(event) });
            }
        });
        let session = self.state.session_id.clone().unwrap_or_default();
        self.remote.active = Some(Active {
            run,
            is_known: self.remote.chats.contains(&session).then_some(true),
            session,
            server,
            is_kept: was_kept,
            is_unsure: false,
            checks: 0,
            failed_checks: 0,
            check_at: None,
            history: None,
            link,
            state: State::Connecting,
            phase: Phase::Before,
            read: 0,
            asked: None,
            told: (self.remote.users_mode().to_owned(), self.remote.has_goal),
            prompts: VecDeque::new(),
            requests: VecDeque::new(),
            question: None,
            allowed: HashSet::new(),
            answers: VecDeque::new(),
            not_before: None,
            engine: self.view.engine_instance_id().map(str::to_owned),
            last_seen: -1,
            told_turn: None,
            unsent: HashSet::new(),
            waiting: Vec::new(),
            takes_tools,
            tools: None,
        });
        self.remote_greets_with_the_name();
        self.clear_old_news();
        self.remote_shows();
    }

    /// The session goes on in the terminal only.
    fn remote_ends(&mut self) {
        self.remote_stops();
        self.remote_tries_no_more();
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
            State::Online if self.remote.active.as_ref()?.is_unsure => "remote: connecting",
            State::Online => "remote: online",
            State::Offline => "remote: offline (retrying)",
        })
    }

    /// An event of the engine as it came, before the terminal's own fence: that one drops what a
    /// snapshot covers, and the chat gets no snapshot. Reasoning stays here.
    pub(in crate::app) fn remote_passes(&mut self, method: &str, params: Option<&Value>) {
        self.remote_counts_tasks(method, params);
        if method == event_method::STEERING_DELIVERED {
            let ids = params.and_then(|params| params["messageIds"].as_array()).cloned().unwrap_or_default();
            self.model_read(|id| ids.iter().any(|read| read == id));
        }
        if method == event_method::TURN_COMPLETE {
            self.remote.turns.has_completed();
        }
        if method == event_method::TURN_ENDED {
            // The engine can begin one of its own before anybody here sees that it rests.
            self.remote.works_for.earns = false;
        }
        if method == event_method::AGENT_MESSAGE_DELIVERED {
            let items = params.and_then(|params| params["items"].as_array()).into_iter().flatten();
            for item in items {
                let owner = item["taskId"].as_str().and_then(|task| self.remote.owners.get(task));
                self.remote.works_for.join(&owner.cloned().unwrap_or_default());
            }
        }
        let frame = Frame::new(method, params.cloned());
        let is_of_turn = method == event_method::ACTIVITY || method == event_method::TURN_ENDED;
        let Some(active) = &mut self.remote.active else {
            if is_of_turn {
                self.remote_passes_turn(frame);
            }
            return;
        };
        let engine = frame.params.get("engineInstanceId").and_then(Value::as_str);
        if engine.is_some() && engine != active.engine.as_deref() {
            active.engine = engine.map(str::to_owned);
            self.remote_has_another_engine();
        }
        let Some(active) = &mut self.remote.active else { return };
        if frame.seq >= 0 {
            let has_hole = active.last_seen >= 0 && frame.seq > active.last_seen + 1;
            active.last_seen = active.last_seen.max(frame.seq);
            if has_hole {
                // It can have told that the model read a text, and of what.
                self.remote.works_for.earns = false;
                self.model_read(|_| true);
                self.remote_note("Something got lost here. The terminal shows all of it.");
            }
        }
        if is_of_turn {
            return self.remote_passes_turn(frame);
        }
        self.remote_sees_messages(method, params);
        let is_for_the_chat =
            !frame.method.starts_with("event/thinking") && parse_state_frame(&frame.method, &frame.params).is_none();
        if is_for_the_chat {
            self.remote.tell(Held::Event(frame));
        }
    }

    fn remote_counts_tasks(&mut self, method: &str, params: Option<&Value>) {
        let has_begun = method == event_method::TASK_STARTED;
        if !has_begun && method != event_method::TASK_COMPLETED {
            return;
        }
        let Some(task) = params.and_then(|params| params.get("taskId")).and_then(Value::as_str) else { return };
        if has_begun {
            let text = |key: &str| params.and_then(|params| params.get(key)).and_then(Value::as_str);
            let is_scheduled = text("kind") == Some("scheduled");
            if !is_scheduled {
                // What a run of a schedule calls is not among the events.
                self.remote.tasks.insert(task.to_owned());
            }
            let works_for = match text("ownerTaskId") {
                Some(owner) => self.remote.owners.get(owner).cloned().unwrap_or_default(),
                // It belongs to no turn, whenever it begins.
                None if is_scheduled => WorksFor::default(),
                None => self.remote.works_for.clone(),
            };
            if let Some(visit) = self.remote.visit.as_mut().filter(|_| works_for.who.is_some()) {
                visit.had_tasks = true;
            }
            self.remote.owners.insert(task.to_owned(), works_for);
        } else {
            self.remote.tasks.remove(task);
            // The turn can read the result before it is delivered. Of a run of a schedule it gets nothing.
            if let Some(owner) = self.remote.owners.get(task).filter(|owner| owner.who.is_some()) {
                self.remote.works_for.join(owner);
            }
        }
    }

    /// The user chose a mode in the terminal: it holds now, whatever was lent.
    pub(in crate::app) fn remote_mode_chosen(&mut self, chosen: &str) {
        let before = self.remote.mode.replace(wire_mode(chosen).to_owned());
        self.remote.set_lent(None);
        let is_visited = self.remote.visit.as_ref().is_some_and(|visit| visit.is_session);
        if is_visited && self.remote.mode != before && self.remote.mode.as_deref() == Some(BYPASS) {
            let text = "A request of another session runs now. It goes on without a question for each command. \
                        Esc twice stops it.";
            self.notice(text, NoticeLevel::Warning);
        }
    }

    /// A goal was set or cleared. A running turn keeps the one that it began with.
    pub(in crate::app) fn remote_goal(&mut self, is_set: bool) {
        self.remote.goal_is_ending = !is_set && self.remote.has_goal && !self.session_rests();
        self.remote.has_goal = is_set || self.remote.goal_is_ending;
    }

    /// No turn runs, and none is about to be ended here. The engine says that it is ready before
    /// it answers the prompt.
    fn session_rests(&self) -> bool {
        !self.state.is_busy() && self.turn.is_none() && !self.remote.outcome_is_due
    }

    /// What the reducer is about to apply.
    pub(in crate::app) fn remote_saw(&mut self, event: &UiEvent) {
        match event {
            UiEvent::Submitted { text } | UiEvent::Queued { text, .. } | UiEvent::QueuedByAnother { text, .. } => {
                self.remote.was_busy = true;
                let origin = self.remote.writer.take().unwrap_or(Origin::Terminal);
                if matches!(event, UiEvent::Submitted { .. }) && origin != Origin::Agent {
                    self.remote.works_for = WorksFor::begun_by_a_known_one();
                }
                if matches!(event, UiEvent::Submitted { .. }) {
                    self.remote.turns.prompt_begins();
                }
                self.remote.tell(Held::Prompt(origin, text.clone()));
            }
            UiEvent::TurnFinished { interrupted, error } => {
                self.remote.outcome_is_due = false;
                if self.remote.turns.prompt_ends() {
                    self.remote_tells_an_empty_turn();
                }
                let Some(active) = &mut self.remote.active else { return };
                for responder in active.waiting.drain(..) {
                    responder.respond(json!({ "ok": error.is_none(), "interrupted": interrupted, "error": error }));
                }
            }
            UiEvent::ModelChanged { id, .. } => self.remote_model(id.clone()),
            UiEvent::Snapshot(snapshot) => {
                self.remote.mode = Some(snapshot.config.next.permission_mode.clone());
                self.remote_model(snapshot.config.next.model.clone());
                self.remote_passes_snapshot(snapshot);
            }
            UiEvent::EngineAdopted => {
                if let Some(active) = &mut self.remote.active {
                    active.engine = self.view.engine_instance_id().map(str::to_owned);
                }
                self.remote_has_another_engine();
                self.remote_gives_tools();
            }
            UiEvent::EngineDisconnected => self.remote_loses_engine(),
            _ => {}
        }
    }

    /// Another process: it has no goal, reads the user's mode again, and counts its events from the
    /// start.
    pub(in crate::app) fn remote_has_another_engine(&mut self) {
        self.remote.visit = None;
        self.remote.works_for = WorksFor::default();
        self.remote.unread.clear();
        self.remote.kept = None;
        self.remote.has_goal = false;
        self.remote.goal_is_ending = false;
        self.remote.news.is_forgotten();
        self.remote.tasks.clear();
        self.remote.owners.clear();
        if let Some(Active { phase: Phase::Reading(held), .. }) = &mut self.remote.active {
            // The end that Coda made for a turn of the old engine is told by nobody else.
            held.retain(Held::is_made_end);
        }
        self.remote_turns_of_another_engine();
        let Some(active) = &mut self.remote.active else { return };
        active.last_seen = -1;
        match &mut active.phase {
            Phase::Before => {}
            Phase::Live { cursor } => *cursor = -1,
            // What the old engine answers is refused, and the bridge asks once more.
            Phase::Reading(_) => active.read += 1,
        }
        for responder in active.waiting.drain(..) {
            responder.fail(error_codes::INTERNAL_ERROR, "the engine was replaced");
        }
    }

    /// The engine takes the tools while it runs. They have no part in what the session is allowed.
    fn remote_gives_tools(&mut self) {
        let Some(active) = &self.remote.active else { return };
        // The engine of another session: remote control of this one is about to end.
        if self.state.session_id.as_deref() != Some(active.session.as_str()) {
            return;
        }
        let (run, tools) = (active.run, active.tools.clone());
        if tools.is_some() {
            self.remote_changes_tools(run, tools);
        }
    }

    /// One change after the other: the engine works on several requests at once, and the last one
    /// must be the one that holds.
    fn remote_changes_tools(&mut self, run: u64, tools: Option<McpAttachedServer>) {
        let tx = self.remote.tx.clone();
        let changes = self.remote.tool_changes.get_or_insert_with(|| {
            let (changes, mut next) = mpsc::unbounded_channel::<ToolChange>();
            tokio::spawn(async move {
                while let Some(ToolChange { run, engine, tools }) = next.recv().await {
                    let result = match tokio::time::timeout(TOOLS_WAIT, mcp_attach(&engine, tools)).await {
                        Ok(answer) => answer.map_err(|error| error.to_string()),
                        Err(_) => Err("The engine did not answer.".to_owned()),
                    };
                    let _ = tx.send(RemoteEvent { run, what: Happened::Tools(result) });
                }
            });
            changes
        });
        let _ = changes.send(ToolChange { run, engine: self.connection.clone(), tools });
    }

    /// Without an active session nobody hears how it went.
    fn remote_stops(&mut self) -> Option<Active> {
        self.remote_loses_requests();
        self.remote.gate = Gate::default();
        self.remote.comes_back = None;
        let active = self.remote.active.take()?;
        if active.tools.is_some() {
            self.remote_changes_tools(0, None);
        }
        Some(active)
    }

    fn remote_has_tools(&mut self, result: Result<McpAttachResult, String>) {
        let why = match result {
            Ok(result) if result.ok => return,
            Ok(result) => result.error.unwrap_or_default(),
            Err(why) => why,
        };
        let text = format!("This session cannot see your other sessions. {}", untrusted_line(&why));
        self.notice(text, NoticeLevel::Warning);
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
        if let Happened::Approve(thumbprint) = &event.what {
            return self.on_remote_approval(thumbprint);
        }
        if let Happened::Looked(looked) = event.what {
            self.remote.looked = Some(looked);
            return;
        }
        if let Happened::Saved { change, result } = event.what {
            return self.on_remote_saved(&change, result);
        }
        let Some(active) = self.remote.active.as_mut().filter(|active| active.run == event.run) else {
            return;
        };
        match event.what {
            Happened::Newest(id) => active.link.entry(&id),
            Happened::Read { read, missed, responder } => self.remote_catches_up(read, missed, responder),
            Happened::Link(event) => self.on_link_event(event),
            Happened::Checked { check, result } => self.on_remote_checked(check, result),
            Happened::Tools(result) => self.remote_has_tools(result),
            Happened::Look
            | Happened::Looked(_)
            | Happened::Saved { .. }
            | Happened::Approve(_)
            | Happened::Computer { .. } => {}
        }
    }

    fn on_link_event(&mut self, event: LinkEvent) {
        let Some(active) = &mut self.remote.active else { return };
        match event {
            LinkEvent::State { state, .. } => {
                active.state = state;
                match state {
                    State::Online => {
                        self.remote.chats.insert(active.session.clone());
                        self.remote_checks();
                    }
                    State::Offline => self.remote_is_away(),
                    State::Connecting => {}
                }
                self.remote_shows();
            }
            LinkEvent::Prompt(prompt) => self.remote_gets(prompt),
            LinkEvent::Delivery { handle, title, state } => self.on_remote_delivery(&handle, &title, &state),
            LinkEvent::Refused { handle, title } => {
                let label = label_of(&title, &handle);
                let text = format!("A message of session {label} was not delivered: approvals are off here.");
                self.notice(text, NoticeLevel::Warning);
            }
            LinkEvent::Answer { key, answer } => active.answers.push_back((key, answer)),
            LinkEvent::Interrupt(responder) => {
                // Without a turn the engine would stop the next one. One that tells of no turns is only busy.
                let runs = match self.state.core_lifecycle {
                    Some(_) => self.remote.turns.runs(),
                    None => self.state.is_busy(),
                };
                // It also stops what was written before it and has not begun.
                let mut is_dropped = self.remote_drops_requests();
                let Some(active) = &mut self.remote.active else { return };
                for prompt in active.prompts.drain(..) {
                    is_dropped = true;
                    prompt.responder.respond(json!({ "ok": true, "interrupted": true }));
                }
                responder.respond(json!({ "ok": true, "stopped": runs || is_dropped }));
                if runs {
                    self.notice("Stopped in push-messenger.", NoticeLevel::Info);
                    // At once: behind a text that the person typed it would stop the turn of that text.
                    self.interrupt();
                }
            }
            LinkEvent::GetState(responder) => responder.respond(json!({ "model": self.state.model })),
            LinkEvent::History { after, limit, responder } if active.is_unsure => {
                active.history = Some((after, limit, responder));
                // What happens now comes after the history, or is in it.
                if !matches!(active.phase, Phase::Reading(_)) {
                    active.phase = Phase::Reading(self.remote.turns.first().into_iter().collect());
                }
            }
            LinkEvent::History { after, limit, responder } => self.remote_reads(after, limit, responder),
            LinkEvent::Tools(_) if !active.takes_tools => {}
            LinkEvent::Tools(tools) => {
                active.tools = serde_json::from_value(tools).ok();
                self.remote_gives_tools();
            }
            LinkEvent::Ended { code } => {
                let session = std::mem::take(&mut active.session);
                let server = std::mem::take(&mut active.server);
                let was_kept = active.is_kept;
                self.remote_loses_requests();
                let gate = std::mem::take(&mut self.remote.gate);
                let comes_back = self.remote.comes_back.take();
                self.remote_ends();
                self.remote.comes_back = comes_back;
                match code.as_deref() {
                    Some("computer_disconnected") => {
                        self.remote_saves(Change::DropServer { server: server.clone(), session: None }, None);
                    }
                    Some("session_deleted") => self.remote_saves(Change::Drop { session: session.clone() }, None),
                    _ => {}
                }
                if self.remote_waits_for_its_place(code.as_deref()) {
                    self.remote.gate = gate;
                    return;
                }
                if code.is_none() && self.remote.restarts > 0 {
                    self.remote.gate = gate;
                    self.remote.restarts -= 1;
                    self.remote.again = Some(session);
                    self.remote.was_kept = was_kept;
                    self.remote.again_server = Some(server);
                    return;
                }
                let why = code.map_or_else(
                    || "push-agent-bridge stopped, so remote control is off. This session goes on.".to_owned(),
                    |code| bridge::explain(&code),
                );
                self.not_connected(why);
            }
        }
    }

    fn remote_reads(&mut self, after: Option<String>, limit: usize, responder: Responder) {
        let Some(active) = &mut self.remote.active else { return };
        // Of a new chat the bridge names no entry.
        active.is_known.get_or_insert(after.is_some());
        if !matches!(active.phase, Phase::Reading(_)) {
            active.phase = Phase::Reading(self.remote.turns.first().into_iter().collect());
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
        let (answer, cursor, mut recent) = missed.map_or((Value::Null, -1, Vec::new()), |missed| {
            (missed.answer, missed.cursor.unwrap_or(-1), missed.recent)
        });
        if answer.is_null() {
            responder.fail(error_codes::INTERNAL_ERROR, "the history cannot be read");
        } else {
            responder.respond(answer.clone());
        }
        let mut turn = None;
        for message in held {
            turn_at(&mut turn, cursor, &message);
            let is_in_history = match &message {
                Held::Prompt(_, text) => holds_prompt(&mut recent, text),
                Held::Event(frame) => frame.seq >= 0 && frame.seq <= cursor,
                Held::Turn(_) => continue,
                Held::Note(_) => false,
            };
            if !is_in_history {
                // The turn that runs at the end of the history comes before all that is new.
                let first = turn.take().map(Held::Turn);
                first.into_iter().for_each(|first| send(&active.link, &mut active.told_turn, cursor, first));
            }
            if !(is_in_history && matches!(message, Held::Prompt(..))) {
                send(&active.link, &mut active.told_turn, cursor, message);
            }
        }
        if let Some(first) = turn {
            send(&active.link, &mut active.told_turn, cursor, Held::Turn(first));
        }
        active.phase = Phase::Live { cursor };
        // A bridge that lost its connection lost its cards.
        active.asked = None;
        active.question = None;
        if self.session_rests() {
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
        if let Some(action) = self.surfaces.due() {
            // On the heap: the event loop's own future would outgrow the stack of the main thread.
            Box::pin(self.surface_action(action)).await;
        }
        if self.session_rests() {
            let had_a_turn = self.remote.was_busy;
            self.remote.steered.clear();
            self.remote_rests().await;
            self.remote.unread.clear();
            // The next turn is the engine's own until somebody begins one. That of a visit earns nothing too.
            self.remote.works_for = self.remote.visit.as_ref().map(|visit| visit.works_for.clone()).unwrap_or_default();
            self.tell_the_model(had_a_turn).await;
        } else {
            self.remote.was_busy = true;
            if let Some(visit) = &mut self.remote.visit {
                visit.quiet_since = None;
            }
        }
        self.keep_remote_server().await;
        self.remote_comes_back().await;
        self.remote_tells_that_it_is_away();
        if self.remote.again_at.is_none_or(|time| Instant::now() >= time) {
            self.remote.again_at = None;
            let again = self.remote.again.take().filter(|session| self.is_this_session(session));
            // A connection that is there stays.
            match again.filter(|_| self.remote.active.is_none()) {
                Some(_) if self.remote.comes_back.is_some() => self.remote_looks(Otherwise::Gone),
                Some(session) => self.link_session(session, None).await,
                None => {}
            }
        }
        let Some(active) = &self.remote.active else {
            self.remote_looks_back(Otherwise::Nothing);
            return self.remote_shows_question();
        };
        if self.state.session_id.as_deref() != Some(active.session.as_str()) {
            self.remote_ends();
            if !self.remote_looks_back(Otherwise::Switched) {
                self.remote_is_another_session().await;
            }
            return;
        }
        self.remote.is_resumed = false;
        let is_due = active.is_unsure && active.check_at.is_some_and(|time| Instant::now() >= time);
        if is_due {
            self.remote_checks();
        }
        while self.remote_may_act() {
            let active = self.remote.active.as_mut().filter(|active| !active.is_unsure);
            let Some((key, answer)) = active.and_then(|active| active.answers.pop_front()) else {
                break;
            };
            self.take_remote_answer(&key, &answer).await;
        }
        self.remote_decides_again();
        while self.remote_may_act() && (self.session_rests() || self.state.is_busy()) {
            let rests = self.session_rests();
            let Some(active) = &mut self.remote.active else { break };
            let is_later = |time: Option<Instant>| time.is_some_and(|time| Instant::now() < time);
            if active.is_unsure || is_later(active.check_at) || !rests && is_later(active.not_before) {
                break;
            }
            if active.prompts.is_empty() {
                break;
            }
            // A text that goes into a running turn replaces nothing.
            let begins = self.turn.is_none() && !self.remote.outcome_is_due;
            if begins && !self.remote_may_begin().await {
                break;
            }
            let Some(active) = &mut self.remote.active else { break };
            let Some(prompt) = active.prompts.pop_front() else { break };
            active.not_before = None;
            self.run_remote_prompt(prompt).await;
        }
        self.remote_tells_that_nothing_runs();
        self.remote_compares();
        self.remote_tells_of_a_start();
        self.remote_shows_question();
        self.remote_tells_name();
        self.remote_tells_of_an_old_bridge();
    }

    /// Nobody is signed in here, so a text of the chat waits. Without this line its author would hear nothing
    /// at all.
    fn remote_tells_that_nothing_runs(&mut self) {
        if self.engine_connected {
            self.remote.is_signed_out_told = false;
            return;
        }
        let Some(active) = &self.remote.active else { return };
        if active.prompts.is_empty() || !matches!(active.phase, Phase::Live { .. }) {
            return;
        }
        let sessions = active.prompts.iter().filter(|prompt| prompt.session().is_some() && !prompt.standing.is_told);
        for id in sessions.map(|prompt| prompt.id.clone()).collect::<Vec<_>>() {
            self.tell_request(&id, "waiting");
        }
        let Some(active) = &mut self.remote.active else { return };
        active.prompts.iter_mut().for_each(|prompt| prompt.standing.is_told = true);
        let is_persons = active.prompts.iter().any(|prompt| prompt.origin == Origin::Remote);
        if is_persons && !std::mem::replace(&mut self.remote.is_signed_out_told, true) {
            self.remote_note(NO_PROVIDER);
        }
    }

    /// No turn runs: closes what belonged to the last one, also when the engine had started it.
    async fn remote_rests(&mut self) {
        if std::mem::take(&mut self.remote.goal_is_ending) {
            self.remote.has_goal = false;
        }
        self.give_the_mode_back().await;
        if !std::mem::take(&mut self.remote.was_busy) {
            return;
        }
        let Some(active) = &mut self.remote.active else { return };
        for responder in active.waiting.drain(..) {
            responder.respond(json!({ "ok": true }));
        }
        let from_chat = &self.remote.from_chat;
        let unsent: Vec<_> = self
            .state
            .unsent
            .iter()
            .filter(|message| from_chat.contains(&text_key(&message.text)))
            .filter(|message| active.unsent.insert(message.id.clone().unwrap_or_default()))
            .map(|message| format!("The turn ended before the model read this. Send it again if you still want it:\n{}", message.text))
            .collect();
        for note in unsent {
            self.remote_note(&note);
        }
        self.remote_marks_progress();
    }

    /// As for the user's own actions: not while the engine is read, replaced or gone.
    fn remote_may_act(&self) -> bool {
        self.engine_connected && !self.must_hold() && self.restart.is_none() && self.restarted.is_none()
    }

    /// Opens and closes cards, and tells a change of the approvals.
    fn remote_compares(&mut self) {
        let mode = self.remote.users_mode().to_owned();
        let has_goal = self.remote.has_goal;
        let Some(active) = &mut self.remote.active else { return };
        if !matches!(active.phase, Phase::Live { .. }) {
            return;
        }
        // One of which only the start is here gets no card: a phone could allow it.
        let current = self.pending.current().filter(|request| request.only_start().is_none());
        let key = current.map(|request| request.card());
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
        self.remote_compares_question();
    }

    /// The whole text of a request comes right after its start. When it does not, the chat hears of it.
    fn remote_tells_of_a_start(&mut self) {
        let current = self.pending.current().filter(|request| request.only_start().is_some());
        let Some((id, prompt)) = current.map(|request| (request.id(), request.prompt.clone())) else {
            self.remote.short_since = None;
            return;
        };
        let (due, is_told) = match self.remote.short_since {
            Some((known, due, is_told)) if known == id => (due, is_told),
            _ => {
                self.remote.look_after(WHOLE_TEXT_WAIT);
                (Instant::now() + WHOLE_TEXT_WAIT, false)
            }
        };
        let tells = !is_told && Instant::now() >= due;
        self.remote.short_since = Some((id, due, is_told || tells));
        if tells {
            let what = match &prompt {
                PendingPrompt::Permission { tool, .. } => format!("permission to use {}", visible_line(tool)),
                _ => "approval of a plan".to_owned(),
            };
            self.remote_note(&format!(
                "Coda asks for {what}. Only the start of the request is here, so nobody can allow it. Deny it at the computer."
            ));
        }
    }

    async fn take_remote_answer(&mut self, key: &str, answer: &Value) {
        if self.take_session_answer(key, answer) {
            return;
        }
        let Some(request) = self.pending.current().filter(|request| request.card() == key) else { return };
        let Some((allowed, answer)) = decision(&request.prompt, answer) else { return };
        // The answer has the form of this request, whatever the screen shows.
        self.state.prompt = Some(request.prompt.clone());
        self.remote.shown = self.current_request();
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
        if prompt.origin == Origin::Agent {
            let is_session = prompt.session().is_some();
            // What holds now, not what the last snapshot said.
            let is_known = self.learn_the_mode().await;
            let verdict = if is_known { self.remote_verdict(&prompt) } else { Verdict::Refuse };
            match verdict {
                Verdict::Ask => return self.put_off_request(prompt),
                Verdict::Refuse if is_session => {
                    return self.refuse_request(prompt, if is_known { "closed" } else { "refused" });
                }
                Verdict::Take if is_session && self.remote.approvals_are_off() => self.begin_visit(true),
                Verdict::Take if self.ask_for_everything(is_session).await => {}
                _ => {
                    let why = "approvals are off in this session";
                    return prompt.responder.fail(error_codes::INVALID_REQUEST, why);
                }
            }
        }
        if self.state.is_busy() {
            self.steer_remote_prompt(prompt).await;
        } else {
            self.start_remote_prompt(prompt);
        }
    }

    fn start_remote_prompt(&mut self, prompt: RemotePrompt) {
        let from = self.remote_source(&prompt);
        let session = prompt.session();
        let joins = joins(&prompt);
        let sender = writer(&prompt);
        let RemotePrompt { id, text, images, origin, is_steer, responder, .. } = prompt;
        let shown = shown_text(origin, session.is_some(), &text, images.len());
        let key = text_key(&text);
        let params = serde_json::to_value(PromptParams { text: Some(text), images, sender }).unwrap_or_default();
        match self.connection.send_request(method::PROMPT, Some(params)) {
            Ok(turn) => {
                self.remote_writes(origin, from, key, &shown);
                self.apply(UiEvent::Submitted { text: shown });
                if let Some(text) = joins {
                    // The first text of a turn: also an answer makes it a turn for its session.
                    let is_session = text.session.is_some();
                    self.remote.works_for = WorksFor { earns: is_session, ..WorksFor::default() };
                    self.remote_works_for(Joins { is_answer: false, ..text });
                }
                self.turn = Some(turn);
                if session.is_some() {
                    self.tell_request(&id, "taken");
                }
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
        if let Some(sender) = writer(&prompt) {
            params["sender"] = json!(sender);
        }
        let answer = self.ask::<Value>(method::STEER, Some(params)).await.ok();
        let read = answer.and_then(|answer| Some((serde_json::from_value::<SteerResult>(answer.clone()).ok()?, answer)));
        let Some((result, answer)) = read else {
            // It may be on its way: it is not sent again.
            return prompt.responder.fail(error_codes::INTERNAL_ERROR, "the engine did not confirm it");
        };
        if !result.ok && matches!(result.rejected_reason.as_deref(), Some("noActiveTurn" | "turnEnding")) {
            // The turn begins or ends right now: it goes into this one a little later, or it is the
            // first of the next one.
            if let Some(active) = &mut self.remote.active {
                active.prompts.push_front(prompt);
                active.not_before = Some(Instant::now() + STEER_AGAIN);
                self.remote.look_after(STEER_AGAIN);
            }
            return;
        }
        if prompt.session().is_some() {
            self.tell_request(&prompt.id, if result.ok { "taken" } else { "refused" });
        }
        if result.ok {
            let shown = shown_text(prompt.origin, prompt.session().is_some(), &prompt.text, prompt.images.len());
            self.remote_writes(prompt.origin, self.remote_source(&prompt), text_key(&prompt.text), &shown);
            match (joins(&prompt), &result.message_id) {
                (Some(text), Some(id)) => self.remote.unread.push((id.clone(), text)),
                (Some(text), None) => self.remote_works_for(text),
                (None, _) => {}
            }
            if let (Origin::Agent, Some(id)) = (prompt.origin, &result.message_id) {
                let session = prompt.session().map(|_| gate::label(&prompt));
                self.remote.steered.push((id.clone(), session));
            }
            let (id, images) = (result.message_id, prompt.images);
            self.apply(if prompt.origin == Origin::Agent {
                UiEvent::QueuedByAnother { text: shown, id, images }
            } else {
                UiEvent::Queued { text: shown, id, images }
            });
        }
        match &mut self.remote.active {
            // The bridge saw no turn: it waits for the end of the one that has its text.
            Some(active) if result.ok && !prompt.is_steer => active.waiting.push(prompt.responder),
            _ => prompt.responder.respond(answer),
        }
    }

    /// The line above a text of the chat.
    fn remote_source(&self, prompt: &RemotePrompt) -> String {
        if prompt.origin != Origin::Agent {
            return "From push-messenger:".to_owned();
        }
        let who = who_is(prompt);
        let asks = if self.remote.approvals_are_off() { "" } else { ". Each command and each change is asked for" };
        format!("From {who}, through push-messenger{asks}:")
    }

    fn remote_writes(&mut self, origin: Origin, from: String, key: String, shown: &str) {
        // The history has the text without the count of the pictures, the list of unsent
        // messages has it with the count.
        self.remote.from_chat.extend([key, text_key(shown)]);
        self.notice(from, NoticeLevel::Info);
        self.remote.writer = Some(origin);
    }

    /// Asks the engine for its mode. `false`: it did not say.
    async fn learn_the_mode(&mut self) -> bool {
        let state = self.ask::<StateSnapshot>(method::GET_STATE, Some(json!({}))).await;
        let Ok(state) = state else { return false };
        let mode = state.config.next.permission_mode;
        if self.remote.lent().is_some_and(|lent| lent.to != mode) {
            self.remote.set_lent(None);
        }
        self.remote.mode = Some(mode);
        true
    }

    /// The model has this text now. What it does from here on is for its session too.
    fn remote_works_for(&mut self, text: Joins) {
        self.remote.works_for.add(text);
        if let Some(visit) = &mut self.remote.visit {
            visit.works_for.join(&self.remote.works_for);
        }
    }

    fn model_read(&mut self, is_read: impl Fn(&str) -> bool) {
        let (read, unread) = std::mem::take(&mut self.remote.unread).into_iter().partition(|(id, _)| is_read(id));
        self.remote.unread = unread;
        let read: Vec<_> = read;
        for (_, text) in read {
            self.remote_works_for(text);
        }
    }

    /// For whom the tasks work that run.
    fn running_tasks(&self) -> impl Iterator<Item = &WorksFor> {
        self.remote.tasks.iter().filter_map(|task| self.remote.owners.get(task))
    }

    /// The same, only those of another agent.
    fn visiting_tasks(&self) -> impl Iterator<Item = &WorksFor> {
        self.running_tasks().filter(|owner| owner.who.is_some())
    }

    /// For whom the engine asks for its decision; `None`: for the person. What asks in the background while a
    /// task of another agent runs counts as asked by that task.
    fn asks_for(&self) -> Option<&str> {
        use crate::api::requests::Asker;
        let of_task = self.visiting_tasks().find_map(|owner| owner.who.as_deref());
        let of_turn = self.remote.works_for.who.as_deref();
        match self.pending.current().map_or(Asker::Unknown, |request| request.asker) {
            Asker::Background => of_task,
            Asker::Turn => of_turn,
            // The announcement is late. Rather too careful for a moment.
            Asker::Unknown => of_turn.or(of_task),
        }
    }

    /// The engine works on the text of another agent from now on.
    fn begin_visit(&mut self, is_session: bool) {
        let visit = self.remote.visit.get_or_insert_with(|| Visit {
            lent: None,
            works_for: WorksFor::default(),
            is_session,
            had_tasks: false,
            quiet_since: None,
        });
        visit.is_session |= is_session;
    }

    /// Before the engine reads the text of another agent: each command and each change is asked
    /// for until the work on it ends. `false`: the approvals are off, or the engine did not agree.
    async fn ask_for_everything(&mut self, is_session: bool) -> bool {
        if self.remote.approvals_are_off() {
            return false;
        }
        let mode = self.remote.mode.clone().unwrap_or_default();
        let agreed = mode == ASKS || mode == PLANS || self.set_engine_mode(ASKS).await;
        if agreed {
            self.begin_visit(is_session);
            if mode != ASKS && mode != PLANS {
                self.remote.set_lent(Some(Lent { mode, to: ASKS }));
            }
        }
        agreed
    }

    /// The work on another agent's text ended, with its tasks and what the engine makes of their
    /// reports.
    async fn give_the_mode_back(&mut self) {
        let may_act = self.remote_may_act();
        let has_a_task = self.visiting_tasks().next().is_some();
        let Some(visit) = &mut self.remote.visit else { return };
        if has_a_task {
            visit.quiet_since = None;
            return;
        }
        if visit.had_tasks {
            let since = *visit.quiet_since.get_or_insert_with(Instant::now);
            if since.elapsed() < REPORT_WAIT {
                if since.elapsed() < Duration::from_millis(100) {
                    self.remote.look_after(REPORT_WAIT);
                }
                return;
            }
        }
        let lent = visit.lent.as_ref().map(|lent| (lent.mode.clone(), lent.to));
        let Some((mode, _)) = lent.filter(|(_, to)| self.remote.mode.as_deref() == Some(to)) else {
            self.remote.visit = None;
            return;
        };
        if may_act {
            if !self.set_engine_mode(&mode).await {
                let text = "The engine did not take your permission mode back. Set it with /permissions.";
                self.notice(text, NoticeLevel::Warning);
            }
            self.remote.visit = None;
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

/// `None`: the text is the person's.
fn joins(prompt: &RemotePrompt) -> Option<Joins> {
    (prompt.origin == Origin::Agent).then(|| Joins {
        who: who_is(prompt),
        session: prompt.session(),
        behind: prompt.standing.behind.clone(),
        is_answer: prompt.standing.pass == Pass::Answer,
    })
}

/// For the engine: who wrote it, when it was not the person. Its allow rules do not count for such a text.
fn writer(prompt: &RemotePrompt) -> Option<PromptSender> {
    prompt.sender.clone().or_else(|| (prompt.origin == Origin::Agent).then(PromptSender::default))
}

fn who_is(prompt: &RemotePrompt) -> String {
    match prompt.sender.as_ref().filter(|_| prompt.session().is_some()) {
        Some(sender) => format!("your session {}", label_of(&sender.title, &sender.handle)),
        None => "another agent".to_owned(),
    }
}

/// The transcript names pictures; the engine gets them. Of the text of another agent it shows no
/// hidden characters; one of a session has marks for them already.
fn shown_text(origin: Origin, is_session: bool, text: &str, images: usize) -> String {
    let text = if origin == Origin::Agent && !is_session { untrusted(text) } else { text.to_owned() };
    match (text.trim().is_empty(), images) {
        (_, 0) => text,
        (true, count) => format!("[{}]", image::image_count_label(count)),
        (false, count) => format!("{text}\n[{}]", image::image_count_label(count)),
    }
}

#[cfg(test)]
mod tests;
