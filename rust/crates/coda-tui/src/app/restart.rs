//! Engine restarts — `/plugin reload` and `/resume` — run off the event loop.
//!
//! Starting the replacement engine and reading what the UI needs from it used
//! to be awaited inline, so the whole terminal froze until the new engine was
//! up: no redraw, no resize, no key. The boot now runs on its own task and
//! reports through a channel the loop selects on, while a modal progress box
//! animates over the screen. Esc or Ctrl+C cancels; a bound stops a boot that
//! never finishes. Until the replacement is ready nothing is touched: the
//! current engine and conversation keep working, and a cancel, timeout or
//! failure stops the half-started engine rather than leaving it behind.

use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use coda_boot::SessionIntent;
use coda_client::{Connection, EngineCommand};
use coda_proto::messages::{self, method};
use futures::future::{BoxFuture, Shared};
use futures::FutureExt;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

use super::slash::plugins_view;
use super::App;
use crate::api::boot::{self, BootError, Booted, Predecessor, StopReason};
use crate::lifecycle::{Progress, Status, FRAME};
use crate::render::untrusted_line;
use crate::state::UiEvent;
use crate::transcript::NoticeLevel;

/// How long a replacement engine may take to start, open the session and
/// answer the reads that follow, before it is stopped.
pub(super) const RESTART_TIMEOUT: Duration = Duration::from_secs(120);

/// What the progress box says under the spinner.
const HINT: &str = "Esc or Ctrl+C: cancel · scrolling still works";

const KEEPS_RUNNING: &str = "Nothing was changed; the current engine keeps running.";

/// An engine that answers a stop does it at once. After this time a turn does not hold a restart back.
const INTERRUPT_WAIT: Duration = Duration::from_secs(5);

/// How long the teardown waits for a cancelled restart before aborting it.
/// A cancelled boot kills and reaps its child within about a second.
const CLOSE_BOUND: Duration = Duration::from_secs(2);

/// What a restart is for; it decides the wording and the reads after boot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum RestartKind {
    Reload,
    Resume,
}

impl RestartKind {
    fn title(self) -> &'static str {
        match self {
            RestartKind::Reload => "Reloading plugins",
            RestartKind::Resume => "Resuming session",
        }
    }

    /// The action, as the refusal notices of `engine_start_allowed` name it.
    fn what(self) -> &'static str {
        match self {
            RestartKind::Reload => "Reloading plugins",
            RestartKind::Resume => "Resuming a session",
        }
    }

    fn cancelled(self) -> &'static str {
        match self {
            RestartKind::Reload => "Cancelled reloading plugins.",
            RestartKind::Resume => "Cancelled resuming the session.",
        }
    }

    /// What a running turn holds back, as its refusal names it.
    fn refused_during_a_turn(self) -> &'static str {
        match self {
            RestartKind::Reload => "/plugin reload",
            RestartKind::Resume => "resuming a session",
        }
    }
}

/// The restart in flight. At most one.
pub(in crate::app) struct Restart {
    pub(in crate::app) kind: RestartKind,
    pub(in crate::app) session_id: String,
    pub(in crate::app) progress: Progress,
    /// Taken by the first cancel, so a cancel is sent once and "was a cancel
    /// asked for" is simply whether it is gone.
    cancel: Option<oneshot::Sender<()>>,
    /// The engine before hung and was ended.
    has_ended_one: bool,
    pub(in crate::app) handle: tokio::task::JoinHandle<()>,
    /// Set by the task as it sends its outcome. A task that has ended
    /// without setting it never will, and nothing else would end the modal.
    reported: Arc<AtomicBool>,
    generation: u64,
    /// When the spinner last advanced a frame.
    advanced_at: std::time::Instant,
}

/// What the restart task reports.
pub(crate) enum RestartEvent {
    Phase { generation: u64, status: Status },
    /// The present engine hangs. It says whether it was ended.
    /// The present engine has its session again, after a replacement that was not adopted.
    TakenBack,
    Hangs { generation: u64, ended: oneshot::Sender<bool> },
    Finished { generation: u64, result: Result<Box<Replacement>, BootError> },
}

