//! The application loop.
//!
//! Terminal input and engine notifications arrive on independent channels and
//! are funnelled into the same reducer, so ordering between a keystroke and a
//! streamed token is explicit. Rendering happens once per iteration, only when
//! something actually changed. Reads the loop owes the engine are kept in
//! flight next to the terminal rather than awaited (`app/settle.rs`), so a
//! silent engine never holds typing, scrolling or a menu.

use std::time::Duration;

use anyhow::{Context, Result};
use coda_client::{ClientError, Connection, Engine, EngineCommand, Inbound};
use coda_proto::messages;
use coda_render::{RenderLine, Theme};
use crossterm::event::{KeyCode, KeyEvent};
use futures::future::OptionFuture;
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::sync::oneshot;

mod aside;
mod auth;
mod browsers;
mod slash;
mod clipboard;
mod context_tier;
mod effort;
mod engine;
mod identity;
mod image;
mod input;
mod interrupt;
mod layout;
#[cfg(test)]
mod layout_tests;
mod link;
mod mcp_auth;
mod models;
#[cfg(test)]
mod image_steering_tests;
#[cfg(test)]
mod link_tests;
#[cfg(test)]
mod paste_tests;
#[cfg(test)]
mod perf_bench;
#[cfg(test)]
mod repaint_tests;
mod restart;
#[cfg(test)]
mod restart_tests;
#[cfg(test)]
mod timeline_tests;
mod queue;
mod remote;
mod serve;
mod settings;
mod settle;
#[cfg(test)]
mod settle_tests;
#[cfg(test)]
mod typed_ahead_tests;
mod shell;
mod shutdown;
mod startup_cli;
mod submit;
mod task_controls;
mod turn_finish;
#[cfg(test)]
mod drain_tests;
mod usage;
mod whoami;

use crate::config::{self, Paths};
use crate::commands;
use crate::composer::{Completion, Composer};
use crate::draw;
use crate::keymap::{self, Action, Focus, KeyContext};
use crate::overlay::Intent;
use crate::surface::browser::BrowserKind;
use crate::state::{UiEvent, UiState};
use crate::terminal::TerminalGuard;
use crate::transcript::NoticeLevel;
use crate::viewport::{Viewport, ViewportAnchor};

/// How long a turn may take before we stop waiting on shutdown.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
/// Rows scrolled per mouse wheel notch.
pub(crate) const WHEEL_ROWS: usize = 3;

/// What a pointer gesture asks the clipboard to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PointerAction {
    Copy,
    Paste,
}


/// Minimum interval between streaming (non-critical) frames — 30 FPS.
///
/// Matches C# `UiActor.MinStreamingFrameIntervalMs = 33`.
const MIN_STREAMING_FRAME_MS: u64 = 33;

/// How long the loop waits before running a re-read it owes but has no
/// schedule for.
///
/// Short enough that a stale screen corrects itself immediately, long enough
/// that a read which keeps re-owing one cannot become a spin: each wake costs
/// one settle, and a settle that fails arms a real backoff instead.
const SETTLE_WAKE: Duration = Duration::from_millis(50);

/// How long each frame of the working indicator is held.
///
/// Slower than the frame cap, so the spinner costs at most one extra redraw
/// per interval rather than driving the loop at full rate while idle-but-busy.
const SPINNER_FRAME_MS: u64 = 110;

/// Outcome of an in-flight `session/prompt`.
struct TurnOutcome {
    result: Result<Value, ClientError>,
}

