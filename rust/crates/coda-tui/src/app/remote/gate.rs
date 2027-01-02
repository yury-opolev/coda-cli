//! Requests of the person's other sessions. The bridge only delivers them: this is where it is
//! decided, before the engine gets a text.
//!
//! A text that needs a question waits in [`Active::requests`]. Each step of the event loop decides
//! again about what waits, so a new mode and a new value count at once.

use std::collections::HashMap;

use coda_proto::messages::RecallSteeringResult;
use coda_proto::Event;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use super::*;
use crate::remote::requests::{clean, delivery, plain_handle, Choice, Pass, SessionRequests, visible_line, Shown, CHOICES, REFUSE};
use crate::api::requests::RequestKey;
use crate::surface::prompt::{PromptSurface, HOLD, PROMPT_KEY};
use crate::surface::session_request::SessionRequestSurface;

/// So long no key may be pressed before a question opens by itself.
const QUIET: Duration = Duration::from_secs(1);
/// The same after a question that came up while the person was typing.
const LONG_QUIET: Duration = Duration::from_secs(5);
/// An Enter that comes sooner after another key is held down or pasted.
const HELD: Duration = Duration::from_millis(100);

/// What holds until the connection ends.
#[derive(Default)]
pub(super) struct Gate {
    pub(super) value: SessionRequests,
    /// The sessions whose next text is the answer to a message of this session, by their handles. Each has
    /// the sessions that the messages were for: an answer does not say which message it answers.
    unanswered: HashMap<String, BTreeSet<String>>,
    /// Messages on their way, by the id of the tool call: to whom, and the sessions that they are for.
    sending: HashMap<String, (String, BTreeSet<String>)>,
}

impl Gate {
    pub(super) fn of(value: SessionRequests) -> Self {
        Self { value, ..Self::default() }
    }
}

fn key_of(prompt: &RemotePrompt) -> String {
    format!("session-request-{}", prompt.standing.number)
}

pub(super) fn label(prompt: &RemotePrompt) -> String {
    prompt.sender.as_ref().map(|sender| label_of(&sender.title, &sender.handle)).unwrap_or_default()
}

/// Puts `prompt` in its place in the order in which the texts came.
fn put_in_order(prompts: &mut VecDeque<RemotePrompt>, prompt: RemotePrompt) {
    let place = prompts.partition_point(|other| other.standing.number < prompt.standing.number);
    prompts.insert(place, prompt);
}

/// The bridge's result of `send_message`: only then the message is on its way.
fn is_sent(content: &str) -> bool {
    serde_json::from_str::<Value>(content).is_ok_and(|result| result["code"] == "done")
}

impl App {
    /// A text of the chat came. The next one of a session after a message to it is the answer.
    pub(super) fn remote_gets(&mut self, mut prompt: RemotePrompt) {
        let Some(active) = &mut self.remote.active else { return };
        self.remote.came += 1;
        prompt.standing.number = self.remote.came;
        // From here on there is one text: the person, the transcript and the engine get the same.
        if prompt.session().is_some() {
            let (text, marks) = coda_render::text::visible(&prompt.text);
            prompt.text = text;
            prompt.standing.has_marks = marks > 0;
            if let Some(sender) = &mut prompt.sender {
                sender.title = clean(&sender.title);
            }
        }
        let unanswered = &mut self.remote.gate.unanswered;
        if let Some(behind) = prompt.session().and_then(|session| unanswered.remove(&session)) {
            prompt.standing.pass = Pass::Answer;
            prompt.standing.behind = behind;
        }
        active.prompts.push_back(prompt);
    }