/// A started replacement engine and what was read from it before it is
/// adopted — read off the loop, so adopting it awaits nothing.
pub(crate) struct Replacement {
    booted: Booted,
    models: Option<messages::ModelsResult>,
    effort: Option<messages::ReasoningCapabilityResult>,
    /// `/plugin reload` only: what the new engine loaded, or why that could
    /// not be read.
    plugins: Option<Result<messages::PluginsListResult, String>>,
}

/// Starts an engine for a session: the boot itself, injectable so tests can
/// control its timing and outcome. Reports phases to the observer and stops
/// (killing and reaping the child) when the stop future resolves first. The
/// predecessor is the engine it replaces.
pub(crate) type Booter = Arc<
    dyn Fn(
            EngineCommand,
            SessionIntent,
            Box<dyn FnMut(Status) + Send>,
            BoxFuture<'static, StopReason>,
            Predecessor,
        ) -> BoxFuture<'static, Result<Booted, BootError>>
        + Send
        + Sync,
>;

/// The production boot: a real `coda serve` child.
pub(crate) fn default_booter() -> Booter {
    Arc::new(|command, intent, mut observer, stop, old| {
        async move {
            boot::boot_replacing(command, &intent, "coda-tui", &mut *observer, stop, Some(&old)).await
        }
        .boxed()
    })
}

/// The channel restart tasks report on.
pub(crate) struct Restarts {
    tx: mpsc::UnboundedSender<RestartEvent>,
    rx: Option<mpsc::UnboundedReceiver<RestartEvent>>,
    next_generation: u64,
}

impl Default for Restarts {
    fn default() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self { tx, rx: Some(rx), next_generation: 0 }
    }
}

impl Restarts {
    /// The receiving end, for the event loop to select on. Taken once.
    pub(crate) fn take_events(&mut self) -> mpsc::UnboundedReceiver<RestartEvent> {
        self.rx.take().unwrap_or_else(|| mpsc::unbounded_channel().1)
    }
}

type StopSignal = Shared<BoxFuture<'static, StopReason>>;

/// Resolves on a cancel — or a dropped sender, so an abandoned restart stops
/// too — or when the bound runs out. Shared: the boot and the reads after it
/// race the same signal.
fn stop_signal(cancel: oneshot::Receiver<()>, timeout: Duration) -> StopSignal {
    async move {
        tokio::select! {
            _ = cancel => StopReason::Cancelled,
            () = tokio::time::sleep(timeout) => StopReason::TimedOut(timeout),
        }
    }
    .boxed()
    .shared()
}

/// One bounded read from the replacement.
async fn read<T: serde::de::DeserializeOwned>(
    connection: &Connection,
    rpc_method: &str,
    params: Value,
    bound: Duration,
) -> Result<T, String> {
    let value = super::serve::bounded(bound, connection.request(rpc_method, Some(params)))
        .await
        .map_err(|failure| failure.to_string())?;
    serde_json::from_value(value).map_err(|error| error.to_string())
}

/// What the restart task needs, gathered so the task owns all of it.
struct Job {
    boot: Booter,
    /// The engine that runs now. Without a new one it goes on with its session.
    old: Predecessor,
    command: EngineCommand,
    kind: RestartKind,
    session_id: String,
    timeout: Duration,
    read_bound: Duration,
    cancel: oneshot::Receiver<()>,
    tx: mpsc::UnboundedSender<RestartEvent>,
    generation: u64,
    reported: Arc<AtomicBool>,
}

/// The text of a panic's payload, for the notice that reports it.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|text| (*text).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "an internal error occurred".to_string())
}

