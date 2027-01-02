//! The engine reconciliation reads, kept in flight rather than awaited.
//!
//! The fence owes the engine three reads from time to time — the state
//! snapshot, the conversation and the notification mailbox — and each one
//! used to be awaited at the end of a loop iteration. A peer that took its
//! time held the whole loop for as long as the read's bound: no keystroke was
//! read and no frame was drawn for up to twenty seconds per read.
//!
//! Each read is now split into two synchronous halves around its future. The
//! issue half does everything the read did before its `await` and returns a
//! [`SettleOp`]; the loop keeps that op in `App::settle_op` and polls its
//! future in its own `select!`, next to the terminal. The completion half does
//! everything the read did after its `await`, on the UI owner, when the reply
//! (or the bound) arrives. The future itself owns a clone of the connection
//! and touches no application state: there is still exactly one reducer.
//!
//! At most one read is in flight, and a new one is only issued once the last
//! has completed, so equivalent refreshes are never stacked and outstanding
//! work is bounded by one request. While one is in flight the loop consumes
//! no engine-ordered input, so everything that arrives around a read is
//! applied in exactly the order it was when the read was awaited in place.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Instant;

use coda_proto::history::GetHistoryResult;
use coda_proto::messages::WireImage;
use coda_proto::responses::PendingMessagesResult;
use coda_proto::state::StateSnapshot;

use super::serve::ReadFailure;
use super::task_controls::{task_id_of, task_of_send};
use super::App;
use crate::api;
use crate::api::requests::RequestKey;
use crate::surface::SurfaceAction;
use crate::transcript::NoticeLevel;

/// The most engine-bound actions held while a read is in flight.
pub(in crate::app) const MAX_DEFERRED: usize = 16;

/// What the user is told while an action of theirs waits for the engine.
const WAITING: &str = "Waiting for the engine; your action will run when it answers.";

/// An engine-bound action the user took while a read was in flight (or a
/// finished turn's backlog was still being applied), held so it reaches the
/// engine after that rather than alongside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) enum Deferred {
    /// A submitted draft, with the pastes it carried.
    /// `engine` is the one whose tasks a `/send` in it can name.
    Submit { text: String, pastes: u32, engine: Option<String> },
    /// Work a surface asked for, and the engine whose rows that surface showed.
    Surface { action: SurfaceAction, engine: Option<String> },
    /// An answer to the decision on screen when it was given, identified by
    /// its registry key and the engine instance it was given on: by the time
    /// it runs, that decision may have been taken down and another opened in
    /// its place, possibly by a replacement engine minting the same key. Its dialog can be closed by then, so
    /// it has what was attached there.
    Answer { asked: Option<RequestKey>, allowed: bool, answer: Option<String>, images: Vec<WireImage> },
    /// Ctrl+B: send the running foreground work to the background.
    BackgroundNow,
    /// Esc Esc / Ctrl+C Ctrl+C on a running turn, pressed after something
    /// else was held: it stops what runs before it, not what came earlier.
    Interrupt,
}

/// The answer to one reconciliation read, already bounded and classified.
pub(in crate::app) enum SettleReply {
    State(Box<Result<StateSnapshot, ReadFailure>>),
    History(Box<Result<GetHistoryResult, ReadFailure>>),
    PendingMessages(Result<PendingMessagesResult, ReadFailure>),
}

/// What a completion needs to know about the read it completes, fixed when
/// the read was issued.
pub(in crate::app) enum SettleContext {
    /// The raw-request watermark taken immediately before the read went out.
    State { received_before: u64 },
    /// The window the conversation was asked for.
    History { window: api::HistoryWindow },
    PendingMessages,
}

/// One reconciliation read in flight.
pub(in crate::app) struct SettleOp {
    /// The instant the read was issued at; its retry schedule is measured
    /// from here, exactly as when the read was awaited in place.
    pub(in crate::app) now: Instant,
    pub(in crate::app) context: SettleContext,
    pub(in crate::app) future: Pin<Box<dyn Future<Output = SettleReply> + Send>>,
}

impl SettleOp {
    /// Wraps a read, and polls it once so its request is on the wire before
    /// anything else the loop does — the order the engine sees is the order
    /// it saw when the read was awaited in place.
    pub(in crate::app) fn new(
        now: Instant,
        context: SettleContext,
        read: impl Future<Output = SettleReply> + Send + 'static,
    ) -> Self {
        let mut future: Pin<Box<dyn Future<Output = SettleReply> + Send>> = Box::pin(read);
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        if let Poll::Ready(reply) = future.as_mut().poll(&mut cx) {
            future = Box::pin(std::future::ready(reply));
        }
        Self { now, context, future }
    }
}

