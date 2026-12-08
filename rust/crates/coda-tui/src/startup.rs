//! What the launch flags ask for.
//!
//! Only the re-export now. `SessionIntent`/`from_flags` live in `coda-boot`
//! because they are pure: no disk access, no terminal, no running engine.
//!
//! **`resolve()` is gone.** It read `SessionTranscriptStore` and called
//! `coda_agent::session::fork` to turn an intent into a session id *before*
//! an engine existed, which made this front-end a privileged component: it
//! knew where the engine keeps its transcripts and what format they are in,
//! and an external orchestrator driving the same public API could not do what
//! it did. The resolution now happens through the engine, in
//! [`crate::api::boot`]: spawn the core, `session/listSessions` (read-only and
//! valid before `initialize`), `initialize { sessionId }`, then `session/fork`
//! when forking.
//!
//! Moving it into `coda-boot` instead would have satisfied a naive "the TUI
//! must not depend on `coda-agent`" check while changing nothing about who
//! reads the files, so it was deleted rather than relocated.

pub use coda_boot::SessionIntent;

use std::future::Future;
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use coda_client::{Engine, EngineCommand, Inbound};
use coda_render::Theme;
use futures::{Stream, StreamExt};
use tokio::sync::watch;

use crate::api::boot::{StopReason, PHASE_STARTING};
use crate::input::InputAction;
use crate::lifecycle::{self, Control, Driven, Progress, Status};
use crate::terminal::TerminalGuard;

/// The launch this CLI invocation describes, assembled but not started.
///
/// Separated from [`connect`] because the *preflight* runs between the two: a
/// first run, or a launch whose explicitly-selected provider has no
/// credential, has to be offered a sign-in **before** a child is spawned, and
/// the account it connects is applied to this command. A function that
/// assembled and spawned in one step left no seam for that at all.
pub fn engine_command(
    cli: &crate::cli::Cli,
    prepare: impl FnOnce(EngineCommand) -> EngineCommand,
) -> Result<EngineCommand> {
    let working_dir = cli.resolved_directory()?;
    let mut command = EngineCommand::new(cli.engine_program().as_os_str())
        .arg("serve")
        .working_dir(&working_dir);
    command = prepare(command);
    for arg in &cli.engine_args {
        command = command.arg(std::ffi::OsString::from(arg));
    }
    Ok(command)
}

/// Launches the engine this CLI invocation asked for and becomes its client.
///
/// The whole launch — which binary, which working directory, and the
/// local-maintenance contract that follows from those — lives here rather
/// than in `main`, so the shipped path and the path a test exercises are the
/// same code. A binary that assembled this itself was how the standalone
/// front-end came to claim `TrustedLocal` for an engine the user had
/// explicitly pointed elsewhere.
pub async fn connect(
    command: EngineCommand,
    theme: Theme,
    access_mode: crate::local::AccessMode,
) -> Result<(
    crate::app::App,
    Engine,
    tokio::sync::mpsc::UnboundedReceiver<Inbound>,
)> {
    crate::app::App::connect(command, theme, access_mode).await
}

/// [`connect`] with the engine's startup phases reported to `reporter`, and
/// stopped (the half-started engine shut down) when the user cancels.
pub async fn connect_reporting(
    command: EngineCommand,
    theme: Theme,
    access_mode: crate::local::AccessMode,
    reporter: &Reporter,
) -> Result<(
    crate::app::App,
    Engine,
    tokio::sync::mpsc::UnboundedReceiver<Inbound>,
)> {
    let observer = reporter.clone();
    let (app, engine, inbound) = crate::app::App::boot_observed(
        command,
        theme,
        &SessionIntent::New,
        access_mode,
        &mut move |status| observer.status(status),
        reporter.stopped(),
    )
    .await?;
    // A Ctrl+C that landed just as the boot finished: the session is open,
    // but the user asked for none. Stop the engine here, awaited, rather than
    // leave it to be killed when the startup drops this value.
    if reporter.is_stopped() {
        let _ = engine.shutdown(Duration::ZERO).await;
        return Err(StartupCancelled.into());
    }
    Ok((app, engine, inbound))
}

/// [`engine_command`] then [`connect`], for a caller with no preflight to run.
pub async fn connect_from_cli(
    cli: &crate::cli::Cli,
    theme: Theme,
    prepare: impl FnOnce(EngineCommand) -> EngineCommand,
) -> Result<(
    crate::app::App,
    Engine,
    tokio::sync::mpsc::UnboundedReceiver<Inbound>,
)> {
    let command = engine_command(cli, prepare)?;
    connect(command, theme, cli.access_mode()).await
}