/// The restart task: boot, read, report. Always reports — a panic in the
/// work is reported as a failure, or the modal would never end — never
/// panics on a closed channel, and never leaves an engine nobody owns
/// running.
async fn run(job: Job) {
    let Job { boot, old, command, kind, session_id, timeout, read_bound, cancel, tx, generation, reported } =
        job;
    let stop = stop_signal(cancel, timeout);
    let phases = tx.clone();
    let observer = Box::new(move |status| {
        let _ = phases.send(RestartEvent::Phase { generation, status });
    });
    let keeps = (old.session_id.as_ref() == Some(&session_id)).then(|| old.clone());
    let intent = SessionIntent::Resume(session_id);
    let work = {
        let tx = tx.clone();
        async move {
            match boot(command, intent, observer, stop.clone().boxed(), old).await {
                Ok(booted) => read_replacement(kind, booted, read_bound, stop, &tx, generation).await,
                Err(error) => Err(error),
            }
        }
    };
    // A panic unwinds through whatever it owned, an engine included, and
    // dropping an engine kills its child.
    let result = match AssertUnwindSafe(work).catch_unwind().await {
        Ok(result) => result,
        Err(payload) => Err(BootError::Internal(panic_message(&*payload))),
    };
    if let (Err(_), Some(old)) = (&result, &keeps) {
        old.takes_back().await;
    }
    reported.store(true, Ordering::SeqCst);
    if let Err(mpsc::error::SendError(RestartEvent::Finished { result: Ok(replacement), .. })) =
        tx.send(RestartEvent::Finished { generation, result })
    {
        // Nobody is listening any more: the replacement will never be
        // adopted, so it must not be left running.
        let _ = replacement.booted.engine.shutdown(Duration::ZERO).await;
    }
}

/// The reads the UI needs from a fresh engine, done before it is adopted so
/// the loop never awaits them. A failed read is not a failed restart; a stop
/// during them is, and the replacement is shut down.
async fn read_replacement(
    kind: RestartKind,
    booted: Booted,
    bound: Duration,
    stop: StopSignal,
    tx: &mpsc::UnboundedSender<RestartEvent>,
    generation: u64,
) -> Result<Box<Replacement>, BootError> {
    let phase = |name: &str| {
        let _ = tx.send(RestartEvent::Phase { generation, status: Status::new(name) });
    };
    let connection = booted.connection.clone();
    let reads = async move {
        phase("loading models");
        let models = read::<messages::ModelsResult>(
            &connection,
            method::MODELS,
            json!({ "refresh": false }),
            bound,
        )
        .await
        .ok();
        let effort = read::<messages::ReasoningCapabilityResult>(
            &connection,
            method::REASONING_CAPABILITY,
            json!({}),
            bound,
        )
        .await
        .ok();
        let plugins = match kind {
            RestartKind::Reload => {
                phase("reading loaded plugins");
                Some(read(&connection, method::PLUGINS_LIST, json!({}), bound).await)
            }
            RestartKind::Resume => None,
        };
        (models, effort, plugins)
    };
    let outcome = tokio::select! {
        read = reads => Ok(read),
        reason = stop => Err(reason),
    };
    match outcome {
        Ok((models, effort, plugins)) => {
            Ok(Box::new(Replacement { booted, models, effort, plugins }))
        }
        Err(reason) => {
            let _ = booted.engine.shutdown(Duration::ZERO).await;
            Err(BootError::Stopped(reason))
        }
    }
}

/// "12s", or "0.5s" for a bound under a second.
fn seconds(bound: Duration) -> String {
    if bound < Duration::from_secs(1) {
        format!("{:.1}s", bound.as_secs_f32())
    } else {
        format!("{}s", bound.as_secs())
    }
}

impl App {
    /// Starts restarting the engine on `session_id` and returns at once;
    /// `false` when refused, and the user was told why.
    pub(in crate::app) fn start_restart(&mut self, kind: RestartKind, session_id: String) -> bool {
        if let Some(running) = &self.restart {
            let title = running.kind.title();
            self.notice(
                format!("{title} is already in progress. Wait for it, or press Esc to cancel it."),
                NoticeLevel::Warning,
            );
            return false;
        }
        // A restart replaces the engine a running turn is streaming from, and
        // while one runs Esc cancels the restart rather than the turn.
        let is_busy = self.state.is_busy() || self.turn.is_some();
        let asked = self.interrupt_asked.filter(|_| is_busy);
        // An engine that hangs never ends its turn.
        if is_busy && asked.is_none_or(|asked| asked.elapsed() < INTERRUPT_WAIT) {
            let what = kind.refused_during_a_turn();
            self.notice(
                if asked.is_some() {
                    format!("The engine has not answered /interrupt yet. Try again in some seconds: then {what} ends it.")
                } else {
                    format!("A turn is running. Wait for it to finish (or /interrupt it) before {what}.")
                },
                NoticeLevel::Warning,
            );
            return false;
        }
        // Before the spawn, not after it: a sign-out's transaction is
        // uncancellable and runs on its own task, so a child started while it
        // is in flight is a child holding a credential about to be deleted.
        if !self.engine_start_allowed(kind.what()) {
            return false;
        }
        let (cancel, cancelled) = oneshot::channel();
        self.restarts.next_generation += 1;
        let generation = self.restarts.next_generation;
        let reported = Arc::new(AtomicBool::new(false));
        let handle = tokio::spawn(run(Job {
            boot: Arc::clone(&self.restart_boot),
            old: Predecessor { ends: Some(self.ends_when_hanging(generation)), ..self.as_predecessor() },
            command: self.engine_command.clone(),
            kind,
            session_id: session_id.clone(),
            timeout: self.restart_timeout,
            read_bound: self.metadata_timeout,
            cancel: cancelled,
            tx: self.restarts.tx.clone(),
            generation,
            reported: Arc::clone(&reported),
        }));
        self.restart = Some(Restart {
            kind,
            session_id,
            progress: Progress::new(kind.title(), boot::PHASE_STARTING),
            cancel: Some(cancel),
            has_ended_one: false,
            handle,
            reported,
            generation,
            advanced_at: std::time::Instant::now(),
        });
        self.dirty = true;
        true
    }