impl App {
    /// Awaits an issued read in place and completes it.
    #[cfg(test)]
    pub(in crate::app) async fn run_settle(&mut self, op: SettleOp) {
        let SettleOp { now, context, future } = op;
        let reply = future.await;
        self.complete_settle(now, context, reply);
    }

    /// Applies a read's reply through the completion half of the read that
    /// issued it.
    fn complete_settle(&mut self, now: Instant, context: SettleContext, reply: SettleReply) {
        match (context, reply) {
            (SettleContext::State { received_before }, SettleReply::State(read)) => {
                self.complete_resync(received_before, now, *read)
            }
            (SettleContext::History { window }, SettleReply::History(read)) => {
                self.complete_rehydrate(window, now, *read)
            }
            (SettleContext::PendingMessages, SettleReply::PendingMessages(read)) => {
                self.complete_pending_messages(now, read)
            }
            _ => unreachable!("a reply always belongs to the read that issued it"),
        }
    }

    /// The loop's settle branch fired: the read in flight has its answer.
    pub(in crate::app) fn on_settle_reply(&mut self, reply: SettleReply) {
        let Some(op) = self.settle_op.take() else { return };
        self.complete_settle(op.now, op.context, reply);
    }

    /// Whether the loop may consume engine-ordered input — inbound frames,
    /// the turn's outcome, task replies — right now.
    ///
    /// Not while a read is in flight: when reads were awaited in place
    /// nothing arrived between a read's request and its completion, and the
    /// fence's handling of what arrives around a read depends on that.
    pub(in crate::app) fn accepts_engine_input(&self) -> bool {
        self.settle_op.is_none()
    }

    /// Whether an engine-bound user action — a submission, a surface's
    /// request, Ctrl+B, an interrupt — may run right now.
    ///
    /// Not while a read is in flight (see [`Self::accepts_engine_input`]),
    /// and not while a finished turn's backlog is still being applied: the
    /// screen still says the turn is running, but the engine has already
    /// ended it, so a message would be steered into a turn that is over.
    pub(in crate::app) fn user_actions_ready(&self) -> bool {
        self.settle_op.is_none() && self.pending_finish.is_none() && !self.is_taking_back
    }

    /// Whether an engine-bound user action must be held rather than run:
    /// it cannot run yet, or something held before it has not run yet.
    pub(in crate::app) fn must_hold(&self) -> bool {
        !self.user_actions_ready() || !self.deferred.is_empty()
    }

    /// The loop's end-of-iteration reconciliation, without waiting on the
    /// engine: nothing while a read is in flight; otherwise the next owed read
    /// that held actions must wait for is issued and, only when none is due,
    /// whatever the user did while the last one was in flight runs, in order.
    ///
    /// Reads first, so the chain one read leaves owed — a snapshot that makes
    /// the conversation and the mailbox owed — still runs back to back, as it
    /// did when reads were awaited in place, and no held prompt lands between
    /// them. Only a read that is owed, allowed by its retry schedule now and
    /// not failing holds the user's actions ([`Self::read_due`]): a read
    /// waiting out a backoff, or retrying after a failure, would otherwise
    /// hold them for as long as the engine stays unwell. Those run first and
    /// the retry goes out after them, so each action waits for at most one
    /// read — as when a keystroke was handled between two settle rounds.
    pub(in crate::app) async fn settle_step(&mut self, now: Instant) {
        // A staged restart is swapped in first: everything after it belongs
        // to the new connection, and the old engine's frames may still fire.
        if self.settle_op.is_some() || self.restarted.is_some() {
            return;
        }
        if self.deferred.is_empty() || self.read_due(now) {
            self.start_settle(now).await;
            return;
        }
        self.run_deferred(now).await;
        self.start_settle(now).await;
    }

    /// Whether a read is due that held actions wait for: owed, allowed by its
    /// schedule now, and not in a run of failures.
    fn read_due(&self, now: Instant) -> bool {
        self.engine_connected
            && ((self.resync_owed(now) && self.resync_recovery.failures() == 0)
                || (self.rehydrate_owed(now) && self.rehydrate_recovery.failures() == 0)
                || (self.pending_messages_owed(now)
                    && self.pending_messages_recovery.failures() == 0))
    }