    /// Sees the messages that the model sent to other sessions, from the engine's events. In a turn whose
    /// origin is not known they earn nothing. One that goes to a session that the turn works for is an answer
    /// itself, or a question back: it earns none. While a task of a session runs, nobody can say that a message
    /// to it is not of that task, so its answer makes the turn work for it.
    pub(super) fn remote_sees_messages(&mut self, method: &str, params: Option<&Value>) {
        if ![event_method::TOOL_CALL, event_method::TOOL_RESULT].contains(&method) {
            return;
        }
        let Some(tools) = self.remote.active.as_ref().and_then(|active| active.tools.as_ref()) else { return };
        let send_message = format!("mcp__{}_send_message", tools.name);
        let WorksFor { behind, earns, .. } = self.remote.works_for.clone();
        // The engine does not say whether the turn or a task in the background writes.
        let earns = earns && !self.running_tasks().any(|owner| owner.who.is_none() && !owner.earns);
        let of_task: BTreeSet<_> = self.visiting_tasks().flat_map(|owner| owner.behind.iter().cloned()).collect();
        let gate = &mut self.remote.gate;
        match Event::parse(method, params) {
            Event::ToolCall { tool_name, input_json, correlation } if tool_name == send_message => {
                let input: Value = serde_json::from_str(&input_json).unwrap_or_default();
                let to = input["to"].as_str().and_then(plain_handle);
                let to = to.filter(|to| earns && to != "owner" && !behind.contains(to));
                if let (Some(call), Some(to)) = (correlation.call_id, to) {
                    let of_task = of_task.contains(&to).then(|| to.clone());
                    gate.sending.insert(call, (to, behind.into_iter().chain(of_task).collect()));
                }
            }
            Event::ToolResult { content, is_error, correlation, .. } => {
                let to = correlation.call_id.and_then(|call| gate.sending.remove(&call));
                if let Some((to, behind)) = to.filter(|_| !is_error && is_sent(&content)) {
                    gate.unanswered.entry(to).or_default().extend(behind);
                }
            }
            _ => {}
        }
    }

    /// What became of the last message to another session. The person reads it now and the model with
    /// its next turn: no turn starts.
    pub(super) fn on_remote_delivery(&mut self, handle: &str, title: &str, state: &str) {
        let Some(text) = delivery(&label_of(title, handle), state) else { return };
        if ["refused", "closed", "approvals_off"].contains(&state) {
            // It tells of the last message only, so none of them has a sure answer any more.
            self.remote.gate.unanswered.remove(&plain_handle(handle).unwrap_or_default());
        }
        self.keep_news(handle, title, state);
        self.notice(text, NoticeLevel::Info);
    }

    /// What happens with `prompt` now. A text of another agent is no request of a session.
    pub(super) fn remote_verdict(&self, prompt: &RemotePrompt) -> Verdict {
        let (Some(session), Some(active)) = (prompt.session(), &self.remote.active) else { return Verdict::Take };
        if prompt.standing.pass == Pass::Answer {
            return Verdict::Take;
        }
        // Its texts stay in their order.
        let is_after_another = active.requests.iter().any(|other| {
            other.standing.number < prompt.standing.number && other.session().as_ref() == Some(&session)
        });
        let sender_is_off = prompt.sender.as_ref().is_some_and(|sender| sender.approvals_off);
        let is_allowed = prompt.standing.pass == Pass::Allowed || active.allowed.contains(&session);
        match self.remote.gate.value.verdict(self.remote.approvals_are_off(), sender_is_off) {
            Verdict::Refuse => Verdict::Refuse,
            _ if is_after_another => Verdict::Ask,
            Verdict::Ask if is_allowed => Verdict::Take,
            verdict => verdict,
        }
    }

    pub(super) fn tell_request(&self, id: &str, state: &str) {
        if let Some(active) = &self.remote.active {
            active.link.prompt_state(id, state);
        }
    }

    /// The person decides about it.
    pub(super) fn put_off_request(&mut self, mut prompt: RemotePrompt) {
        if !std::mem::replace(&mut prompt.standing.is_told, true) {
            self.tell_request(&prompt.id, "waiting");
        }
        if let Some(active) = &mut self.remote.active {
            put_in_order(&mut active.requests, prompt);
        }
    }

    pub(super) fn refuse_request(&mut self, prompt: RemotePrompt, state: &str) {
        self.notice(format!("A request of session {} was refused.", label(&prompt)), NoticeLevel::Info);
        self.turn_away(prompt, state);
    }