    /// The restart task reported. Anything from a restart that is no longer
    /// the current one is stale, and an engine it started is stopped.
    pub(in crate::app) fn on_restart_event(&mut self, event: RestartEvent) {
        let current = self.restart.as_ref().map(|restart| restart.generation);
        match event {
            RestartEvent::Phase { generation, status } => {
                let Some(restart) = self.restart.as_mut().filter(|_| current == Some(generation))
                else {
                    return;
                };
                // A cancel's own wording stays until the task confirms it.
                if restart.cancel.is_some() {
                    restart.progress.set(status);
                }
                self.dirty = true;
            }
            // The loop goes on with what was held.
            RestartEvent::TakenBack => self.is_taking_back = false,
            RestartEvent::Hangs { generation, ended } => {
                let is_current = current == Some(generation);
                let Some(engine) = self.owned_engine.take_if(|_| is_current) else {
                    let _ = ended.send(false);
                    return;
                };
                if let Some(restart) = &mut self.restart {
                    restart.has_ended_one = true;
                }
                // First: the loop takes the end of a connected engine for the end of everything.
                let instance = self.view.engine_instance_id().map(str::to_string);
                self.pending.decline_live(instance.as_deref());
                self.pending.clear();
                self.forget_the_turn();
                self.set_engine_connected(false);
                self.retiring.push(tokio::spawn(async move {
                    let _ = engine.shutdown(Duration::ZERO).await;
                    let _ = ended.send(true);
                }));
                self.dirty = true;
            }
            RestartEvent::Finished { generation, result } if current != Some(generation) => {
                if let Ok(replacement) = result {
                    self.retire_engine(replacement.booted.engine, Duration::ZERO);
                }
            }
            RestartEvent::Finished { result, .. } => {
                let Some(restart) = self.restart.take() else { return };
                self.critical_dirty = true;
                // A cancel the boot finished ahead of is still a cancel: the
                // user was promised nothing would change.
                let cancelled = restart.cancel.is_none();
                match result {
                    Ok(replacement) if cancelled => {
                        self.retire_replacement(replacement.booted.engine);
                        self.report_stopped(restart.kind, StopReason::Cancelled);
                    }
                    Ok(replacement) => {
                        self.adopt_replacement(restart.kind, &restart.session_id, *replacement);
                    }
                    Err(BootError::Stopped(reason)) => self.report_stopped(restart.kind, reason),
                    Err(_) if cancelled => self.report_stopped(restart.kind, StopReason::Cancelled),
                    Err(error) => self.report_restart_failure(restart.kind, error),
                }
                if restart.has_ended_one {
                    self.notice("The engine of this window did not answer, so Coda ended it.", NoticeLevel::Warning);
                }
            }
        }
    }