    /// Issues the first owed and due read — in the order, and under the
    /// gates, of [`Self::settle_with_engine_at`] — and keeps it in flight,
    /// returning whether it did. When none is owed, the catalogue refreshes
    /// run as they always have. Nothing is issued while a restart is staged:
    /// the connection it would go out on is about to be replaced.
    pub(in crate::app) async fn start_settle(&mut self, now: Instant) -> bool {
        if self.settle_op.is_some() || !self.engine_connected || self.restarted.is_some() {
            return false;
        }
        let op = if self.resync_owed(now) {
            self.issue_resync(now)
        } else if self.rehydrate_owed(now) {
            self.issue_rehydrate(now)
        } else if self.pending_messages_owed(now) {
            self.issue_pending_messages(now)
        } else {
            self.refresh_catalogues().await;
            return false;
        };
        self.settle_op = Some(op);
        true
    }

    /// Drops the read in flight without applying it: its answer belongs to a
    /// connection that is gone or about to be. The need it was serving is
    /// owed again, to whatever engine comes next.
    ///
    /// `closing` is a connection being closed on purpose (a logout, a
    /// disconnect): a hole in what the snapshot was holding is then no news
    /// to the user — nothing more was coming from that engine — so it is
    /// not reported as lost events; the reads are simply owed again.
    pub(in crate::app) fn abandon_settle(&mut self, closing: bool) {
        let Some(op) = self.settle_op.take() else { return };
        match op.context {
            SettleContext::State { .. } => {
                self.needs_resync = true;
                if self.view.is_resyncing() {
                    // As a failed read would: the gate opens, and what it held
                    // and continues from the cursor is applied in order.
                    let replay = self.view.abort_resync();
                    for frame in replay.frames {
                        self.dispatch_frame(frame);
                    }
                    match replay.gap {
                        Some(_) if closing => {
                            self.needs_rehydrate = true;
                            self.needs_pending_messages = true;
                        }
                        Some((from, to)) => self.on_events_lost(&format!(
                            "The engine's events {from}-{to} never arrived"
                        )),
                        None => {}
                    }
                }
            }
            SettleContext::History { .. } => self.needs_rehydrate = true,
            SettleContext::PendingMessages => self.needs_pending_messages = true,
        }
    }

    // -- Engine-bound actions taken while a read is in flight ----------------
    //
    // Deferred, never dropped and never sent alongside the read: each runs
    // after it, through exactly the path it would have taken a moment later.
    // Nothing is replayed automatically once it has run.

    /// Holds a submitted draft, or puts it back when too much is waiting.
    pub(in crate::app) fn defer_submission(&mut self, text: String, pastes: u32) {
        if self.deferred.len() >= MAX_DEFERRED {
            self.composer.set_text(text);
            self.pastes_since_submit = pastes;
            self.refused_deferral("your message is back in the composer");
            return;
        }
        let engine = self.view.engine_instance_id().map(str::to_owned);
        self.hold(Deferred::Submit { text, pastes, engine });
    }

    /// Performs a surface's request now, or after the read in flight when it
    /// needs the engine.
    pub(in crate::app) async fn surface_action(&mut self, action: SurfaceAction) {
        // While an engine restart runs, only what answers the current
        // interaction or is this client's own business proceeds; anything
        // else could reach an engine that is about to be replaced, or start a
        // second one.
        if !(matches!(action, SurfaceAction::AnswerPrompt { .. }) || runs_locally(&action))
            && self.restart_blocked("that action")
        {
            return;
        }
        if !self.must_hold() || runs_locally(&action) {
            self.apply_surface_action(action).await;
            return;
        }
        // One decision per prompt: a second answer pressed while the first
        // waits is not held again.
        let action = match action {
            SurfaceAction::AnswerPrompt { allowed, answer } => {
                if self.deferred.iter().any(|held| matches!(held, Deferred::Answer { .. })) {
                    self.hint(WAITING);
                    return;
                }
                let asked = self.request_on_screen();
                Deferred::Answer { asked, allowed, answer, images: self.prompt_images() }
            }
            action => Deferred::Surface { action, engine: self.view.engine_instance_id().map(str::to_owned) },
        };
        if repeat_is_harmless(&action) && self.deferred.contains(&action) {
            self.hint(WAITING);
            return;
        }
        if self.deferred.len() >= MAX_DEFERRED {
            self.refused_deferral("that action was not run");
            return;
        }
        self.hold(action);
    }