/// The running application.
pub struct App {
    state: UiState,    composer: Composer,
    viewport: Viewport,
    theme: Theme,
    connection: Connection,
    /// Cached rendered rows, invalidated whenever state or width changes.
    rows: Vec<RenderLine>,
    /// Per-block start-row table, parallel to `state.transcript.blocks()`.
    ///
    /// `block_starts[i]` is the index into `rows` where block `i` begins.  A
    /// sentinel entry equal to `rows.len()` is appended.  Rebuilt together
    /// with `rows` whenever the layout is invalidated.
    block_starts: Vec<usize>,
    /// Width the cached rows were laid out for.
    laid_out_width: usize,
    /// Transcript revision and display mode the cached rows were laid out
    /// for: either changing lays the transcript out again.
    laid_out_revision: u64,
    laid_out_mode: coda_render::tool::ToolDisplayMode,
    /// An event was applied since the last layout: a detached viewport is
    /// re-pinned to its anchor even when the rows themselves are reused,
    /// exactly as it was when every event relaid the transcript out.
    reanchor_pending: bool,
    /// Full frame width and row count before reserving a scrollbar column.
    frame_width: usize,
    full_width_row_count: usize,
    dirty: bool,
    /// Set when a critical event arrived since the last frame.  Critical frames
    /// are not throttled.  Matches C# `UiActor.IsCritical`.
    critical_dirty: bool,
    /// When `Some`, a non-critical frame is deferred until this instant.
    frame_deadline: Option<tokio::time::Instant>,
    /// Ctrl+L asked for a real repaint: the next frame first clears the
    /// terminal and forgets what ratatui believes is on it, so every cell is
    /// rewritten — including cells something else wrote behind its back.
    repaint_pending: bool,
    /// When the most recent frame was drawn (wall-clock monotonic).
    last_frame_at: Option<std::time::Instant>,
    /// When the working indicator last advanced a frame.
    spinner_at: Option<std::time::Instant>,
    /// The provider the engine connected with, as it reports it.
    ///
    /// Not the same as `defaultProvider` in settings: the engine uses whatever
    /// credential it actually found. A model preference saved under the wrong
    /// one is written where the engine will never read it, so the choice
    /// silently reverts on the next start.
    connected_provider: Option<String>,
    /// Whether a left-drag selection is genuinely in progress.
    ///
    /// A drag only continues a selection that was explicitly begun. Without
    /// this, a drag starting on a row that consumed the press — a fold header —
    /// updated a selection whose anchor was still at its default, selecting
    /// from the top of the transcript.
    dragging: bool,
    /// The link target a left press landed on, while that click is still whole.
    ///
    /// A release alone is not a click: Windows Terminal can own a Ctrl+click
    /// on a URL, launch it itself and forward only the release. So a link
    /// opens only when its release matches this press, and anything that
    /// breaks the gesture in between — a drag, a modal, focus loss, a resize —
    /// clears it.
    link_press: Option<link::LinkTarget>,
    /// Stable position anchor captured when the viewport detaches.
    ///
    /// Resolved to a new global row on every reflow (width change) so the
    /// user's reading position stays stable while the model is typing.
    detached_anchor: Option<ViewportAnchor>,
    /// Set while a `session/prompt` is outstanding.
    turn: Option<oneshot::Receiver<Result<Value, coda_proto::ResponseError>>>,
    /// Set while a `session/interrupt` is awaiting acknowledgement.
    ///
    /// Held so the engine's answer is observed rather than assumed: see
    /// [`App::interrupt`].
    /// Since when a stop has had no answer.
    interrupt_asked: Option<std::time::Instant>,
    /// A replacement that was not adopted is ending, and the present engine does not have its session back yet.
    is_taking_back: bool,
    interrupt_ack: Option<oneshot::Receiver<Result<Value, coda_proto::ResponseError>>>,
    /// The event fence: what this client has already seen (§2.5).
    pub(crate) view: crate::api::ServeView,
    /// Outstanding permission/question/plan decisions, from the raw
    /// round-trip and from discovery alike.
    pub(crate) pending: crate::api::requests::PendingInteractions,
    /// Set when the engine's authoritative state must be re-read.
    pub(crate) needs_resync: bool,
    /// Set when the conversation itself must be rebuilt from the engine.
    pub(crate) needs_rehydrate: bool,
    /// Set when the model catalogue must be re-read after an engine
    /// replacement this client did not itself stage (an `InstanceChanged`
    /// reception, handled by `on_engine_replaced` in `app/serve.rs`).
    ///
    /// A dedicated flag rather than folding this into every resync: a
    /// resync happens for reasons that say nothing about the model list (a
    /// missed event, a config change), and re-reading `session/models` on
    /// each of those would be a network round-trip this cache does not need.
    /// This is staged exactly once per replacement and consumed by
    /// `settle_with_engine_at`.
    pub(crate) needs_model_refresh: bool,
    /// Set by a task lifecycle event (or a resync) so an open `/tasks` browser
    /// re-reads the engine's registry once, between loop iterations. Events,
    /// not a timer, drive it: nothing polls.
    pub(crate) needs_task_refresh: bool,
    /// Which view `/tasks` shows: active work (the default) or history.
    pub(crate) task_view: crate::browsers::TaskView,
    /// Set when engine-owned user notifications (`session/pendingMessages`)
    /// must be (re-)recovered: at bootstrap, after a dropped-event gap, and
    /// after an engine replacement. Consumed by `settle_with_engine_at`
    /// exactly like `needs_resync`/`needs_rehydrate`.
    pub(crate) needs_pending_messages: bool,
    /// This bus's own cursor (see `coda_agent::message` module docs — NOT an
    /// `EventBus` seq): the *contiguously proven-covered* prefix — every
    /// notification up to and including this cursor has either been shown
    /// (live or via recovery) or explicitly reported lost. Reset to `0`
    /// whenever the engine instance is replaced, since the bus is scoped to
    /// that process.
    ///
    /// This is deliberately **not** simply the highest cursor seen: live
    /// delivery (`app/serve.rs::dispatch_frame`) and recovery
    /// (`pending_messages_at`) are two separate paths that can race and
    /// reorder relative to each other (a bootstrap read still in flight while
    /// a later live message already arrived), and a cursor this client never
    /// actually accounted for — parked in [`Self::pending_messages_seen`] —
    /// must not be silently assumed covered just because something newer
    /// came in. Advanced only by [`serve::App::record_live_pending_message_cursor`]
    /// (contiguous live receipts) and
    /// [`serve::App::advance_pending_messages_baseline`] (a recovery read's
    /// own proof, gap or no gap).
    pub(crate) pending_messages_cursor: u64,
    /// Cursors this client has received *live* that are ahead of
    /// [`Self::pending_messages_cursor`] — out of order relative to the
    /// contiguous watermark, so held rather than folded in immediately. Each
    /// one is consumed once the watermark actually reaches it (a recovery
    /// read fills, or explicitly reports lost, whatever hole came before it).
    /// Cleared whenever the engine instance is replaced, alongside the
    /// cursor itself.
    ///
    /// Bounded by [`serve::PENDING_MESSAGES_SEEN_CAPACITY`]: a persistent
    /// missing prefix (the hole never fills) combined with unbounded live
    /// delivery would otherwise grow this set forever. A *new* out-of-order
    /// cursor that arrives once this is already at capacity is never
    /// admitted — see [`serve::App::record_live_pending_message_cursor`] for
    /// what happens to it instead of being tracked here.
    pub(crate) pending_messages_seen: std::collections::BTreeSet<u64>,
    /// Retry schedule for `session/getState`.
    pub(crate) resync_recovery: serve::Recovery,
    /// Retry schedule for `session/getHistory`.
    pub(crate) rehydrate_recovery: serve::Recovery,
    /// Retry schedule for `session/pendingMessages`.
    pub(crate) pending_messages_recovery: serve::Recovery,
    /// Whether this client may maintain the engine-adjacent files itself.
    pub(crate) access_mode: crate::local::AccessMode,
    /// How long one engine read may stay silent before it counts as a failure.
    /// The loop's own reconciliation reads are kept in flight under this bound
    /// (`app/settle.rs`) rather than awaited, so it never holds the keyboard.
    pub(crate) metadata_timeout: Duration,
    /// The reconciliation read in flight, at most one; see `app/settle.rs`.
    settle_op: Option<settle::SettleOp>,
    /// Engine-bound actions taken while that read was in flight, in order.
    deferred: std::collections::VecDeque<settle::Deferred>,
    /// The draft names this task, and the engine that had it is gone.
    task_of_old_engine: Option<String>,
    /// The engine's own configuration catalogue, when it has been read.
    pub(crate) config_catalog: Option<coda_proto::config::ConfigDescribeResult>,
    /// How long a deliberate stop waits for the engine to go away before it
    /// is killed.
    ///
    /// A field rather than a constant because an authentication transition
    /// depends on this bound being *reached*: the credential is only safe to
    /// delete once the process using it is gone, and a test proving that
    /// ordering must not have to sleep through the production grace period.
    pub(crate) shutdown_grace: Duration,
    /// A two-press chord armed by the previous keystroke, and when.
    armed: Option<(keymap::Chord, std::time::Instant)>,
    /// Open surfaces, topmost last. Owns key routing while non-empty.
    surfaces: crate::surface::stack::SurfaceStack,
    /// Local Coda file locations for this session.
    paths: Paths,
    /// Opt-in display of the routine "showing the most recent N of M
    /// messages" paging notice. Read from settings at boot, updated by
    /// `/settings`.
    pub(super) show_history_paging_notice: bool,
    /// How the engine was launched, so it can be restarted in place.
    engine_command: EngineCommand,
    /// A freshly started engine waiting for the run loop to swap it in.
    restarted: Option<(Engine, mpsc::UnboundedReceiver<Inbound>)>,
    /// The engine restart (`/plugin reload`, `/resume`) running off the loop,
    /// shown as a modal progress box until it reports.
    restart: Option<restart::Restart>,
    /// The channel restart tasks report on.
    restarts: restart::Restarts,
    /// How long a restart may run before its replacement is stopped; a field
    /// so a test can prove the bound without waiting out the real one.
    restart_timeout: Duration,
    /// How a restart starts its engine; replaced in tests.
    restart_boot: restart::Booter,
    /// A turn whose outcome arrived and whose queued frames are still being
    /// applied, a bounded chunk per loop step.
    pending_finish: Option<turn_finish::PendingFinish>,
    /// Images staged by `/image`/clipboard paste; identified by marker, not position.
    staged_images: Vec<image::StagedImage>,
    /// The approval keys of the pending plugin components last shown for each
    /// plugin (by lowercase name): what `/plugin approve <name> --yes` sends.
    reviewed_approvals: std::collections::HashMap<String, Vec<String>>,
    /// The editor an open terminal paste was aimed at when it began, keyed by
    /// its transaction, so its text never lands anywhere else.
    paste_target: Option<(u64, clipboard::PasteTarget)>,
    /// Pastes applied to the current draft, reported (as a count) when it is
    /// submitted.
    pastes_since_submit: u32,
    /// The active drag-selection over the transcript, if any.
    selection: crate::selection::TranscriptSelection,
    /// Screen row where the transcript area starts, captured at draw time.
    ///
    /// Mouse coordinates are screen-relative, so translating a click into a
    /// transcript row needs to know where the transcript begins and how far it
    /// is scrolled. Recording it during the draw keeps the two in step rather
    /// than duplicating the layout arithmetic here.
    transcript_origin: (u16, u16),
    /// The transcript link under the pointer, underlined while hovered.
    hovered_link: Option<draw::HoveredLink>,
    /// The top surface's content rect, captured at draw time for mouse hit-testing.
    surface_content: ratatui::layout::Rect,
    /// Screen cell of the composer's first text column, for click-to-caret.
    composer_origin: (u16, u16),
    /// Cell width available for composer text, captured alongside
    /// `composer_origin` so a click is translated through the exact same
    /// wrapping the composer was last drawn with, rather than one that has
    /// silently drifted from it after a resize.
    composer_text_width: usize,
    /// The effort level currently applied to the session.
    ///
    /// `None` means auto / not set. Updated when the picker confirms a choice.
    /// Used to pre-select the picker at the setting already in effect rather
    /// than defaulting to "high" every time.
    session_effort: Option<String>,
    /// The engine's own diagnostic log path, as reported by its
    /// `initialize` response (`telemetryLogPath`). `None` when the engine
    /// has no healthy diagnostic destination — surfaced by `/log`, not
    /// silently treated as "logging is off".
    engine_log_path: Option<String>,
    /// Where the header's session id is drawn; shared by drawing and hit-testing.
    header_id_rect: Option<ratatui::layout::Rect>,
    /// The scrollbar's drawn geometry and any thumb drag over it.
    scrollbar: clipboard::ScrollbarPointer,
    /// Whether the header's session id is selected (all-or-nothing).
    header_id_selected: bool,
    /// The engine process this application owns — the one it was handed at
    /// launch, and thereafter whichever replacement superseded it.
    ///
    /// Unified deliberately. While only restarts were owned here, an
    /// authentication transition could not stop the *original* engine at all:
    /// it belonged to `main`, so the credential it was using was deleted while
    /// its process was still running and spending it.
    owned_engine: Option<Engine>,
    /// Engines a restart replaced, still being stopped on their own tasks so
    /// the swap never waits for them. Awaited by the teardown and before a
    /// credential change, like the owned engine itself.
    retiring: Vec<tokio::task::JoinHandle<()>>,
    /// Whether an engine is believed to be answering.
    ///
    /// Cleared by a deliberate disconnection so the loop stops reading a
    /// closed channel and stops polling for a recovery that cannot happen,
    /// while every local command keeps working.
    engine_connected: bool,
    /// The running authentication flow, if any.
    auth: auth::AuthState,
    /// How a login opens this profile.
    auth_port: crate::local::auth::AuthPort,
    /// Side questions (`/btw`) in flight and the channel their answers return on.
    asides: aside::Asides,
    /// This session as a chat in push-messenger.
    /// On the heap: the application is moved through the futures of the start, and the main thread has a
    /// small stack.
    remote: Box<remote::Remote>,
    /// The running `!` command and the channel its output returns on.
    shell_jobs: shell::ShellJobs,
    /// `/mcp login|logout` requests in flight and the channel their outcomes return on.
    mcp_auth: mcp_auth::McpAuthRequests,
    /// Where opening and copying a link actually happen; replaced in tests.
    link_effects: Box<dyn link::LinkEffects>,
    /// Input typed while the startup screen was up, replayed one action per
    /// event-loop iteration (see [`Self::queue_input`]).
    startup_input: std::collections::VecDeque<crate::input::InputAction>,
}