    /// Its turn never begins.
    fn turn_away(&self, prompt: RemotePrompt, state: &str) {
        self.tell_request(&prompt.id, state);
        let gates = self.remote.active.as_ref().and_then(|active| active.link.gates());
        if gates == Some(true) {
            prompt.responder.respond(json!({ "ok": false, "interrupted": true }));
        } else {
            prompt.responder.fail(error_codes::INVALID_REQUEST, "this session did not take the request");
        }
    }

    /// The person stopped the turn: nothing that another session asked for and that has not begun runs
    /// later.
    pub(in crate::app) fn remote_drops_requests(&mut self) -> bool {
        let requests = self.take_requests();
        let had_some = !requests.is_empty();
        for prompt in requests {
            self.turn_away(prompt, "refused");
        }
        self.remote_shows_question();
        had_some
    }

    /// The connection ends. The bridge keeps the texts that were not taken and sends them again after
    /// the next start, so it hears of no decision, and their questions are gone.
    pub(in crate::app) fn remote_loses_requests(&mut self) {
        for prompt in self.take_requests() {
            if let (Pass::Answer, Some(session)) = (prompt.standing.pass, prompt.session()) {
                self.remote.gate.unanswered.entry(session).or_default().extend(prompt.standing.behind.clone());
            }
            prompt.responder.discard();
        }
        if let Some(gone) = self.remote.active.as_mut().and_then(|active| active.question.take()) {
            if let Some(active) = &self.remote.active {
                active.link.resolved(&gone);
            }
        }
        self.remote_shows_question();
    }

    /// The texts of other sessions that the engine did not get.
    fn take_requests(&mut self) -> Vec<RemotePrompt> {
        let Some(active) = &mut self.remote.active else { return Vec::new() };
        let prompts = std::mem::take(&mut active.prompts);
        let (theirs, others): (Vec<_>, Vec<_>) = prompts.into_iter().partition(|prompt| prompt.session().is_some());
        active.prompts = others.into();
        std::mem::take(&mut active.requests).into_iter().chain(theirs).collect()
    }

    /// The person disconnects: what other agents wrote into the running turn and the model did not
    /// read yet is taken back. The line for the person says of whom it was.
    pub(super) async fn remote_takes_back(&mut self) -> Option<String> {
        if !self.state.queued.iter().any(|message| message.is_from_another) {
            return None;
        }
        let others = Some(json!({ "ofOthers": true }));
        let taken_back = self.ask::<RecallSteeringResult>(method::RECALL_STEERING, others).await.ok()?.messages;
        let mut counts: Vec<(Option<String>, usize)> = Vec::new();
        for message in &taken_back {
            let steered = self.remote.steered.iter().find(|(id, _)| *id == message.id);
            let session = steered.and_then(|(_, session)| session.clone());
            match counts.iter_mut().find(|(known, _)| *known == session) {
                Some((_, count)) => *count += 1,
                None => counts.push((session, 1)),
            }
        }
        // This line stands for the one about texts that the model did not get.
        self.apply(UiEvent::SteeringRecalled { message_ids: taken_back.into_iter().map(|message| message.id).collect() });
        let parts = counts.into_iter().map(|(session, count)| {
            let end = if count == 1 { "" } else { "s" };
            match session {
                Some(session) => format!("{count} request{end} of session {session}"),
                None => format!("{count} message{end} of another agent"),
            }
        });
        let parts = parts.collect::<Vec<_>>().join(", ");
        (!parts.is_empty()).then(|| format!("Not started: {parts}."))
    }

    /// What waits and needs no question now goes to the texts that the engine gets.
    pub(super) fn remote_decides_again(&mut self) {
        let mut place = 0;
        while let Some(prompt) = self.remote.active.as_ref().and_then(|active| active.requests.get(place)) {
            if self.remote_verdict(prompt) == Verdict::Ask {
                place += 1;
                continue;
            }
            let Some(active) = &mut self.remote.active else { return };
            if let Some(prompt) = active.requests.remove(place) {
                put_in_order(&mut active.prompts, prompt);
            }
        }
    }