    /// The person answered this decision, and the answer waits for the engine.
    pub(in crate::app) fn holds_answer(&self) -> bool {
        let shown = &self.remote.shown;
        self.deferred.iter().any(|held| matches!(held, Deferred::Answer { asked, .. } if asked == shown))
    }

    /// Ctrl+B now, or after the read in flight.
    pub(in crate::app) async fn request_background_now(&mut self) {
        if !self.must_hold() {
            self.background_now().await;
        } else if self.deferred.contains(&Deferred::BackgroundNow) {
            self.hint(WAITING);
        } else if self.deferred.len() >= MAX_DEFERRED {
            self.refused_deferral("that action was not run");
        } else {
            self.hold(Deferred::BackgroundNow);
        }
    }

    /// The user's stop control. Sent at once — a read in flight does not
    /// delay it — unless something is held before it or a finished turn's
    /// backlog is still being applied; then it is held too and runs in order,
    /// so a message sent before it is not overtaken and then run anyway.
    pub(in crate::app) fn request_interrupt(&mut self) {
        self.remote_drops_requests();
        if self.deferred.is_empty() && self.pending_finish.is_none() {
            self.interrupt();
        } else if self.deferred.contains(&Deferred::Interrupt) {
            self.hint(WAITING);
        } else {
            // Never refused for want of room: the stop control must not be
            // the action a full queue turns away.
            self.hold(Deferred::Interrupt);
        }
    }

    /// The final quit. Messages still held for the engine are not dropped
    /// silently: they go back into the input, this quit is refused, and the
    /// next one exits.
    pub(in crate::app) fn request_quit(&mut self) {
        let mut held = Vec::new();
        let mut pastes = 0;
        self.deferred.retain(|action| match action {
            Deferred::Submit { text, pastes: count, .. } => {
                held.push(text.clone());
                pastes += count;
                false
            }
            _ => true,
        });
        if held.is_empty() {
            self.state.should_quit = true;
            return;
        }
        let count = held.len();
        let newer = self.composer.text().to_owned();
        if !newer.is_empty() {
            held.push(newer);
        }
        self.composer.set_text(held.join("\n"));
        self.pastes_since_submit += pastes;
        self.notice(
            format!(
                "{count} message(s) were still waiting for the engine and were not sent; they are \
                 back in the input. Press Ctrl+C twice again to quit."
            ),
            NoticeLevel::Warning,
        );
    }

    /// Puts a held draft back into the input, ahead of whatever was typed
    /// since, which is kept rather than replaced.
    fn give_back(&mut self, text: String, pastes: u32) {
        let newer = self.composer.text().to_owned();
        self.composer.set_text(if newer.is_empty() { text } else { format!("{text}\n{newer}") });
        self.pastes_since_submit += pastes;
    }

    fn hold(&mut self, action: Deferred) {
        self.deferred.push_back(action);
        self.hint(WAITING);
    }

    fn refused_deferral(&mut self, outcome: &str) {
        self.notice(
            format!("Too many actions are still waiting for the engine; {outcome}."),
            NoticeLevel::Warning,
        );
    }

    /// Runs what was held, first in first out, each awaited as it always is.
    /// Stops at a staged restart — what is left runs on the new engine, once
    /// the loop has swapped it in — and likewise waits out a restart still
    /// running, and when an action leaves a read due, so
    /// the read goes out before the next held action, as it would have
    /// between two keystrokes.
    async fn run_deferred(&mut self, now: Instant) {
        while self.user_actions_ready()
            && self.restarted.is_none()
            // Deliberate: what was held before a restart began runs after it
            // ends, on whichever engine is current then — the replacement if
            // it was adopted, the original if not.
            && self.restart.is_none()
            && !self.read_due(now)
        {
            let Some(action) = self.deferred.pop_front() else { break };
            self.run_held(action).await;
        }
    }