// ---------------------------------------------------------------------------
// Startup progress
// ---------------------------------------------------------------------------

/// Cloneable handle the startup work reports its phase through, and learns
/// from that the user cancelled.
#[derive(Clone)]
pub struct Reporter {
    status: Arc<watch::Sender<Status>>,
    stop: watch::Receiver<bool>,
}

impl Reporter {
    /// A reporter, the receiver of what it reports and the switch that stops
    /// the work.
    fn channel() -> (Self, watch::Receiver<Status>, watch::Sender<bool>) {
        let (status, statuses) = watch::channel(Status::new(PHASE_STARTING));
        let (stop_tx, stop) = watch::channel(false);
        (Self { status: Arc::new(status), stop }, statuses, stop_tx)
    }

    /// Moves on to `phase`, with no detail.
    pub fn set(&self, phase: &str) {
        self.status(Status::new(phase));
    }

    pub fn status(&self, status: Status) {
        self.status.send_replace(status);
    }

    /// Whether the user has cancelled the startup.
    pub fn is_stopped(&self) -> bool {
        *self.stop.borrow()
    }

    /// Resolves once the user has cancelled the startup; never otherwise.
    pub fn stopped(&self) -> impl Future<Output = StopReason> + Send + 'static {
        let mut stop = self.stop.clone();
        async move {
            if stop.wait_for(|stopped| *stopped).await.is_err() {
                // The startup ended without a cancel; nothing will stop us now.
                std::future::pending::<()>().await;
            }
            StopReason::Cancelled
        }
    }
}

/// Startup ended because the user pressed Ctrl+C.
#[derive(Debug)]
pub struct StartupCancelled;

impl std::fmt::Display for StartupCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Startup cancelled; no session was started.")
    }
}

impl std::error::Error for StartupCancelled {}

/// What [`with_progress`] hands back once the work succeeded: its value, the
/// terminal (already set up for the interactive UI) and whatever the user
/// typed while waiting, to be replayed into the UI.
pub struct Started<T> {
    pub value: T,
    pub guard: TerminalGuard,
    pub typed_ahead: Vec<InputAction>,
}

/// The phase applied after the session is open: `--model`, `--effort`, ….
pub const PHASE_APPLYING: &str = "applying startup options";

/// How long a cancelled startup may take to stop its engine cooperatively
/// before the work is dropped (which kills the child outright).
const STOP_GRACE: Duration = Duration::from_secs(3);

const HINT: &str = "Ctrl+C: cancel";
const HINT_CANCELLING: &str = "Cancelling; stopping the engine…";

/// Why an interactive launch with its output redirected starts nothing.
pub const NO_TERMINAL: &str = "Coda's interactive UI needs a terminal (stdout is redirected). \
                               Use `coda run` for non-interactive use.";