    /// The card of the oldest request that waits.
    pub(super) fn remote_compares_question(&mut self) {
        let Some(active) = &mut self.remote.active else { return };
        let first = active.requests.front();
        let key = first.map(key_of);
        if active.question == key {
            return;
        }
        if let Some(gone) = &active.question {
            active.link.resolved(gone);
        }
        if let (Some(key), Some(prompt)) = (&key, first) {
            let options = CHOICES.map(|(_, label)| label);
            let card = shown(prompt).card(active.link.takes_long_texts());
            let options = if card.can_allow { options.to_vec() } else { vec![REFUSE] };
            let params = json!({
                "question": card.text, "options": options, "multiSelect": false, "allowFreeText": false, "isCut": false,
            });
            active.link.ask(key, server_method::QUESTION, params);
        }
        active.question = key;
    }

    /// The same question in the terminal. It never covers another window, no turn waits for it, and it
    /// does not take the keyboard from a person who types: until it can open, a line tells of it.
    pub(super) fn remote_shows_question(&mut self) {
        let is_called = std::mem::take(&mut self.remote.is_called);
        // The screen never stays behind the list, whatever changed it.
        if self.state.prompt.is_some() {
            self.open_current_prompt();
        }
        // The engine waits for its decision, so that one comes first.
        let is_asked = self.show_prompt(is_called);
        let requests = self.remote.active.as_ref().map(|active| &active.requests);
        let waits = |key: &str| {
            requests.is_some_and(|all| all.iter().any(|one| key_of(one) == key && !one.standing.is_aside))
        };
        fn question(surface: &dyn crate::surface::Surface) -> Option<&SessionRequestSurface> {
            surface.as_any().downcast_ref()
        }
        let top = self.surfaces.top().and_then(question);
        let is_over = top.is_some_and(|open| !waits(open.key()));
        self.cover_questions(top.is_none());
        if is_over {
            self.close_question();
            self.dirty = true;
        }
        let next = self.next_question().map(|prompt| (key_of(prompt), shown(prompt)));
        if let (Some((key, shown)), true) = (next, self.surfaces.is_empty() && !is_asked) {
            if is_called || self.keyboard_rests() {
                let kept = self.remote.kept_requests.remove(&key);
                let mut question = SessionRequestSurface::new(key, shown);
                kept.into_iter().for_each(|progress| question.goes_on(progress));
                self.surfaces.push(Box::new(question));
                self.remote.is_typing = false;
                self.dirty = true;
            }
        }
        let line = self.line_about_prompt().or_else(|| self.line_about_requests());
        self.dirty |= self.state.hints.set_standing(line);
    }

    /// Closes the question about a request of another session. While the request waits, it keeps how far the
    /// person read.
    fn close_question(&mut self) {
        let Some(closed) = self.surfaces.pop() else { return };
        if let Some(open) = closed.as_any().downcast_ref::<SessionRequestSurface>() {
            self.remote.kept_requests.insert(open.key().to_owned(), open.progress());
        }
        let requests = self.remote.active.as_ref().map(|active| &active.requests);
        let waits = |key: &String| requests.is_some_and(|all| all.iter().any(|one| key_of(one) == *key));
        self.remote.kept_requests.retain(|key, _| waits(key));
    }

    /// The dialog for the decision that the engine waits for. It opens when nobody types. `false`: there is
    /// no such decision.
    pub(in crate::app) fn show_prompt(&mut self, is_called: bool) -> bool {
        let Some(prompt) = self.state.prompt.clone() else { return false };
        let key = self.remote.shown.clone();
        if self.has_prompt_surface() || self.holds_answer() {
            return true;
        }
        self.remote.is_prompt_aside &= !is_called;
        let wants_to = is_called || (!self.remote.is_prompt_aside && self.keyboard_rests());
        if wants_to && self.surfaces.takes_one_more() {
            let view = self.remote.kept.take().filter(|(kept, _)| Some(kept) == key.as_ref()).map(|(_, view)| view);
            let dialog = PromptSurface::for_turn_of(self.asks_for(), prompt, view).of_request(key);
            let dialog = dialog.has_only_the_start(self.pending.current().and_then(|request| request.only_start()));
            self.cover_questions(true);
            self.surfaces.push(Box::new(dialog));
            self.remote.is_typing = false;
            self.dirty = true;
        }
        true
    }

    fn cover_questions(&self, is_covered: bool) {
        self.surfaces.any(|surface| {
            surface.as_any().downcast_ref::<SessionRequestSurface>().inspect(|open| open.covered(is_covered));
            false
        });
    }