    async fn run_held(&mut self, action: Deferred) {
        match action {
            Deferred::Submit { text, pastes, engine } => {
                if self.is_another_engine(engine.as_deref()) {
                    if let Some(task) = task_of_send(&text).map(str::to_owned) {
                        self.give_back(text, pastes);
                        return self.task_is_of_the_old_engine(&task, "your message was not sent. It is back in the input");
                    }
                }
                if self.names_removed_image(&text) {
                    self.give_back(text, pastes);
                    self.notice(
                        "A message that was waiting for the engine refers to an image that was \
                         removed meanwhile, so it was not sent; it is back in the input.",
                        NoticeLevel::Warning,
                    );
                    return;
                }
                // Typed while the submission waited: kept, never replaced
                // by a draft a failed send puts back.
                let newer = self.composer.text().to_owned();
                self.composer.clear();
                self.submit_text(text, pastes).await;
                let restored = self.composer.text().to_owned();
                self.composer.set_text(newer);
                if !restored.is_empty() {
                    self.give_back(restored, 0);
                }
            }
            Deferred::Surface { action, engine } => {
                if self.is_another_engine(engine.as_deref()) {
                    let (row, what) = match &action {
                        SurfaceAction::StopTask(row) => (row, "it was not stopped"),
                        SurfaceAction::BackgroundTask(row) => (row, "it was not moved to the background"),
                        SurfaceAction::MessageTask(row) => (row, "no message was prepared"),
                        _ => return self.apply_surface_action(action).await,
                    };
                    return self.task_is_of_the_old_engine(task_id_of(row), what);
                }
                self.apply_surface_action(action).await
            }
            Deferred::Answer { asked, allowed, answer, images } => {
                self.answer_if_still_asked(asked, allowed, answer, images).await
            }
            Deferred::BackgroundNow => self.background_now().await,
            // A turn that ended meanwhile has nothing left to stop, and an
            // interrupt sent now could only land on the next one.
            Deferred::Interrupt if self.state.is_busy() => self.interrupt(),
            Deferred::Interrupt => {}
        }
    }

    /// What was held runs now, as if no read were owed.
    #[cfg(test)]
    pub(in crate::app) async fn run_held_now(&mut self) {
        self.settle_op = None;
        while let Some(action) = self.deferred.pop_front() {
            self.run_held(action).await;
        }
    }

    /// Sends a held answer, but only to the decision it was given for: that
    /// one must still be the one that the engine waits for, raised by the same engine
    /// instance. Whether its dialog is still open says nothing. Anything else — taken down by a snapshot, replaced by the
    /// next in the queue, or now served by a replacement engine — gets
    /// nothing, and the user is told.
    async fn answer_if_still_asked(
        &mut self,
        asked: Option<RequestKey>,
        allowed: bool,
        answer: Option<String>,
        images: Vec<WireImage>,
    ) {
        if self.state.prompt.is_some() && asked == self.current_request() && asked == self.remote.shown {
            self.retire_prompt_surface();
            self.answer_prompt(allowed, answer, images).await;
            return;
        }
        self.answer_has_no_request();
    }

    /// What was answered is not what the engine waits for. It gets nothing, and the person sees the right
    /// question.
    pub(in crate::app) fn answer_has_no_request(&mut self) {
        self.retire_prompt_surface();
        self.notice(
            "That decision was taken down before your answer could be sent, so nothing was sent.",
            NoticeLevel::Warning,
        );
        self.open_current_prompt();
    }
}

/// Whether pressing the same action twice while it waits means the same as
/// pressing it once — a reload, a delete, a save — so it is held once.
/// Anything else (an effort step, a toggle) is held for every press: two
/// presses are two steps, and a double toggle is not one toggle.
fn repeat_is_harmless(action: &Deferred) -> bool {
    match action {
        Deferred::BackgroundNow | Deferred::Interrupt => true,
        Deferred::Surface { action, .. } => matches!(
            action,
            SurfaceAction::SaveSettings
                | SurfaceAction::SaveMcpServer
                | SurfaceAction::DeleteMcpServer(_)
                | SurfaceAction::DeleteSchedule(_)
                | SurfaceAction::Browser { intent: crate::overlay::Intent::Reload, .. }
        ),
        Deferred::Submit { .. } | Deferred::Answer { .. } => false,
    }
}

/// Whether a surface's request is this client's own business — a file, the
/// clipboard, a notice, another surface — and so never waits for the engine.
fn runs_locally(action: &SurfaceAction) -> bool {
    match action {
        SurfaceAction::SaveSettings
        | SurfaceAction::AnswerSession { .. }
        | SurfaceAction::TypedOverSession { .. }
        | SurfaceAction::PutPromptAside
        | SurfaceAction::HoldsLetter
        | SurfaceAction::NotShownYet
        | SurfaceAction::PasteIntoPrompt
        | SurfaceAction::CancelAuth
        | SurfaceAction::NewMcpServer
        | SurfaceAction::ExplainScheduleCreation
        | SurfaceAction::ExplainSkillToggle
        | SurfaceAction::LinkAction { .. } => true,
        SurfaceAction::Browser { intent, .. } => !matches!(intent, crate::overlay::Intent::Reload),
        _ => false,
    }
}