/// Runs the startup `work` behind an animated progress screen, so a slow
/// engine (an MCP server that takes its time, a cold disk) never leaves the
/// user looking at a frozen terminal.
///
/// On a terminal the alternate screen is entered at once and a box shows the
/// phase the work reports, its detail and the elapsed time. Ctrl+C cancels:
/// the work is told to stop (see [`Reporter::stopped`]), given a moment to
/// shut its engine down, and dropped. Any failure — including a cancel —
/// restores the terminal *before* the error is returned, so it prints on the
/// normal screen. Keys typed while waiting are returned for the UI to replay.
///
/// Without a terminal on stdin no screen is drawn: the work runs plainly, its
/// error prints as an ordinary error, and the terminal is only set up
/// afterwards, exactly as before this screen existed. Without a terminal on
/// stdout the interactive UI cannot work at all, so nothing is started and an
/// error says so.
pub async fn with_progress<T, F, Fut>(
    capture_mouse: bool,
    theme: &Theme,
    work: F,
) -> Result<Started<T>>
where
    F: FnOnce(Reporter) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    use std::io::IsTerminal;
    let started = Instant::now();
    if !std::io::stdout().is_terminal() {
        anyhow::bail!(NO_TERMINAL);
    }
    if !std::io::stdin().is_terminal() {
        let (reporter, _statuses, _stop) = Reporter::channel();
        let value = work(reporter).await?;
        let guard = TerminalGuard::enter(capture_mouse).context("failed to set up the terminal")?;
        return Ok(Started { value, guard, typed_ahead: Vec::new() });
    }

    let mut guard = TerminalGuard::enter(capture_mouse).context("failed to set up the terminal")?;
    let inputs = futures::stream::unfold((), |_| async {
        Some((crate::terminal::read_input().await, ()))
    })
    .boxed();
    let outcome = run_startup(started, work, inputs, STOP_GRACE, |progress| {
        let hint = if progress.acknowledged { HINT_CANCELLING } else { HINT };
        guard
            .terminal()
            .draw(|f| lifecycle::render(f, f.area(), progress, hint, theme))
            .map(|_| ())
    })
    .await;
    match outcome {
        Outcome::Ready { value, typed_ahead, feedback_error } => {
            // The work succeeded and the UI is about to take the terminal
            // over; a progress frame that failed to draw costs nothing more.
            if let Some(error) = feedback_error {
                tracing::warn!("startup progress feedback failed: {error:#}");
            }
            Ok(Started { value, guard, typed_ahead })
        }
        Outcome::Failed { error, feedback_error } => {
            log_feedback(feedback_error);
            Err(restored(guard, error))
        }
        Outcome::Cancelled { feedback_error } => {
            log_feedback(feedback_error);
            Err(restored(guard, StartupCancelled.into()))
        }
    }
}

fn log_feedback(feedback_error: Option<anyhow::Error>) {
    if let Some(error) = feedback_error {
        tracing::warn!("startup progress feedback failed: {error:#}");
    }
}

/// Restores the terminal, then hands back `error` — with a restoration
/// failure added, never in its place.
fn restored(guard: TerminalGuard, error: anyhow::Error) -> anyhow::Error {
    match guard.restore_for_exit() {
        Ok(()) => error,
        Err(restoration) => with_restoration_failure(error, &restoration),
    }
}

/// `error`, kept as the cause, under a context that describes only the
/// restoration failure.
fn with_restoration_failure(error: anyhow::Error, restoration: &dyn std::fmt::Display) -> anyhow::Error {
    error.context(format!("terminal restoration failed: {restoration:#}"))
}

/// How [`run_startup`] ended. `feedback_error` is the first render or input
/// failure; it never stopped the work.
pub(crate) enum Outcome<T> {
    Ready {
        value: T,
        typed_ahead: Vec<InputAction>,
        feedback_error: Option<anyhow::Error>,
    },
    Failed {
        error: anyhow::Error,
        feedback_error: Option<anyhow::Error>,
    },
    Cancelled {
        feedback_error: Option<anyhow::Error>,
    },
}

/// The terminal-independent core of [`with_progress`]: drives `work` while
/// `draw` is called with the latest reported progress, collects typed-ahead
/// input, and on Ctrl+C stops the work — cooperatively for up to `grace`,
/// then by dropping it — before returning.
pub(crate) async fn run_startup<T, F, Fut, S>(
    started: Instant,
    work: F,
    inputs: S,
    grace: Duration,
    draw: impl FnMut(&Progress) -> io::Result<()>,
) -> Outcome<T>
where
    F: FnOnce(Reporter) -> Fut,
    Fut: Future<Output = Result<T>>,
    S: Stream<Item = io::Result<InputAction>> + Unpin,
{
    let (reporter, statuses, stop) = Reporter::channel();
    let mut work = std::pin::pin!(work(reporter));
    let mut inputs = inputs;
    let mut draw = draw;
    let mut progress = Progress::new("", PHASE_STARTING);
    progress.started = started;
    let mut paint = |frame: usize, acknowledged: bool| {
        progress.frame = frame;
        progress.acknowledged = acknowledged;
        progress.set(statuses.borrow().clone());
        draw(&progress)
    };

    let mut typed_ahead = Vec::new();
    let driven = lifecycle::drive(
        "startup",
        work.as_mut(),
        &mut inputs,
        |action| classify(action, &mut typed_ahead),
        &mut paint,
    )
    .await;
    match driven {
        Driven::Finished { output: Ok(value), feedback_error } => {
            Outcome::Ready { value, typed_ahead, feedback_error }
        }
        Driven::Finished { output: Err(error), feedback_error } => {
            Outcome::Failed { error, feedback_error }
        }
        Driven::Cancelled { feedback_error } => {
            // Ask the work to stop its engine and let it, still animating, for
            // a bounded moment; whatever is left is dropped on return, which
            // kills a child it still holds (`kill_on_drop`).
            stop.send_replace(true);
            let stopping = lifecycle::drive(
                "startup",
                tokio::time::timeout(grace, work.as_mut()),
                &mut inputs,
                |_| Control::Ignore,
                |frame, _| paint(frame, true),
            )
            .await;
            let feedback_error = match stopping {
                Driven::Finished { feedback_error: later, .. }
                | Driven::Cancelled { feedback_error: later } => feedback_error.or(later),
            };
            Outcome::Cancelled { feedback_error }
        }
    }
}