    /// Closes the dialog and keeps what the person did in it.
    fn close_prompt(&mut self) {
        let dialog = self.surfaces.top().and_then(|top| top.as_any().downcast_ref::<PromptSurface>());
        let view = dialog.and_then(PromptSurface::view);
        self.remote.kept = self.remote.shown.clone().zip(view);
        self.retire_prompt_surface();
    }

    /// Nothing is asked any more. Nothing of it may be left for the next question.
    pub(in crate::app) fn prompt_is_gone(&mut self) {
        self.remote.shown = None;
        self.remote.kept = None;
        self.retire_prompt_surface();
    }

    /// The request that gets the next answer.
    pub(in crate::app) fn current_request(&self) -> Option<RequestKey> {
        let engine = self.view.engine_instance_id().map(str::to_owned);
        self.pending.current().map(|request| RequestKey { engine, id: request.id() })
    }

    /// The letters that waited in a dialog when it closed, or when a paste began: they were typed.
    pub(in crate::app) fn held_letters_go_to_the_box(&mut self, letters: &str) {
        if letters.is_empty() {
            return;
        }
        self.composer.insert(letters);
        self.refresh_completions();
        self.remote.is_typing = true;
        self.remote.holds_enter = true;
        self.remote.has_held_enter = false;
        self.dirty = true;
    }

    /// A paste goes on after the letters that the person just typed into a dialog.
    pub(in crate::app) fn paste_begins(&mut self) {
        if self.surfaces.holds_letters() {
            self.close_prompt();
        }
    }

    /// The dialog has a letter that is an answer when no other one follows.
    pub(in crate::app) fn prompt_holds_a_letter(&mut self) {
        self.remote.look_after(HOLD);
    }

    fn has_prompt_surface(&self) -> bool {
        self.surfaces.any(|surface| surface.as_any().is::<PromptSurface>())
    }

    /// Ctrl+C while only a question of a task is open: nothing runs, so it is the key that quits.
    pub(in crate::app) fn quits_over_a_question(&mut self, key: KeyEvent) -> bool {
        let is_chord = key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL;
        let quits = is_chord && !self.state.is_busy() && self.has_prompt_surface();
        if quits {
            // No chord is an answer, and a letter that waits there is none any more.
            self.surfaces.handle_key(key);
        }
        quits
    }

    /// The engine waits for another decision than before.
    pub(in crate::app) fn prompt_is_new(&mut self) {
        self.remote.is_prompt_aside = false;
        self.show_prompt(false);
    }

    /// The person answers the dialog later. The engine goes on waiting.
    pub(in crate::app) fn put_prompt_aside(&mut self) {
        self.close_prompt();
        self.remote.is_prompt_aside = true;
        self.dirty = true;
        self.remote_shows_question();
    }

    /// For the line above the message box, while the dialog is not open.
    fn line_about_prompt(&self) -> Option<String> {
        let prompt = self.state.prompt.as_ref()?;
        if self.has_prompt_surface() || self.holds_answer() {
            return None;
        }
        let what = match prompt {
            PendingPrompt::Permission { tool, .. } => format!("asks for permission to use {}", visible_line(tool)),
            PendingPrompt::Question { .. } => "has a question".to_owned(),
            PendingPrompt::PlanApproval { .. } => "has a plan for you to approve".to_owned(),
        };
        let who = self.asks_for().map(|who| format!(", for {who},")).unwrap_or_default();
        Some(format!("Coda{who} {what}. Ctrl+O opens it."))
    }

    /// The first request that the person did not put aside. One that comes after such a request of the
    /// same session waits with it.
    fn next_question(&self) -> Option<&RemotePrompt> {
        let mut aside = Vec::new();
        self.remote.active.as_ref()?.requests.iter().find(|prompt| {
            let session = prompt.session();
            if prompt.standing.is_aside {
                aside.push(session.clone());
            }
            !aside.contains(&session)
        })
    }