impl App {
    /// Queues input the user typed before the UI was running — behind the
    /// startup progress screen. The event loop applies it, in order, exactly
    /// as if it had just been typed: one action per iteration, after the
    /// models are loaded and the preflight has run, so a replayed quit stops
    /// the rest and a replayed Enter meets the same checks as a live one.
    pub fn queue_input(&mut self, actions: Vec<crate::input::InputAction>) {
        self.startup_input.extend(actions);
    }

    /// The next queued action to replay; none once the app is quitting, in
    /// which case whatever was left is dropped.
    fn next_queued_input(&mut self) -> Option<crate::input::InputAction> {
        if self.state.should_quit {
            self.startup_input.clear();
            return None;
        }
        self.startup_input.pop_front()
    }

    /// Runs the UI loop until the user quits or the engine disconnects,
    /// returning the summary the caller prints on exit alongside the run's
    /// outcome — the summary survives a failed cleanup.
    ///
    /// The summary is produced here rather than by the caller because the loop
    /// consumes `self`: usage and session id are only final once it returns.
    ///
    /// **Every** way out of the loop — a quit, a disconnect, a terminal error
    /// — goes through [`Self::finish`], which is the only place this session
    /// is torn down. It is written this way on purpose: the teardown used to
    /// live in a method with no callers at all, so in production the engine's
    /// outstanding requests were left to be cancelled by `Drop`, which cannot
    /// tell a live request from one whose engine has been replaced.
    ///
    /// `engine` is the process the caller started for this session. It is
    /// handed over rather than kept, because a credential change has to stop
    /// and *await* it before writing: a caller holding it could only be told
    /// about the change afterwards, by which time its child has already
    /// outlived the credential it was using.
    pub async fn run(
        mut self,
        guard: &mut TerminalGuard,
        inbound: mpsc::UnboundedReceiver<Inbound>,
        engine: Engine,
        started_at: std::time::Instant,
    ) -> crate::exit::InteractiveExit {
        // One owner for the original and for every replacement after it.
        self.owned_engine = Some(engine);
        let outcome = self.event_loop(guard, inbound).await;
        // `finish` is the whole teardown, engines included: the session is
        // closed out over the connection first, and only then do the
        // processes this loop owns go away.
        let theme = self.theme.clone();
        shutdown::feedback(self.finish(outcome, started_at), guard, &theme).await
    }

    /// Tears the session down and reports what the run produced.
    ///
    /// The single exit for every path through [`Self::run`], including the
    /// failing ones: the engine's outstanding requests are answered or
    /// discarded *before* anything is dropped, then every process this
    /// application owns is asked to stop and awaited, and only then is the
    /// run's own outcome reported, next to a summary that is built either way.
    /// Bound to that order rather than to `?`-propagation, so a failing run
    /// still stops its engines instead of leaking them.
    pub(crate) async fn finish(
        &mut self,
        outcome: Result<()>,
        started_at: std::time::Instant,
    ) -> crate::exit::InteractiveExit {
        let deadline = tokio::time::Instant::now() + self.shutdown_grace;
        self.shell_jobs.abort();
        self.close_restart(deadline).await;
        // Beside the engine, which keeps all of its time.
        let saves = self.remote_saves_the_rest(deadline);
        let closes = async {
            let close_result = self.close_out(deadline).await;
            (close_result, self.stop_owned_engines(deadline).await)
        };
        let ((close_result, stop_result), ()) = tokio::join!(closes, saves);
        // Only a failed cleanup leaves the save unconfirmed; a run that failed
        // on its own but shut down cleanly still saved its session.
        let cleanup_failed = close_result.is_err() || stop_result.is_err();
        let outcome = shutdown::combine(outcome, close_result);
        let outcome = shutdown::combine(outcome, stop_result);
        // Built whether or not anything failed: usage and the session id are
        // worth reporting either way, and the error itself is still returned.
        let mut summary = self.exit_summary(started_at.elapsed());
        summary.persistence_unconfirmed = cleanup_failed;
        crate::exit::InteractiveExit { summary: Some(summary), outcome }
    }