    /// Commits a ready replacement: the conversation on screen is replaced by
    /// the new engine's, and what was read from it is applied.
    fn adopt_replacement(&mut self, kind: RestartKind, session_id: &str, replacement: Replacement) {
        let Replacement { booted, models, effort, plugins } = replacement;
        // Asked again now the engine is up: a replacement adopted after a
        // sign-in or sign-out began would be a live engine on a credential
        // that is being changed.
        if self.auth.is_active() {
            self.retire_replacement(booted.engine);
            let doing = match kind {
                RestartKind::Reload => "plugins were being reloaded",
                RestartKind::Resume => "the session was being resumed",
                };
            self.notice(
                format!(
                    "A sign-in or sign-out started while {doing}, so the engine that had \
                     started was stopped and nothing was changed."
                ),
                NoticeLevel::Warning,
            );
            return;
        }
        // Committed: the new engine is up, so the conversation on screen is
        // now the wrong one. `adopt_engine` re-reads the replacement's own
        // history over the top of the cleared transcript.
        self.close_browser();
        self.forget_the_turn();
        self.apply(UiEvent::Cleared);
        self.adopt_engine(booted);
        // The session can be on a different provider or model than the one
        // just left; `adopt_engine` dropped the previous engine's names, and
        // this re-earns them from the process actually running now.
        if let Some(models) = models {
            self.ingest_models_result(&models);
        }
        if let Some(effort) = effort {
            self.remember_effort(effort.current);
        } else {
            // Unread: the old engine's label would describe a process that
            // is no longer running, as `refresh_effort` also decides.
            self.session_effort = None;
            self.state.effort = None;
            self.dirty = true;
        }
        match (kind, plugins) {
            (RestartKind::Reload, Some(Ok(loaded))) => {
                self.output(plugins_view::loaded_plugins(&loaded))
            }
            (RestartKind::Reload, Some(Err(error))) => self.notice(
                format!(
                    "Reloaded, but the new engine's plugins could not be read: {}",
                    untrusted_line(&error)
                ),
                NoticeLevel::Warning,
            ),
            (RestartKind::Reload, None) => {}
            (RestartKind::Resume, _) => {
                self.remote.is_resumed = true;
                let escaped = coda_render::text::sanitize(session_id);
                self.notice(format!("Resumed session {escaped}."), NoticeLevel::Info);
            }
        }
    }

    fn as_predecessor(&self) -> Predecessor {
        Predecessor { connection: self.connection.clone(), session_id: self.state.session_id.clone(), ends: None }
    }

    /// Only the loop has the engine.
    fn ends_when_hanging(&self, generation: u64) -> boot::Ends {
        let tx = self.restarts.tx.clone();
        Arc::new(move || {
            let (ended, answer) = oneshot::channel();
            let _ = tx.send(RestartEvent::Hangs { generation, ended });
            async move { answer.await.unwrap_or(false) }.boxed()
        })
    }

    /// What the person has now, when no new engine came.
    fn what_goes_on(&self) -> String {
        if self.engine_connected {
            return KEEPS_RUNNING.to_owned();
        }
        let id = coda_render::text::sanitize(self.state.session_id.as_deref().unwrap_or_default());
        format!("This window has no engine now; run /resume {id} to start one.")
    }

    /// A replacement that is not adopted. The present engine goes on with the session it may have handed over.
    fn retire_replacement(&mut self, engine: coda_client::Engine) {
        let (old, grace, tx) = (self.as_predecessor(), self.shutdown_grace, self.restarts.tx.clone());
        self.is_taking_back = true;
        self.retiring.push(tokio::spawn(async move {
            // Until it is gone, both could write.
            let _ = engine.shutdown(grace).await;
            old.takes_back().await;
            let _ = tx.send(RestartEvent::TakenBack);
        }));
    }

    /// The engine that had it does not go on, so its end says nothing about the next one.
    fn forget_the_turn(&mut self) {
        self.turn = None;
        self.interrupt_ack = None;
        self.interrupt_asked = None;
    }

    fn report_stopped(&mut self, kind: RestartKind, reason: StopReason) {
        let goes_on = self.what_goes_on();
        match reason {
            StopReason::Cancelled => {
                self.notice(format!("{} {goes_on}", kind.cancelled()), NoticeLevel::Info)
            }
            StopReason::TimedOut(bound) => self.notice(
                format!(
                    "The new engine did not finish starting within {}, so it was stopped. \
                     {goes_on}",
                    seconds(bound)
                ),
                NoticeLevel::Error,
            ),
        }
    }