    /// Nobody writes: the message box is empty and no key was pressed for a while. When only the while
    /// is missing, the loop looks again after it.
    fn keyboard_rests(&mut self) -> bool {
        if !self.composer.is_empty() || self.paste_target.is_some() || !self.startup_input.is_empty() {
            return false;
        }
        let now = Instant::now();
        let quiet = if self.remote.is_typing { LONG_QUIET } else { QUIET };
        let due = self.remote.last_key.map(|last| last + quiet).filter(|due| *due > now);
        if let Some(due) = due {
            if self.remote.looks_at.is_none_or(|time| time <= now) {
                self.remote.looks_at = Some(due);
                self.remote.look_after(due - now);
            }
        }
        due.is_none()
    }

    /// For the line above the message box: the requests that no open question shows.
    fn line_about_requests(&self) -> Option<String> {
        let is_open = self.surfaces.any(|surface| surface.as_any().is::<SessionRequestSurface>());
        let requests = &self.remote.active.as_ref()?.requests;
        let mut hidden = requests.iter().filter(|prompt| !is_open || prompt.standing.is_aside);
        let first = hidden.next()?;
        Some(match hidden.count() {
            0 => format!("A request of session {} waits. Ctrl+O opens it.", label(first)),
            more => format!("{} requests of your other sessions wait. Ctrl+O opens them.", more + 1),
        })
    }

    /// The person pressed the key for the requests. `false`: none waits.
    pub(in crate::app) fn remote_opens_question(&mut self) -> bool {
        if self.state.prompt.is_some() && !self.has_prompt_surface() {
            self.remote.is_called = true;
            return true;
        }
        self.surfaces.is_empty() && self.requests_come_back() > 0
    }

    /// The person was typing and did not see the question: it goes, and `text` is what they typed.
    /// Then `then` does its work in the message box.
    pub(in crate::app) async fn remote_was_typed_over(&mut self, key: &str, text: &str, then: Option<KeyEvent>) {
        let top = self.surfaces.top().and_then(|top| top.as_any().downcast_ref::<SessionRequestSurface>());
        if top.is_some_and(|open| open.key() == key) {
            self.close_question();
        } else if key == PROMPT_KEY {
            self.close_prompt();
        }
        // A question of another session never gets what was typed for another window. It comes back later.
        while self.surfaces.top().is_some_and(|top| top.as_any().is::<SessionRequestSurface>()) {
            self.close_question();
        }
        self.remote.is_typing = true;
        if self.surfaces.is_empty() {
            text.chars().for_each(|letter| self.composer.insert_char(letter));
            self.refresh_completions();
        } else {
            // The dialog came up over another window, where the person was typing.
            for letter in text.chars() {
                Box::pin(self.on_key(KeyEvent::from(KeyCode::Char(letter)))).await;
            }
        }
        if let Some(key) = then {
            Box::pin(self.on_key(key)).await;
        }
        self.remote.holds_enter = self.surfaces.is_empty();
        self.remote.has_held_enter = false;
        self.dirty = true;
        self.remote_shows_question();
    }

    /// Whether this is an Enter that must not send that text: the first one, and those of a key that is held
    /// down. `before` is the time of the key before it.
    pub(in crate::app) fn remote_holds_enter(&mut self, key: KeyEvent, before: Option<Instant>) -> bool {
        self.remote.holds_enter &= !self.composer.is_empty();
        if !self.remote.holds_enter || key.code != KeyCode::Enter || !key.modifiers.is_empty() {
            return false;
        }
        let is_held = key.kind == KeyEventKind::Repeat || before.is_some_and(|before| before.elapsed() < HELD);
        if std::mem::replace(&mut self.remote.has_held_enter, true) && !is_held {
            self.remote.holds_enter = false;
            return false;
        }
        self.hint("Your text is in the message box. Press Enter again to send it.");
        true
    }