/// Ctrl+C cancels; a resize redraws; keys, pastes and focus changes are kept
/// for the UI.
fn classify(action: &InputAction, typed_ahead: &mut Vec<InputAction>) -> Control {
    match action {
        InputAction::Key(key) if lifecycle::is_cancel_key(key, false) => Control::Cancel,
        InputAction::Resize(..) => Control::Redraw,
        InputAction::Key(_)
        | InputAction::PasteStarted { .. }
        | InputAction::PasteText { .. }
        | InputAction::PasteAborted { .. }
        | InputAction::FocusGained
        | InputAction::FocusLost => {
            typed_ahead.push(action.clone());
            Control::Ignore
        }
        InputAction::Mouse(_) => Control::Ignore,
    }
}

#[cfg(test)]
mod progress_tests {
    use super::*;
    use crate::api::boot::PHASE_LOADING;
    use crate::input::PasteSource;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn key(c: char) -> InputAction {
        InputAction::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
    }

    fn ctrl_c() -> InputAction {
        InputAction::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
    }

    #[tokio::test]
    async fn keys_typed_during_startup_are_kept_in_order() {
        let paste_started = InputAction::PasteStarted { txn: 1 };
        let paste = InputAction::PasteText {
            text: "pasted".into(),
            source: PasteSource::Terminal,
            txn: 1,
        };
        let inputs = futures::stream::iter(vec![
            Ok(key('a')),
            Ok(paste_started.clone()),
            Ok(InputAction::Resize(80, 24)),
            Ok(paste.clone()),
            Ok(InputAction::FocusGained),
            Ok(key('b')),
        ])
        .chain(futures::stream::pending());
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            run_startup(
                Instant::now(),
                |_| async {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    Ok(7)
                },
                inputs,
                STOP_GRACE,
                |_| Ok(()),
            ),
        )
        .await
        .expect("startup must finish");
        let Outcome::Ready { value, typed_ahead, feedback_error } = outcome else {
            panic!("the startup did not succeed");
        };
        assert_eq!(value, 7);
        assert!(feedback_error.is_none());
        assert_eq!(
            typed_ahead,
            vec![key('a'), paste_started, paste, InputAction::FocusGained, key('b')]
        );
    }

    #[test]
    fn a_restoration_failure_names_itself_and_keeps_the_error_as_its_cause() {
        let error = anyhow::anyhow!("engine exploded").context("failed to start");
        let restoration = anyhow::anyhow!("console gone");
        let combined = with_restoration_failure(error, &restoration);
        assert_eq!(
            format!("{combined:#}"),
            "terminal restoration failed: console gone: failed to start: engine exploded"
        );
        let cancelled = with_restoration_failure(StartupCancelled.into(), &restoration);
        assert!(cancelled.downcast_ref::<StartupCancelled>().is_some());
    }

    #[tokio::test]
    async fn a_work_error_is_returned_unchanged() {
        let outcome = run_startup(
            Instant::now(),
            |_| async { Err::<(), _>(anyhow::anyhow!("engine exploded").context("failed to start")) },
            futures::stream::pending(),
            STOP_GRACE,
            |_| Ok(()),
        )
        .await;
        let Outcome::Failed { error, feedback_error } = outcome else {
            panic!("the error was lost");
        };
        assert!(feedback_error.is_none());
        assert_eq!(format!("{error:#}"), "failed to start: engine exploded");
    }

    #[tokio::test]
    async fn frames_show_the_reported_phase_before_the_work_completes() {
        let polled = std::cell::Cell::new(false);
        let started = Instant::now() - Duration::from_secs(2);
        let mut frames = Vec::new();
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            run_startup(
                started,
                |reporter| {
                    let polled = &polled;
                    async move {
                        polled.set(true);
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        reporter.status(
                            Status::new(PHASE_LOADING).with_detail("waiting for MCP server: slow"),
                        );
                        tokio::time::sleep(Duration::from_millis(300)).await;
                        Ok("done")
                    }
                },
                futures::stream::pending(),
                STOP_GRACE,
                |progress| {
                    frames.push((
                        polled.get(),
                        progress.headline(),
                        progress.status.detail.clone(),
                        progress.started,
                    ));
                    Ok(())
                },
            ),
        )
        .await
        .expect("startup must finish");
        assert!(matches!(outcome, Outcome::Ready { value: "done", .. }));
        assert_eq!(
            frames[0],
            (false, "Starting engine\u{2026}".to_string(), None, started),
            "the first frame precedes the work"
        );
        assert!(
            frames.iter().any(|(_, headline, detail, _)| {
                headline == "Loading plugins and MCP servers\u{2026}"
                    && detail.as_deref() == Some("waiting for MCP server: slow")
            }),
            "{frames:?}"
        );
        assert!(frames.len() >= 4, "the screen kept animating: {frames:?}");
    }

    #[cfg(windows)]
    mod hanging {
        use super::*;
        use crate::api::boot::tests::hanging::{hanging_engine, released, until_held};

        /// Sends Ctrl+C once the hanging child holds its file; returns when.
        async fn cancel_once_held(
            path: &std::path::Path,
            input: futures::channel::mpsc::UnboundedSender<io::Result<InputAction>>,
        ) -> Instant {
            until_held(path).await;
            let at = Instant::now();
            input.unbounded_send(Ok(ctrl_c())).unwrap();
            at
        }

        #[tokio::test]
        async fn ctrl_c_stops_a_hanging_engine_and_returns_promptly() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("held.txt");
            let command = hanging_engine(&path);
            let (input, inputs) = futures::channel::mpsc::unbounded();
            let mut draws = Vec::new();
            let startup = run_startup(
                Instant::now(),
                |reporter| async move {
                    let observer = reporter.clone();
                    crate::api::boot::boot_observed(
                        command,
                        &SessionIntent::New,
                        "coda-test",
                        &mut move |status| observer.status(status),
                        reporter.stopped(),
                    )
                    .await
                    .map_err(anyhow::Error::new)
                },
                inputs,
                STOP_GRACE,
                |progress| {
                    draws.push((Instant::now(), progress.acknowledged));
                    Ok(())
                },
            );
            let (outcome, pressed) = tokio::time::timeout(Duration::from_secs(60), async {
                let (outcome, pressed) = tokio::join!(startup, cancel_once_held(&path, input));
                (outcome, pressed)
            })
            .await
            .expect("the startup must end once cancelled");
            let returned = Instant::now();
            assert!(matches!(outcome, Outcome::Cancelled { feedback_error: None }));
            let acknowledged = draws
                .iter()
                .find(|(_, ack)| *ack)
                .map(|(at, _)| *at)
                .expect("the cancel was drawn");
            assert!(
                acknowledged.saturating_duration_since(pressed) < Duration::from_millis(200),
                "acknowledged after {:?}",
                acknowledged.saturating_duration_since(pressed)
            );
            assert!(
                returned - pressed < Duration::from_secs(3),
                "returned after {:?}",
                returned - pressed
            );
            assert!(released(&path).await, "the cancelled engine was left running");
        }

        #[tokio::test]
        async fn work_that_ignores_the_stop_is_dropped_and_its_engine_killed() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("held.txt");
            let command = hanging_engine(&path);
            let (input, inputs) = futures::channel::mpsc::unbounded();
            let startup = run_startup(
                Instant::now(),
                |_| async move {
                    let _engine = Engine::spawn(command)?;
                    std::future::pending::<()>().await;
                    Ok(())
                },
                inputs,
                Duration::from_millis(200),
                |_| Ok(()),
            );
            let (outcome, pressed) = tokio::time::timeout(Duration::from_secs(60), async {
                tokio::join!(startup, cancel_once_held(&path, input))
            })
            .await
            .expect("the startup must end once cancelled");
            assert!(matches!(outcome, Outcome::Cancelled { .. }));
            assert!(pressed.elapsed() < Duration::from_secs(2), "{:?}", pressed.elapsed());
            assert!(released(&path).await, "the dropped engine was left running");
        }
    }
}