    fn report_restart_failure(&mut self, kind: RestartKind, error: BootError) {
        let goes_on = self.what_goes_on();
        let reason = error.to_string();
        let reason = untrusted_line(reason.trim_end_matches('.'));
        let text = match (kind, &error) {
            (_, BootError::NotFound(id)) if !self.engine_connected && self.state.session_id.as_ref() == Some(id) => {
                "Nothing of this conversation was saved, so there is nothing to load. Close Coda and start it again."
                    .to_string()
            }
            (RestartKind::Reload, BootError::NotFound(_) | BootError::NoSessions) => {
                "This conversation has not been saved yet (it has no messages), so there is no \
                 session to restart the engine on. Nothing was changed; send a message first, \
                 then /plugin reload."
                    .to_string()
            }
            (RestartKind::Reload, _) => {
                format!("Could not restart the engine: {reason}. {goes_on}")
            }
            (RestartKind::Resume, _) => {
                format!("Could not resume the session: {reason}. {goes_on}")
            }
        };
        self.notice(text, NoticeLevel::Error);
    }

    /// Esc or Ctrl+C while restarting: stop the replacement. Acknowledged on
    /// the very next frame; the task reports once the engine is really gone.
    pub(in crate::app) fn cancel_restart(&mut self) {
        let Some(restart) = self.restart.as_mut() else { return };
        if let Some(cancel) = restart.cancel.take() {
            let _ = cancel.send(());
        }
        restart.progress.acknowledged = true;
        restart.progress.status.detail = Some("Cancelling — stopping the new engine…".into());
        self.critical_dirty = true;
    }

    /// Part of the teardown: a restart still running is cancelled and awaited
    /// — for at most [`CLOSE_BOUND`], so the engines the application owns
    /// keep their share of `deadline` — then aborted: dropping the task drops
    /// the engine, whose child is killed on drop. A replacement that finished
    /// but was never handled goes the same way: the loop's receiver is gone
    /// by now, so the task's own send fails and it shuts the engine down, or
    /// the queued event is dropped with its engine.
    pub(in crate::app) async fn close_restart(&mut self, deadline: tokio::time::Instant) {
        let Some(mut restart) = self.restart.take() else { return };
        if let Some(cancel) = restart.cancel.take() {
            let _ = cancel.send(());
        }
        let bound = deadline.min(tokio::time::Instant::now() + CLOSE_BOUND);
        if tokio::time::timeout_at(bound, &mut restart.handle).await.is_err() {
            restart.handle.abort();
            let _ = restart.handle.await;
        }
    }

    /// Whether a restart is running; says so, naming `what` was refused.
    pub(in crate::app) fn restart_blocked(&mut self, what: &str) -> bool {
        let Some(restart) = &self.restart else { return false };
        let title = restart.kind.title();
        self.notice(
            format!(
                "{title} is in progress, so {what} did not run and was not queued. Wait for it \
                 to finish, or press Esc to cancel it."
            ),
            NoticeLevel::Warning,
        );
        true
    }

    /// Advances the progress spinner when its frame is due — and ends a
    /// restart whose task is gone without having reported, which would
    /// otherwise hold the modal, Esc and every command forever.
    pub(in crate::app) fn tick_restart(&mut self) {
        let Some(restart) = self.restart.as_mut() else { return };
        if restart.handle.is_finished() && !restart.reported.load(Ordering::SeqCst) {
            let kind = restart.kind;
            self.restart = None;
            self.critical_dirty = true;
            self.report_restart_failure(
                kind,
                BootError::Internal("the restart task ended without reporting".into()),
            );
            return;
        }
        if restart.advanced_at.elapsed() >= FRAME {
            restart.progress.advance();
            restart.advanced_at = std::time::Instant::now();
            self.dirty = true;
        }
    }

    /// When the progress spinner next needs a frame, while a restart runs.
    pub(in crate::app) fn restart_wakeup(&self) -> Option<std::time::Instant> {
        self.restart.as_ref().map(|restart| restart.advanced_at + FRAME)
    }

    /// Draws the progress box over everything else.
    pub(in crate::app) fn paint_restart(&self, frame: &mut ratatui::Frame) {
        if let Some(restart) = &self.restart {
            crate::lifecycle::render(frame, frame.area(), &restart.progress, HINT, &self.theme);
        }
    }
}
