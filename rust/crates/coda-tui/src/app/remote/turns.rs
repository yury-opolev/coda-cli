//! The turns of the engine, as the chat hears them: each one begins once and ends once, also when the engine
//! gets lost in the middle. The contract is chapter 27 of push-messenger's `docs/agent-bridge.md`.

use std::collections::VecDeque;

use coda_proto::events::event_method::{ACTIVITY, TURN_ENDED};
use coda_proto::state::StateSnapshot;
use serde_json::{json, Value};

use super::{App, Held, Phase};
use crate::api::view::Frame;
use crate::remote::link::Link;

/// The late event of a turn that ended names one of the last few.
const ENDED_KEPT: usize = 16;

struct OpenTurn {
    id: String,
    engine: Option<String>,
    /// The number of the event that told of it.
    seq: i64,
    /// Its first `event/activity`, without the number, so that no cursor drops it.
    first: Value,
    /// A person asked the engine to stop it.
    is_stopped: bool,
}

#[derive(Default)]
pub(in crate::app) struct Turns {
    open: Option<OpenTurn>,
    /// The last ones that ended.
    ended: VecDeque<String>,
    /// A prompt is with the engine, and no turn began since.
    prompt_waits: bool,
    /// A person stopped that prompt before its turn began.
    stops_next: bool,
}

/// What a stop is for.
pub(in crate::app) enum Stop {
    Turn(String),
    /// The turn of a prompt that is on its way.
    NotBegun,
    /// It was asked for already.
    Again,
    Unknown,
}

/// The number of the turn in an event.
fn turn_of(params: &Value) -> Option<&str> {
    params["turnId"].as_str()
}

fn without_number(mut params: Value) -> Value {
    if let Some(params) = params.as_object_mut() {
        params.remove("seq");
        params.remove("engineInstanceId");
    }
    params
}

fn end_of(turn: &str, interrupted: bool) -> Frame {
    Frame::new(TURN_ENDED, Some(json!({ "turnId": turn, "interrupted": interrupted })))
}

impl Held {
    pub(super) fn is_made_end(&self) -> bool {
        matches!(self, Held::Event(frame) if frame.method == TURN_ENDED && frame.seq < 0)
    }
}

impl Turns {
    pub(super) fn prompt_begins(&mut self) {
        self.prompt_waits = true;
        self.stops_next = false;
    }

    /// Whether the engine gave the prompt no turn.
    pub(super) fn prompt_ends(&mut self) -> bool {
        self.stops_next = false;
        std::mem::take(&mut self.prompt_waits) && self.open.is_none()
    }

    /// An engine without `event/activity` tells of its turns only in this way.
    pub(super) fn has_completed(&mut self) {
        self.prompt_waits = false;
    }

    /// Something runs that a stop can end.
    pub(super) fn runs(&self) -> bool {
        self.open.is_some() || self.prompt_waits
    }

    /// For the beginning of what the chat missed.
    pub(super) fn first(&self) -> Option<Held> {
        self.open.as_ref().map(|open| Held::Turn(open.first.clone()))
    }

    fn end(&mut self, id: &str) {
        self.ended.push_back(id.to_owned());
        if self.ended.len() > ENDED_KEPT {
            self.ended.pop_front();
        }
        if self.open.as_ref().is_some_and(|open| open.id == id) {
            self.open = None;
        }
    }

    /// The end of the open turn that no event tells.
    fn breaks_off(&mut self, interrupted: bool) -> Option<Frame> {
        let open = self.open.take()?;
        self.end(&open.id);
        Some(end_of(&open.id, interrupted || open.is_stopped))
    }

    /// The engine is `now`; `None`: there is none, or nobody knows which.
    pub(super) fn engine_is(&mut self, now: Option<&str>) -> Option<Frame> {
        let is_same = self.open.as_ref()?.engine.as_deref().is_some_and(|engine| Some(engine) == now);
        if is_same { None } else { self.breaks_off(false) }
    }

    /// `event/activity` or `event/turnEnded` of the engine: what the chat hears of it.
    fn passes(&mut self, frame: Frame) -> Vec<Frame> {
        let Some(id) = turn_of(&frame.params).map(str::to_owned) else { return Vec::new() };
        if self.ended.contains(&id) {
            return Vec::new();
        }
        let mut told = Vec::new();
        if self.open.as_ref().is_some_and(|open| open.id != id) {
            told.extend(self.breaks_off(false));
        }
        if frame.method == TURN_ENDED {
            self.end(&id);
        } else if self.open.is_none() {
            self.prompt_waits = false;
            let engine = frame.params["engineInstanceId"].as_str().map(str::to_owned);
            let first = without_number(frame.params.clone());
            self.open = Some(OpenTurn { id, engine, seq: frame.seq, first, is_stopped: false });
        }
        told.push(frame);
        told
    }