    /// The person answered in the terminal, or in the chat.
    pub(in crate::app) fn answer_session(&mut self, key: &str, choice: Choice) {
        let Some(active) = &mut self.remote.active else { return self.remote_shows_question() };
        if let Some(place) = active.requests.iter().position(|prompt| key_of(prompt) == key) {
            let prompt = &mut active.requests[place];
            let label = label(prompt);
            match choice {
                Choice::Once => prompt.standing.pass = Pass::Allowed,
                Choice::All => active.allowed.extend(prompt.session()),
                Choice::Later => {
                    prompt.standing.is_aside = true;
                    let text = format!("The request of session {label} waits. Ctrl+O opens it again.");
                    self.notice(text, NoticeLevel::Info);
                }
                Choice::Refuse => {
                    if let Some(prompt) = active.requests.remove(place) {
                        self.refuse_request(prompt, "refused");
                    }
                }
            }
        }
        self.remote_decides_again();
        self.remote_shows_question();
    }

    /// Whether the answer of the chat was for the question about a request.
    pub(super) fn take_session_answer(&mut self, key: &str, answer: &Value) -> bool {
        let Some(active) = self.remote.active.as_mut().filter(|active| active.question.as_deref() == Some(key)) else {
            return false;
        };
        // Its card is closed. When the answer is none of the choices, it is asked again.
        active.question = None;
        let asked = active.requests.iter().find(|prompt| key_of(prompt) == key);
        let can_allow = asked.is_some_and(|prompt| shown(prompt).card(active.link.takes_long_texts()).can_allow);
        let given = answer.get("answer").and_then(Value::as_str);
        let chosen = CHOICES.iter().find(|(_, label)| given == Some(label));
        if let Some((choice, label)) = chosen.filter(|(choice, _)| can_allow || *choice == Choice::Refuse) {
            self.notice(format!("Answered in push-messenger: {label}."), NoticeLevel::Info);
            self.answer_session(key, *choice);
        }
        true
    }

    /// How many requests wait. Their question comes back when the person closed it.
    pub(super) fn requests_come_back(&mut self) -> usize {
        let Some(active) = &mut self.remote.active else { return 0 };
        for prompt in &mut active.requests {
            prompt.standing.is_aside = false;
        }
        self.remote.is_called = !active.requests.is_empty();
        active.requests.len()
    }

    /// A new value. While the engine works for another session, it counts from the next command on.
    pub(super) async fn set_session_requests(&mut self, value: SessionRequests) {
        self.remote.gate.value = value;
        if let (Some(active), SessionRequests::Ask | SessionRequests::Refuse) = (&mut self.remote.active, value) {
            active.allowed.clear();
        }
        if !self.remote.visit.as_ref().is_some_and(|visit| visit.is_session) {
            return;
        }
        let is_known = self.learn_the_mode().await;
        let (own, is_off) = (self.remote.users_mode().to_owned(), self.remote.approvals_are_off());
        let to = match value {
            // A goal asks nobody, so what would need a question is refused.
            SessionRequests::Ask if is_off && self.remote.has_goal => PLANS,
            SessionRequests::Ask if is_off => ASKS,
            SessionRequests::Refuse => PLANS,
            // Its request was taken already.
            SessionRequests::Yolo | SessionRequests::Automatic if is_off => &own,
            _ if own == PLANS => PLANS,
            _ => ASKS,
        };
        if is_known && self.remote.mode.as_deref() == Some(to) {
            return;
        }
        if !is_known || !self.set_engine_mode(to).await {
            let text = "The engine did not change how it works for the other session, so its turn is stopped.";
            self.notice(text, NoticeLevel::Warning);
            return self.request_interrupt();
        }
        let to = [ASKS, PLANS].into_iter().find(|mode| *mode == to && *mode != own);
        self.remote.set_lent(to.map(|to| Lent { mode: own, to }));
    }

    /// A bridge of before keeps the requests of other sessions back while approvals are off.
    pub(super) fn remote_tells_of_an_old_bridge(&mut self) {
        let is_old = self.remote.active.as_ref().is_some_and(|active| active.link.gates() == Some(false));
        if is_old && !self.remote.is_update_told && self.remote.approvals_are_off() {
            self.remote.is_update_told = true;
            let text = "Update push-agent-bridge, so that this session can take requests of your other sessions.";
            self.notice(text, NoticeLevel::Warning);
        }
    }
}

fn shown(prompt: &RemotePrompt) -> Shown {
    Shown::of(&prompt.sender.clone().unwrap_or_default(), &prompt.text, &prompt.images, prompt.standing.has_marks)
}