    async fn event_loop(
        &mut self,
        guard: &mut TerminalGuard,
        mut inbound: mpsc::UnboundedReceiver<Inbound>,
    ) -> Result<()> {
        let (turn_tx, mut turn_rx) = mpsc::unbounded_channel::<TurnOutcome>();
        let mut auth_events = self.auth.take_events();
        let mut aside_replies = self.asides.take_replies();
        let mut mcp_auth_replies = self.mcp_auth.take_replies();
        let mut shell_replies = self.shell_jobs.take_replies();
        let mut restart_events = self.restarts.take_events();
        let mut remote_events = self.remote.take_events();

        // The screen first, before anything off this machine is awaited. The
        // model list is a round-trip and the preflight opens a credential
        // store — both bounded, neither instant — and doing them ahead of the
        // first draw left the terminal blank for as long as they took, with
        // no banner, no composer and nothing to say why.
        self.redraw(guard)?;
        self.load_models().await;
        // Says nothing at all when this profile already has a credential, and
        // nothing ever for an engine this client did not start.
        self.preflight().await;
        self.warn_if_paste_is_unframed(crate::terminal::input_status());
        self.remote_connects_by_itself().await;
        self.redraw(guard)?;

        loop {
            // Compute the frame deadline for the timer branch.  When no
            // deferred frame is pending, a far-future deadline is used so the
            // branch competes but never wins before being explicitly armed.
            let frame_deadline = self.frame_deadline.unwrap_or_else(|| {
                tokio::time::Instant::now() + Duration::from_secs(86400)
            });
            // False while a reconciliation read is in flight: everything the
            // engine orders waits behind it, as it did when reads were awaited.
            let engine_input = self.accepts_engine_input();

            // Input typed behind the startup screen comes first, one action
            // per iteration, in place of reading the terminal: it takes the
            // live path, with every between-event step below after each.
            if let Some(action) = self.next_queued_input() {
                self.on_input(action, guard).await?;
            } else {
                tokio::select! {
                    // Engine notifications and server-initiated requests.
                    //
                    // Guarded: after a deliberate disconnection the channel is
                    // closed and `recv` answers `None` immediately and forever,
                    // which would spin the loop at full speed while reporting a
                    // disconnection the user asked for. Paused while a turn is
                    // finishing: frames that arrived after its outcome belong
                    // after it.
                    message = inbound.recv(), if self.engine_connected && self.pending_finish.is_none() && engine_input => match message {
                        Some(message) => self.on_inbound(message),
                        None => {
                            self.set_engine_connected(false);
                            self.notice("The engine disconnected.", NoticeLevel::Error);
                            self.redraw(guard)?;
                            break;
                        }
                    },

                    // An authentication task has something to report.
                    Some(event) = auth_events.recv(), if engine_input => self.on_auth_event(event).await,

                    // A `/btw` side question was answered.
                    Some(reply) = aside_replies.recv(), if engine_input => self.on_aside_reply(reply),

                    // A `/mcp login|logout` finished.
                    Some(reply) = mcp_auth_replies.recv(), if engine_input => self.on_mcp_auth_reply(reply),

                    // An engine restart moved on to its next phase, or finished.
                    Some(event) = restart_events.recv(), if engine_input => self.on_restart_event(event),

                    // The chat in push-messenger, or its connection.
                    Some(event) = remote_events.recv(), if engine_input => self.on_remote_event(event),

                    // A `!` command finished. Not engine-ordered, so never held
                    // behind a read: the slot frees as soon as the command ends.
                    Some(reply) = shell_replies.recv() => self.on_shell_reply(reply),

                    // The reconciliation read in flight has its answer (or its bound).
                    Some(reply) = OptionFuture::from(self.settle_op.as_mut().map(|op| op.future.as_mut())) => {
                        self.on_settle_reply(reply);
                    }

                    // Terminal input.
                    action = crate::terminal::read_input() => match action {
                        Ok(action) => self.on_input(action, guard).await?,
                        Err(error) => return Err(error).context("terminal input failed"),
                    },

                    // A turn finished (delivered via the mpsc relay from the turn branch below).
                    Some(outcome) = turn_rx.recv(), if self.pending_finish.is_none() && engine_input => {
                        self.finish_turn(&mut inbound, outcome);
                    }

                    // The next chunk of a finishing turn's backlog; always ready,
                    // so input and redraws interleave with it rather than wait.
                    () = std::future::ready(()), if self.pending_finish.is_some() && engine_input => {
                        self.continue_finish(&mut inbound);
                    }

                    // The outstanding session/prompt oneshot resolves.
                    //
                    // OptionFuture is Pending when self.turn is None, so this branch
                    // only competes when a turn is actually in flight.  Without this
                    // branch the oneshot would only be polled via try_recv() AFTER
                    // another branch woke the loop, which could leave the TUI stuck
                    // in the "working" state if the engine responded but no other
                    // event arrived.
                    Some(result) = OptionFuture::from(self.turn.as_mut()), if engine_input => {
                        self.turn = None;
                        // result: Result<Result<Value,ResponseError>, RecvError>.
                        // Flatten into Result<Value, ClientError>.
                        let outcome = result
                            .map_err(|_| ClientError::ConnectionClosed)
                            .and_then(|r| r.map_err(ClientError::Rpc));
                        self.remote.outcome_is_due = true;
                        let _ = turn_tx.send(TurnOutcome { result: outcome });
                    }

                    // A deferred streaming frame is due.
                    _ = tokio::time::sleep_until(frame_deadline), if self.frame_deadline.is_some() => {
                        self.frame_deadline = None;
                        // Fall through to the redraw logic below.
                    }

                    // The engine answered an interrupt request. Polled in the
                    // select for the same reason the turn is: a `try_recv` after
                    // the fact only runs when something *else* wakes the loop, and
                    // an idle session waiting to be told its stop failed would
                    // never produce that something else.
                    Some(result) = OptionFuture::from(self.interrupt_ack.as_mut()), if engine_input => {
                        self.interrupt_ack = None;
                        interrupt::settle(&mut *self, result);
                    }
                }
            }

            // A restart stages a new engine; swap it in between iterations so
            // the inbound stream is never replaced mid-await.
            self.swap_in_restarted(&mut inbound).await;

            if self.state.should_quit {
                break;
            }
            // Whatever the event fence asked for: a snapshot after a gap or a
            // reset, a rehydration after the conversation was replaced. Issued
            // here, between iterations, so no read starts while an inbound
            // frame is half-processed — nor while a turn's backlog is still
            // being applied. Never awaited: the read stays in flight and the
            // select above completes it, so a silent engine costs no input.
            if self.pending_finish.is_none() {
                self.remote_step().await;
                self.settle_step(std::time::Instant::now()).await;
                // A held `/model` or `/resume` may have staged a restart.
                self.swap_in_restarted(&mut inbound).await;
            }
            self.tick_spinner();
            self.tick_restart();
            // A tick that moves the displayed second changes the transcript's
            // revision, which is what lays it out again.
            if self.state.tick_thinking(std::time::Instant::now()) {
                self.dirty = true;
            }
            self.dirty |= self.state.hints.prune(std::time::Instant::now());
            self.maybe_redraw(guard)?;
            self.arm_spinner_wakeup();
        }

        Ok(())
    }

    // -- Engine -------------------------------------------------------------

    fn on_turn_finished(&mut self, outcome: TurnOutcome) {
        self.interrupt_asked = None;
        match outcome.result {
            Ok(value) => {
                let result: messages::PromptResult =
                    serde_json::from_value(value).unwrap_or_default();
                self.apply(UiEvent::TurnFinished {
                    interrupted: result.interrupted,
                    error: result.error,
                });
            }
            Err(error) => {
                if matches!(error, ClientError::ConnectionClosed) {
                    self.remote_loses_engine();
                }
                self.apply(UiEvent::TurnFinished { interrupted: false, error: Some(error.to_string()) });
            }
        }
    }

    // -- Terminal input -----------------------------------------------------