    /// The engine's own state. After a hole it tells of what the events did not.
    fn are_in(&mut self, snapshot: &StateSnapshot) -> Vec<Frame> {
        let engine = Some(snapshot.engine_instance_id.as_str());
        if let Some(open) = &self.open {
            let is_newer = open.seq > snapshot.cursor || open.engine.as_deref().is_some_and(|open| Some(open) != engine);
            if is_newer || snapshot.turn.as_ref().is_some_and(|turn| turn.turn_id == open.id) {
                return Vec::new();
            }
        }
        let last = snapshot.last_turn_outcome.as_ref();
        let was_stopped =
            last.is_some_and(|last| last.interrupted && self.open.as_ref().is_some_and(|open| open.id == last.turn_id));
        let mut told: Vec<_> = self.breaks_off(was_stopped).into_iter().collect();
        if let Some(turn) = snapshot.turn.as_ref().filter(|turn| !self.ended.contains(&turn.turn_id)) {
            let first = json!({ "turnId": turn.turn_id, "phase": turn.phase });
            self.prompt_waits = false;
            self.open = Some(OpenTurn {
                id: turn.turn_id.clone(),
                engine: engine.map(str::to_owned),
                seq: snapshot.cursor,
                first: first.clone(),
                is_stopped: false,
            });
            told.push(Frame::new(ACTIVITY, Some(first)));
        }
        told
    }

    pub(in crate::app) fn stop(&mut self, is_unanswered: bool) -> Stop {
        match &mut self.open {
            Some(open) if is_unanswered && open.is_stopped => Stop::Again,
            Some(open) => {
                open.is_stopped = true;
                Stop::Turn(open.id.clone())
            }
            None if self.prompt_waits => {
                self.stops_next = true;
                Stop::NotBegun
            }
            None if is_unanswered => Stop::Again,
            None => Stop::Unknown,
        }
    }
}

/// Sends the chat an event about a turn. `told` is the one that it knows to run.
pub(super) fn send_turn(link: &Link, told: &mut Option<String>, cursor: i64, frame: Frame) {
    let Some(id) = turn_of(&frame.params).map(str::to_owned) else { return };
    let is_told = told.as_deref() == Some(id.as_str());
    let is_covered = frame.seq >= 0 && frame.seq <= cursor;
    let begins = frame.method == ACTIVITY;
    if begins && !is_covered {
        *told = Some(id);
    } else if !begins && is_told {
        *told = None;
    } else if is_covered || frame.seq < 0 {
        // It is in the history, or an end that Coda made for a turn that the chat never heard of.
        return;
    }
    let params = if is_covered { without_number(frame.params) } else { frame.params };
    link.event(&frame.method, Some(params));
}

/// Follows the messages up to the end of the history, where `turn` runs: its first activity.
pub(super) fn turn_at(turn: &mut Option<Value>, cursor: i64, message: &Held) {
    match message {
        Held::Turn(first) => *turn = Some(first.clone()),
        Held::Event(frame) if frame.seq >= 0 && frame.seq <= cursor => {
            let is_same = turn.as_ref().and_then(turn_of) == turn_of(&frame.params);
            if frame.method == ACTIVITY && !is_same {
                *turn = Some(without_number(frame.params.clone()));
            } else if frame.method == TURN_ENDED && is_same {
                *turn = None;
            }
        }
        _ => {}
    }
}

impl App {
    pub(super) fn tell_frames(&mut self, frames: impl IntoIterator<Item = Frame>) {
        for frame in frames {
            self.remote.tell(Held::Event(frame));
        }
    }

    pub(super) fn remote_passes_turn(&mut self, frame: Frame) {
        let engine = frame.params["engineInstanceId"].as_str();
        let old = engine.and_then(|engine| self.remote.turns.engine_is(Some(engine)));
        self.tell_frames(old);
        let told = self.remote.turns.passes(frame);
        self.tell_frames(told);
        self.remote_stops_the_next_turn();
    }

    pub(super) fn remote_passes_snapshot(&mut self, snapshot: &StateSnapshot) {
        let told = self.remote.turns.are_in(snapshot);
        self.tell_frames(told);
        self.remote_stops_the_next_turn();
    }

    /// A person stopped the prompt before it had this turn.
    fn remote_stops_the_next_turn(&mut self) {
        if self.remote.turns.open.is_some() && std::mem::take(&mut self.remote.turns.stops_next) {
            self.interrupt();
        }
    }

    /// The engine gave a prompt no turn: for the chat it is an empty one. An engine that never tells of its
    /// activity must not begin with it here: the bridge would wait for its ends.
    pub(super) fn remote_tells_an_empty_turn(&mut self) {
        if self.state.core_lifecycle.is_none() {
            return;
        }
        let id = uuid::Uuid::new_v4().to_string();
        let begins = Frame::new(ACTIVITY, Some(json!({ "turnId": id, "phase": "preparing" })));
        self.tell_frames([begins, end_of(&id, false)]);
    }

    /// Nothing more comes from the engine that had the turn.
    pub(in crate::app) fn remote_loses_engine(&mut self) {
        let end = self.remote.turns.engine_is(None);
        self.tell_frames(end);
    }

    /// Another engine answers now. What the chat missed of the old one is dropped, but not the end of its turn.
    pub(super) fn remote_turns_of_another_engine(&mut self) {
        let now = self.remote.active.as_ref().and_then(|active| active.engine.as_deref());
        let now = now.or(self.view.engine_instance_id()).map(str::to_owned);
        let end = self.remote.turns.engine_is(now.as_deref());
        self.tell_frames(end);
        let first = self.remote.turns.first();
        if let Some(Phase::Reading(held)) = self.remote.active.as_mut().map(|active| &mut active.phase) {
            held.extend(first);
        }
    }
}