    async fn on_key(&mut self, key: KeyEvent) {
        let before = self.remote.last_key.replace(std::time::Instant::now());
        let is_for_requests =
            key.code == KeyCode::Char('o') && key.modifiers == crossterm::event::KeyModifiers::CONTROL;
        if is_for_requests && self.remote_opens_question() {
            return;
        }
        // A running restart owns Esc and Ctrl+C, ahead of surfaces, chords and
        // copying: cancelling it must always work, and at once. Every other
        // key — scrolling, typing — carries on as usual.
        if self.restart.is_some() && crate::lifecycle::is_cancel_key(&key, true) {
            self.cancel_restart();
            return;
        }

        // Ctrl+L repairs the screen whatever has focus: an open surface is
        // exactly when stray output would be hiding something that matters.
        // No surface binds it, so nothing is taken away from them.
        if !self.surfaces.is_empty() && keymap::is_repaint(key) {
            self.armed = None;
            self.state.hints.clear_chord();
            self.request_repaint();
            return;
        }

        // Open surfaces own the keyboard, topmost first. A key the top surface
        // declines falls through to the global keymap below, so opening a
        // surface never disables Ctrl+C. An engine prompt is a surface too,
        // and its Exclusive modality is what keeps it on top rather than the
        // ordering of the branches here.
        if !self.surfaces.is_empty() && !self.quits_over_a_question(key) {
            use crate::surface::stack::StackOutcome;
            match self.surfaces.handle_key(key) {
                StackOutcome::Handled => {
                    self.dirty = true;
                    return;
                }
                StackOutcome::Action(action) => {
                    self.dirty = true;
                    self.surface_action(action).await;
                    return;
                }
                StackOutcome::Ignored => {}
            }
        }

        if self.remote_holds_enter(key, before) {
            return;
        }

        // Ctrl+C copies when there is a selection, matching the Windows console
        // and every terminal emulator. The selection is cleared either way, so
        // a second Ctrl+C still exits — leaving it set would trap the user in a
        // session they cannot quit with the key that normally quits it.
        if key.code == KeyCode::Char('c')
            && key.modifiers.contains(crossterm::event::KeyModifiers::CONTROL)
            && (self.selection.has_selection() || self.header_id_selected)
        {
            self.copy_selection_via_pointer();
            self.selection.clear();
            self.header_id_selected = false;
            self.armed = None;
            self.state.hints.clear_chord();
            self.dirty = true;
            return;
        }

        let action = keymap::resolve(key, self.key_context());
        self.dirty = true;

        // Any other keystroke disarms, so a chord only ever fires on two
        // consecutive presses of the same key.
        if !matches!(action, Action::Arm(_)) {
            self.armed = None;
            self.state.hints.clear_chord();
        }

        match action {
            Action::Insert(c) => {
                self.composer.insert_char(c);
                self.refresh_completions();
            }
            Action::Newline => self.composer.insert_newline(),
            Action::Submit => self.submit().await,

            Action::Backspace => {
                self.composer.backspace();
                self.refresh_completions();
            }
            Action::Delete => {
                self.composer.delete();
            }
            Action::DeleteWordBack => {
                self.composer.delete_word_back();
            }
            Action::DeleteToLineStart => {
                self.composer.delete_to_line_start();
            }
            Action::DeleteToLineEnd => {
                self.composer.delete_to_line_end();
            }

            Action::MoveLeft => {
                self.composer.move_left();
            }
            Action::MoveRight => {
                self.composer.move_right();
            }
            Action::MoveUp => {
                self.composer.move_up();
            }
            Action::MoveDown => {
                self.composer.move_down();
            }
            Action::MoveWordLeft => {
                self.composer.move_word_left();
            }
            Action::MoveWordRight => {
                self.composer.move_word_right();
            }
            Action::MoveLineStart => {
                self.composer.move_line_start();
            }
            Action::MoveLineEnd => {
                self.composer.move_line_end();
            }

            Action::HistoryPrevious => {
                // The engine recall is an RPC; while a read is in flight Up
                // stays local rather than waiting behind it.
                if self.accepts_engine_input() && self.recall_pending_into_composer().await {
                    return;
                }
                if self.recall_unsent_into_composer() {
                    return;
                }
                self.composer.history_previous();
            }
            Action::HistoryNext => {
                self.composer.history_next();
            }

            Action::CompletionRequest => self.refresh_completions(),
            Action::CompletionNext => self.composer.completion_next(),
            Action::CompletionPrevious => self.composer.completion_previous(),
            Action::CompletionAccept => {
                // Fills the input and stops. Accepting never runs: the point
                // is to see what you are about to run, and add arguments.
                self.composer.accept_completion();
            }
            Action::CompletionSubmit => {
                // Runs whatever is highlighted. A candidate is highlighted
                // from the moment the popup opens, so acting on anything else
                // would contradict what is on screen — and it is what makes
                // typing a prefix and pressing Enter run the command rather
                // than submitting an unknown one.
                self.composer.accept_completion();
                self.composer.clear_completions();
                self.submit().await;
            }
            Action::CompletionCancel => self.composer.clear_completions(),

            Action::ScrollUp => {
                self.viewport.scroll_up(1);
                self.remember_position();
            }
            Action::ScrollDown => {
                self.viewport.scroll_down(1);
                self.remember_position();
            }
            Action::PageUp => {
                self.viewport.page_up();
                self.remember_position();
            }
            Action::PageDown => {
                self.viewport.page_down();
                self.remember_position();
            }
            Action::ScrollTop => {
                self.viewport.scroll_to_top();
                self.remember_position();
            }
            Action::ScrollBottom => {
                self.viewport.scroll_to_bottom();
                self.remember_position();
            }

            Action::Interrupt => {
                self.armed = None;
                self.request_interrupt();
            }
            Action::BackgroundNow => self.request_background_now().await,
            Action::Arm(chord) => {
                self.armed = Some((chord, std::time::Instant::now()));
                let hint_text = match chord {
                    keymap::Chord::Exit if self.state.is_busy() => {
                        "Press Ctrl+C again to stop the turn."
                    }
                    keymap::Chord::Exit => "Press Ctrl+C again to exit.",
                    keymap::Chord::Interrupt => "Press Esc again to stop the turn.",
                };
                self.state.hints.push_chord(
                    hint_text,
                    keymap::CHORD_WINDOW,
                    std::time::Instant::now(),
                );
                self.dirty = true;
            }
            Action::Quit => self.request_quit(),
            Action::Repaint => self.request_repaint(),
            Action::Cancel => {
                if self.composer.completion().is_active() {
                    self.composer.clear_completions();
                } else {
                    self.composer.clear();
                    self.staged_images.clear();
                }
            }
            Action::ClearTranscript => self.apply(UiEvent::Cleared),
            Action::Copy => self.copy_to_clipboard(),
            Action::Paste => self.paste_image_from_clipboard(),
            Action::Confirm | Action::None => self.dirty = false,
        }
    }

    // -- Actions ------------------------------------------------------------

    fn interrupt(&mut self) {
        interrupt::request(self)
    }



    fn status_text(&self) -> String {
        let mut out = String::from("Session\n");
        out.push_str(&format!(
            "  id       {}\n",
            self.state.session_id.as_deref().unwrap_or("(none)")
        ));
        out.push_str(&format!(
            "  model    {}\n",
            self.state.model.as_deref().unwrap_or("(unknown)")
        ));
        out.push_str(&format!("  activity {}\n", self.state.activity.label()));
        out.push_str(&format!("  theme    {}\n", self.theme.name));
        out.push_str(&format!(
            "  tools    {}",
            self.state.display_mode.as_str()
        ));
        out
    }

    fn context_text(&self) -> String {
        usage::context_report(&self.state.usage, self.state.model.as_deref())
    }

    fn cost_text(&self) -> String {
        usage::cost_report(&self.state.usage)
    }

    fn doctor_text(&self) -> String {
        let mut out = String::from("Diagnostics\n");
        out.push_str(&format!(
            "  front-end   coda-tui {}\n",
            env!("CARGO_PKG_VERSION")
        ));
        out.push_str(&format!(
            "  session     {}\n",
            self.state.session_id.as_deref().unwrap_or("(none)")
        ));
        out.push_str(&format!(
            "  connected   {}\n",
            if self.connection.is_closed() {
                "no"
            } else {
                "yes"
            }
        ));
        out.push_str(&format!(
            "  cwd         {}\n",
            std::env::current_dir()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| "(unknown)".into())
        ));
        out.push_str(&format!("  commands    {}", commands::COMMANDS.len()));
        out
    }

    // -- Helpers ------------------------------------------------------------

    fn key_context(&self) -> KeyContext {
        let (line, _) = self.composer.cursor_position();
        KeyContext {
            // An open surface takes focus away from the composer. Without
            // this, any key the surface declines is resolved as composer
            // editing and typed into a composer the user cannot see: letters
            // inserted, Backspace deleting, Up loading a past submission —
            // all behind a modal, and submitted on close.
            //
            // A prompt is a surface too, so it needs no separate branch; a
            // second condition reading `state.prompt` would be a second source
            // of truth for the same question.
            focus: if !self.surfaces.is_empty() {
                Focus::Surface
            } else if self.composer.completion().is_active() {
                Focus::Completion
            } else {
                Focus::Composer
            },
            busy: self.state.is_busy(),
            composer_empty: self.composer.is_empty(),
            on_first_line: line == 0,
            on_last_line: line + 1 >= self.composer.line_count(),
            // An armed chord expires, so a press now and a press a minute later
            // are two separate first presses rather than a confirmation.
            armed: self
                .armed
                .filter(|(_, at)| at.elapsed() < keymap::CHORD_WINDOW)
                .map(|(chord, _)| chord),
        }
    }

    /// Recomputes the completion popup for the token under the cursor.
    fn refresh_completions(&mut self) {
        let Some((token, range)) = self.composer.completion_context() else {
            self.composer.clear_completions();
            return;
        };

        if !token.starts_with('/') {
            self.composer.clear_completions();
            return;
        }

        let candidates: Vec<Completion> = commands::complete(&token)
            .into_iter()
            .map(|spec| {
                Completion::new(format!("/{}", spec.name), Some(spec.summary.to_string()))
            })
            .collect();

        if candidates.is_empty() {
            self.composer.clear_completions();
        } else {
            self.composer.set_completions(candidates, range);
        }
    }

    fn apply(&mut self, event: UiEvent) {
        if crate::state::is_critical_event(&event) {
            self.critical_dirty = true;
        } else {
            self.dirty = true;
        }
        self.sync_timeline();
        self.remote_saw(&event);
        let outlives = self.prompt_that_outlives(&event);
        self.state.apply(event);
        self.state.prompt_outlives_turn(outlives);
        self.sync_timeline();
        self.reanchor_pending = true;

        // Keep the prompt surface in lockstep with the reducer. The engine can
        // clear a prompt without it being answered — a turn ending or being
        // interrupted does exactly that — and an Exclusive surface left behind
        // would be undismissable, wedging the interface permanently.
        if self.state.prompt.is_none() {
            self.prompt_is_gone();
        }
    }

    fn notice(&mut self, text: impl Into<String>, level: NoticeLevel) {
        self.apply(UiEvent::Notice {
            text: text.into(),
            level,
        });
    }

    fn output(&mut self, text: impl Into<String>) {
        self.apply(UiEvent::CommandOutput { text: text.into() });
    }

    /// Redraws immediately if warranted, or schedules a deferred frame.
    ///
    /// Critical events bypass the 30 FPS throttle (C# `UiActor.IsCritical`).
    /// Streaming events defer to the deadline so a burst of deltas at >30 FPS
    /// does not cause 60+ redraws per second, while the deferred timer
    /// guarantees the last frame is drawn even if no further events arrive.
    /// Advances the working indicator when its frame is due.
    ///
    /// Time-driven rather than event-driven: the indicator has to keep moving
    /// through the long silences between engine events, which is exactly when
    /// the user most needs telling that anything is still happening.
    fn tick_spinner(&mut self) {
        if !self.state.activity.is_animated() {
            // Reset, so the next turn starts at the first frame rather than
            // wherever the last one stopped.
            self.state.spinner = 0;
            self.spinner_at = None;
            // Not animated is not the same as not busy: keep the pinned row's clock advancing while waiting.
            self.dirty |= self.state.is_busy();
            return;
        }

        let due = self
            .spinner_at
            .is_none_or(|at| at.elapsed() >= Duration::from_millis(SPINNER_FRAME_MS));
        if due {
            self.state.spinner = self.state.spinner.wrapping_add(1);
            self.spinner_at = Some(std::time::Instant::now());
            self.dirty = true;
        }
    }

    /// Wakes the loop when the next indicator frame or hint expiry is due.
    ///
    /// Without this the loop blocks in `select!` until an event arrives, and
    /// the indicator freezes during precisely the long waits it exists to
    /// cover. Never displaces an already-armed deadline, which is a redraw
    /// falling due sooner.
    ///
    /// Also arms a wakeup for the next hint expiry so transient messages
    /// disappear on time even when no other events are arriving.
    /// Arms a timer wakeup for whatever the loop owes itself next: the
    /// spinner, a hint expiry, or a backed-off re-read of the engine's state.
    fn arm_spinner_wakeup(&mut self) {
        if self.frame_deadline.is_some() {
            return;
        }
        let now = std::time::Instant::now();

        let mut deadline: Option<std::time::Instant> = None;

        // Wakeup while busy, animated or not: the pinned row's elapsed clock
        // must advance through a silent wait too.
        if self.state.is_busy() {
            let spinner_due = now + Duration::from_millis(SPINNER_FRAME_MS);
            deadline = Some(match deadline {
                Some(d) => d.min(spinner_due),
                None => spinner_due,
            });
        }

        // The restart's progress box animates on its own frame.
        if let Some(due) = self.restart_wakeup() {
            deadline = Some(deadline.map_or(due, |d| d.min(due)));
        }

        // Hint expiry wakeup.
        if let Some(expiry) = self.state.hints.next_expiry(now) {
            deadline = Some(match deadline {
                Some(d) => d.min(expiry),
                None => expiry,
            });
        }

        // A re-read this client owes itself. The loop only settles when
        // something wakes it, and the two ways a re-read comes to be owed
        // both leave nothing else that would: a *successful* snapshot clears
        // the retry schedule and can still owe another read (a hole in the
        // replayed buffer, a config or steering change it carried), and a
        // failing engine sends no events at all. Either way an idle screen
        // would sit on state it already knows is stale until the user typed.
        //
        // `needs_pending_messages` owes the loop a wakeup for exactly the
        // same reason: a failed `session/pendingMessages` read (or a
        // truncated page still owed a follow-up) leaves nothing else armed,
        // and without an entry here an idle screen with no other traffic
        // never retries it until the user happens to press a key.
        //
        // Gated by each read's own schedule, so a failing engine is retried
        // at the backoff rather than at the speed of this wakeup.
        let owed = [
            (self.needs_resync || self.view.needs_snapshot(), self.resync_recovery.next_attempt()),
            (self.needs_rehydrate, self.rehydrate_recovery.next_attempt()),
            (self.needs_pending_messages, self.pending_messages_recovery.next_attempt()),
        ];
        for due in owed
            .into_iter()
            .filter(|(owed, _)| *owed && self.settle_op.is_none())
            .map(|(_, scheduled)| scheduled.unwrap_or(now + SETTLE_WAKE))
        {
            deadline = Some(match deadline {
                Some(d) => d.min(due),
                None => due,
            });
        }

        if let Some(d) = deadline {
            self.frame_deadline = Some(tokio::time::Instant::from_std(d));
        }
    }

    fn maybe_redraw(&mut self, guard: &mut TerminalGuard) -> Result<()> {
        let has_work = self.dirty || self.critical_dirty;
        if !has_work {
            return Ok(());
        }

        if self.critical_dirty {
            self.critical_dirty = false;
            self.dirty = false;
            self.frame_deadline = None;
            return self.redraw(guard);
        }

        // Non-critical: honour the 30 FPS cap.
        let min_interval = Duration::from_millis(MIN_STREAMING_FRAME_MS);
        let elapsed = self
            .last_frame_at
            .map(|t| t.elapsed())
            .unwrap_or(min_interval);

        if elapsed >= min_interval {
            self.dirty = false;
            self.frame_deadline = None;
            self.redraw(guard)
        } else {
            // Defer: arm the timer for the remaining slice.
            if self.frame_deadline.is_none() {
                let remaining = min_interval - elapsed;
                self.frame_deadline = Some(tokio::time::Instant::now() + remaining);
            }
            Ok(())
        }
    }

    /// Ctrl+L: relay out and, before the next frame (drawn at once), clear
    /// the terminal so every cell is rewritten. Nothing else changes — not
    /// the draft, attachments, transcript, scroll position, surfaces or work.
    fn request_repaint(&mut self) {
        self.repaint_pending = true;
        self.laid_out_width = 0;
        self.state.transcript.clear_render_cache();
        self.critical_dirty = true;
    }

    fn redraw(&mut self, guard: &mut TerminalGuard) -> Result<()> {
        if self.repaint_pending {
            guard.invalidate()?;
            self.repaint_pending = false;
        }
        let size = guard.terminal().size()?;
        let area = ratatui::layout::Rect::new(0, 0, size.width, size.height);
        let regions = self.layout_frame(area);
        let width = regions.transcript.width as usize;

        // Drawing and pointer hit-testing must use the same frame geometry.
        self.capture_frame_geometry(&regions, size.width);

        // Compose the pin row when the user prompt has scrolled out of view.
        let pin_text = self.compose_pin(width);

        // The transcript origin and the top surface's content rect are
        // captured from the draw, so mouse-to-row translation and surface
        // hit-testing always match the geometry that was actually rendered.
        let mut painted = (self.transcript_origin, self.surface_content);
        // Hidden for the duration of the write. Ratatui shows the cursor after
        // painting, at whatever position the frame asked for, but never hides
        // it beforehand — so while cells are being written the hardware cursor
        // is dragged across the screen by the writes and the terminal blinks
        // it wherever it happens to be. Visible as flicker away from the
        // caret, and worse now the working indicator forces a frame every
        // 110ms. Whatever sets a cursor position — the composer, or a focused
        // field in a surface — shows it again at the end of the frame.
        guard.terminal().hide_cursor()?;
        guard.terminal().draw(|frame| {
            painted = self.paint(frame, regions, pin_text.as_deref());
        })?;
        (self.transcript_origin, self.surface_content) = painted;

        self.last_frame_at = Some(std::time::Instant::now());
        self.dirty = false;
        self.critical_dirty = false;
        Ok(())
    }

    /// Paints one laid-out frame: the shell, then every surface bottom-up.
    ///
    /// Returns the transcript origin and the top surface's content rect from
    /// the same pass, for pointer hit-testing.
    pub(super) fn paint(
        &self,
        frame: &mut ratatui::Frame,
        regions: draw::Regions,
        pin: Option<&str>,
    ) -> ((u16, u16), ratatui::layout::Rect) {
        let selection = self.selection.has_selection().then_some(&self.selection);
        let origin = draw::draw_with_layout(
            frame, regions, &self.state, &self.composer, &self.viewport, &self.rows, &self.theme, pin, selection, self.hovered_link, self.header_id_selected, std::time::Instant::now(),
        );
        let mut surface_content = self.surface_content;
        // Surfaces draw last and bottom-up, so a detail sits over its list
        // and the whole stack sits over the shell. Rendered as a second
        // pass rather than a tenth parameter on draw_with_pin.
        for rendered in self.surfaces.render_below(frame.area(), &self.theme, self.restart.is_some()) {
            surface_content = rendered.content;
            draw::draw_surface(frame, &rendered, &self.theme);
        }
        self.paint_restart(frame);
        (origin, surface_content)
    }

    /// Computes the pin text for the current frame, or `None` when the pin
    /// should not be shown.
    fn compose_pin(&self, width: usize) -> Option<String> {
        if !self.state.is_busy() {
            return None;
        }
        // Find the last non-pending user block.
        let (block_idx, user_text) = self
            .state
            .transcript
            .blocks()
            .iter()
            .enumerate()
            .rev()
            .find_map(|(i, b)| {
                if let crate::transcript::Block::User { text, pending: false, .. } = b {
                    Some((i, text.as_str()))
                } else {
                    None
                }
            })?;

        let block_start = self.block_starts.get(block_idx).copied()?;
        let block_end = self.block_starts.get(block_idx + 1).copied().unwrap_or(block_start);

        if !crate::pin::should_show(
            true,
            Some(block_start),
            block_end,
            self.viewport.offset(),
            self.viewport.height(),
        ) {
            return None;
        }

        crate::pin::compose(user_text, width)
    }

    /// Captures a viewport anchor from the current offset if the viewport is
    /// currently following (about to be detached by a scroll).
    /// Shows a passing message on the line above the composer.
    ///
    /// For facts worth saying once and not worth keeping. The transcript is a
    /// record of the conversation; "copied 412 characters" is not part of it,
    /// and putting it there pushed the conversation up the screen to say so.
    pub(super) fn hint(&mut self, text: impl Into<String>) {
        self.state.hints.push_transient(text, std::time::Instant::now());
        self.dirty = true;
    }

    /// Records where the user is now, so a reflow can put them back.
    ///
    /// Recomputed after *every* scroll, not only when the viewport first
    /// detaches. An anchor captured once describes where the user was at that
    /// moment, so every later scroll was undone by the next arriving event —
    /// the transcript jumped back to wherever they had first scrolled away
    /// from, which reads as the panel moving on its own.
    fn remember_position(&mut self) {
        self.detached_anchor = if self.viewport.is_following() {
            None
        } else {
            self.compute_anchor()
        };
    }

    /// Computes a `ViewportAnchor` from the current viewport offset and block layout.
    fn compute_anchor(&self) -> Option<ViewportAnchor> {
        if self.block_starts.is_empty() {
            return None;
        }
        let offset = self.viewport.offset();
        // Binary search: find the last block whose start <= offset.
        let i = self.block_starts.partition_point(|&s| s <= offset);
        let block_index = i.saturating_sub(1);
        let row_within_block = offset.saturating_sub(
            self.block_starts.get(block_index).copied().unwrap_or(0),
        );
        Some(ViewportAnchor {
            block_index,
            row_within_block,
        })
    }

    /// Copies the visible transcript to the clipboard (Ctrl+Y).
    ///
    /// If nothing is visible, the call is a no-op.  A failure to access the
    /// clipboard (e.g. no display server) is reported as a notice rather than
    /// crashing the application.
    /// Opens the settings surface, seeded from the settings on disk.
    fn open_settings_form(&mut self) {
        if !self
            .surfaces
            .push(Box::new(crate::surface::settings::SettingsSurface::open(
                &self.paths,
            )))
        {
            // Refused by an exclusive surface. Say so, rather than appearing
            // to do nothing.
            self.notice(
                "Answer the open prompt first.",
                NoticeLevel::Warning,
            );
        }
        self.dirty = true;
    }

    /// Performs the work a surface asked for.
    ///
    /// The only bridge from a surface to the engine and the filesystem;
    /// surfaces themselves do no I/O, which is what makes them testable
    /// without either.
    async fn apply_surface_action(&mut self, action: crate::surface::SurfaceAction) {
        use crate::surface::SurfaceAction;

        match action {
            SurfaceAction::SaveSettings => {
                // Take the surface first: whether the save succeeds or fails,
                // the modal closes, so a broken settings file cannot trap the
                // user in a form they can only escape by killing the process.
                let Some(surface) = self.surfaces.pop() else {
                    return;
                };
                let Some(settings_surface) = surface
                    .as_any()
                    .downcast_ref::<crate::surface::settings::SettingsSurface>()
                else {
                    // Some other surface emitted SaveSettings. Put it back
                    // rather than closing it and discarding the edit: losing
                    // both the modal and the save with no message is the worst
                    // of the available outcomes.
                    self.surfaces.push(surface);
                    self.notice(
                        "Could not save: unexpected surface.",
                        NoticeLevel::Error,
                    );
                    return;
                };
                let mut settings = crate::config::Settings::load(&self.paths)
                    .unwrap_or_else(|_| crate::config::Settings::empty_at(self.paths.settings()));
                // The form edits two owners' values. Appearance is always
                // this client's; the permission mode and telemetry are read
                // by the engine at *its* startup, so an API-only session
                // saves only its own half and says which half that was.
                settings_surface.apply_client_local(&mut settings);
                let selected_theme = settings_surface.selected_theme();
                let history_notice = settings_surface.history_paging_notice();
                let engine_owned = self.owns_engine_settings();
                if engine_owned {
                    settings_surface.apply_engine_owned(&mut settings);
                }
                match settings.save() {
                    Ok(()) => {
                        // Only once it is on disk: the form promises that
                        // what it shows is what is saved, so a failed save
                        // must not leave the UI wearing an unsaved theme.
                        if let Some(theme) = selected_theme.and_then(Theme::by_name) {
                            self.theme = theme.with_depth(self.theme.depth());
                        }
                        if let Some(show) = history_notice {
                            self.show_history_paging_notice = show;
                        }
                        if engine_owned {
                            self.notice(
                                "Settings saved. Some changes apply on restart.",
                                NoticeLevel::Info,
                            );
                        } else {
                            self.notice(
                                "Appearance settings saved. The permission mode and telemetry \
                                 settings belong to the engine host, which this client did not \
                                 start, so they were left alone.",
                                NoticeLevel::Info,
                            );
                        }
                    }
                    Err(err) => self.notice(
                        format!("Could not save settings: {err}"),
                        NoticeLevel::Error,
                    ),
                }
            }
            SurfaceAction::SaveMcpServer => {
                let Some(surface) = self.surfaces.pop() else {
                    return;
                };
                let Some(editor) = surface
                    .as_any()
                    .downcast_ref::<crate::surface::mcp_editor::McpEditorSurface>()
                else {
                    self.surfaces.push(surface);
                    self.notice("Could not save: unexpected surface.", NoticeLevel::Error);
                    return;
                };

                let draft = editor.draft();
                let original = editor.original().cloned();

                if !self.allow_local_maintenance("MCP server configuration") {
                    return;
                }

                let paths = self.paths.clone();
                let name = draft.name.clone();
                let saved = tokio::task::spawn_blocking(move || {
                    config::save_mcp_server(&paths, &draft, original.as_ref())
                })
                .await;

                match saved {
                    Ok(Ok(())) => {
                        self.notice(
                            format!("Saved MCP server '{name}'. Restart the engine to connect."),
                            NoticeLevel::Info,
                        );
                        // Reflect the change in the list underneath, if it is
                        // still open.
                        if self.browser_kind() == Some(BrowserKind::Mcp) {
                            self.reload_browser().await;
                        }
                    }
                    Ok(Err(err)) => {
                        self.notice(format!("Could not save: {err}"), NoticeLevel::Error)
                    }
                    Err(_) => self.notice("The save was interrupted.", NoticeLevel::Error),
                }
            }
            SurfaceAction::Browser { kind: _, intent } => match intent {
                Intent::Reload => self.reload_browser().await,
                // Anything a browser did not claim for itself. Enter with no
                // configured action opens a detail view, which the browser
                // handled before reaching here.
                Intent::Activate(_)
                | Intent::Toggle(_)
                | Intent::Delete(_)
                | Intent::Key(_, _)
                | Intent::Redraw
                | Intent::Ignored
                | Intent::Close => self.dirty = true,
            },

            // ── Browser row actions ────────────────────────────────────────
            //
            // Flat, and named after the work. Reaching one of these means the
            // browser that raised it declared it at construction, so there is
            // no kind to look up and nothing to forget.
            SurfaceAction::SwitchModel(id) => self.switch_model(&id).await,
            SurfaceAction::ResumeSession(id) => self.resume_to_session(id).await,
            SurfaceAction::TogglePlugin(id) => self.toggle_plugin(&id).await,
            SurfaceAction::UpdatePlugin(id) => self.update_plugin(&id).await,
            SurfaceAction::ToggleMcp(id) => {
                if self.allow_local_maintenance("MCP server configuration") {
                    self.toggle_mcp(&id).await
                }
            }
            SurfaceAction::DeleteSchedule(id) => self.delete_schedule(&id).await,
            action @ (SurfaceAction::BackgroundTask(_) | SurfaceAction::StopTask(_)
            | SurfaceAction::MessageTask(_)) => self.task_row_action(action).await,
            SurfaceAction::ToggleTaskHistory => self.toggle_task_history().await,
            SurfaceAction::PromoteAside(question) => self.promote_aside(question).await,
            SurfaceAction::NewMcpServer => {
                if self.allow_local_maintenance("MCP server configuration") {
                    self.surfaces.push(Box::new(
                        crate::surface::mcp_editor::McpEditorSurface::creating(),
                    ));
                    self.dirty = true;
                }
            }
            SurfaceAction::EditMcpServer(id) => {
                if self.allow_local_maintenance("MCP server configuration") {
                    self.edit_mcp_server(Some(id)).await
                }
            }
            SurfaceAction::DeleteMcpServer(id) => {
                if self.allow_local_maintenance("MCP server configuration") {
                    self.delete_mcp_server(Some(id)).await
                }
            }
            SurfaceAction::ExplainScheduleCreation => self.notice(
                "Ask the agent to create a schedule — it can also bound one, e.g. \
                 \"every hour for the next 7 days\" or \"daily, 7 times\".",
                NoticeLevel::Info,
            ),
            SurfaceAction::ExplainSkillToggle => self.notice(
                "Skills are frontmatter-driven; edit the SKILL.md file to change them.",
                NoticeLevel::Info,
            ),
            SurfaceAction::SubmitAuthChoice => self.start_prepared_login(),
            SurfaceAction::CancelAuth => self.cancel_auth(),
            SurfaceAction::AnswerPrompt { allowed, answer } => {
                self.answer_open_prompt(allowed, answer).await;
            }
            SurfaceAction::AnswerSession { key, choice } => self.answer_session(&key, choice),
            SurfaceAction::HoldsLetter => self.prompt_holds_a_letter(),
            SurfaceAction::NotShownYet => self.dirty = true,
            SurfaceAction::PutPromptAside => self.put_prompt_aside(),
            SurfaceAction::TypedOverSession { key, text, then } => {
                self.remote_was_typed_over(&key, &text, then).await;
            }
            SurfaceAction::PasteIntoPrompt => self.paste_into_question(),
            SurfaceAction::SetEffort { effort, persist, for_model } => {
                self.apply_set_effort(effort, persist, for_model).await;
            }
            SurfaceAction::OpenEffortPicker => {
                // Close the browser first so the picker opens cleanly above it.
                self.retire_browser_surface();
                self.open_effort_picker(None).await;
            }
            SurfaceAction::OpenEffortPickerForModel(model) => {
                // Switch to the row's model first (intentional, visible), then
                // open the picker for it. Switching closes the browser.
                self.switch_model(&model).await;
                self.open_effort_for_model(None, Some(&model)).await;
            }
            SurfaceAction::ShowContextTiersForModel(model) => {
                self.switch_model(&model).await;
                self.cmd_context(&["tier"]).await;
            }
            SurfaceAction::AdjustModelEffort { model, direction } => {
                self.adjust_model_effort(model, direction).await;
            }
            SurfaceAction::LinkAction { url, action } => self.perform_link_action(url, action),
        }
    }
}
