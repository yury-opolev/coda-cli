//! The bootstrap order every Coda front-end shares.
//!
//! Before this stage the interactive TUI and `coda run` resolved
//! `--resume`/`--continue`/`--fork` by reading `.coda/sessions` themselves
//! (`SessionTranscriptStore::list`, `coda_agent::session::fork`) and only then
//! started an engine. That made the front-end a privileged component: it knew
//! where the engine keeps its files and what format they are in, and an
//! external orchestrator driving the same API could not do what it did.
//!
//! The order is now the one the contract documents (§2.8):
//!
//! 1. **spawn the core** — an ordinary `coda serve` child, the same process an
//!    external orchestrator would launch;
//! 2. **`session/listSessions`** — read-only and valid *before* `initialize`,
//!    which is what makes "pick a session before a session exists" possible
//!    without a filesystem read;
//! 3. **`initialize { sessionId }`** — resuming is part of the handshake
//!    because the engine seeds its history while initialising. `fork` makes it a
//!    copy, and then the original is only read;
//! 4. **`session/fork`** — only when an engine of before did not know `fork`.
//!
//! No step reads a transcript, constructs a `.coda/sessions` path, or links
//! the agent runtime. `tests/conventions.rs` enforces that, including the
//! laundering variant — moving the reads into `coda-boot` and calling *that*
//! would satisfy a naive "no `coda_agent` in `coda-tui`" grep while changing
//! nothing.

use coda_boot::SessionIntent;
use coda_client::{ClientError, Connection, Engine, EngineCommand, Inbound};
use coda_proto::history::SessionSummaryDto;
use coda_proto::messages::{self, method, InitializeResult};
use coda_proto::startup::{StartupPhase, StartupProgress, STARTUP_PROGRESS_ENV};
use std::future::Future;
use std::time::Duration;
use tokio::sync::{mpsc, watch};

use super::view::client_capabilities;
use crate::lifecycle::Status;

/// Why a launch could not open the session it was asked for.
#[derive(Debug)]
pub enum BootError {
    /// The core would not start.
    Spawn(ClientError),
    /// An explicit id was given and the engine has no such session.
    NotFound(String),
    /// Another engine has the session active. The text is the engine's own.
    InUse(String),
    /// The engine that is to be replaced has the session and hangs, and it is not for this client to end it.
    NoAnswer,
    /// `--resume`/`--fork` was asked for and this workspace has no sessions.
    ///
    /// Deliberately *not* raised for `--continue`: "carry on from where I
    /// was" in a fresh directory means starting, not being told off.
    NoSessions,
    /// The handshake or a bootstrap RPC failed.
    Rpc(ClientError),
    /// The caller stopped the boot before it finished; the half-started
    /// engine has been shut down and reaped.
    Stopped(StopReason),
    /// The work starting the engine failed in an unexpected way (a panic);
    /// any engine it had started has been dropped, which kills its child.
    Internal(String),
}

/// Why a caller stopped a boot that had not finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// The user asked to stop (Esc / Ctrl+C).
    Cancelled,
    /// The boot ran past the caller's bound.
    TimedOut(Duration),
}

/// The phase reported while the engine process is being started.
pub const PHASE_STARTING: &str = "starting engine";
/// The phase reported while the engine loads plugins and connects MCP servers.
pub const PHASE_LOADING: &str = "loading plugins and MCP servers";
/// The phase reported while the session is resolved and the handshake runs.
pub const PHASE_OPENING: &str = "opening session";

/// Longer than the engine itself waits for the end of a turn.
const HAND_OVER_WAIT: Duration = Duration::from_secs(12);
/// The person waits for the end of the restart meanwhile.
const TAKE_BACK_WAIT: Duration = Duration::from_secs(2);

/// How many still-starting MCP servers a status names before summarising.
const NAMED_SERVERS: usize = 3;
/// The widest a server name may be in a status.
const SERVER_NAME_WIDTH: usize = 40;

/// What an engine startup progress report means to someone waiting for it.
fn describe(progress: &StartupProgress) -> Status {
    match progress.phase {
        StartupPhase::Credentials => {
            Status::new(PHASE_STARTING).with_detail("connecting to the model provider")
        }
        StartupPhase::Plugins => Status::new(PHASE_LOADING),
        StartupPhase::Mcp => Status::new(PHASE_LOADING).with_detail(mcp_detail(progress)),
        StartupPhase::Ready => Status::new(PHASE_OPENING),
    }
}

fn mcp_detail(progress: &StartupProgress) -> String {
    let pending = progress.pending.len();
    let total = usize::try_from(progress.total).unwrap_or(usize::MAX).max(pending);
    if pending == 0 {
        return format!("MCP servers ready ({total} of {total})");
    }
    // Server names are user configuration and reach a terminal.
    let mut names: Vec<String> = progress
        .pending
        .iter()
        .take(NAMED_SERVERS)
        .map(|name| {
            coda_render::text::truncate_with_ellipsis(
                &coda_render::text::sanitize(name),
                SERVER_NAME_WIDTH,
            )
        })
        .collect();
    if pending > NAMED_SERVERS {
        names.push(format!("and {} more", pending - NAMED_SERVERS));
    }
    let noun = if pending == 1 { "server" } else { "servers" };
    format!(
        "waiting for MCP {noun}: {} ({} of {total} ready)",
        names.join(", "),
        total - pending
    )
}

impl std::fmt::Display for BootError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BootError::Spawn(error) => write!(f, "failed to start the engine: {error}"),
            // Sanitised: the id came from the command line and is about to be
            // printed to a terminal that interprets escape sequences.
            BootError::NotFound(id) => write!(
                f,
                "No session '{}' in this directory.",
                coda_render::text::sanitize(id)
            ),
            BootError::NoAnswer => {
                write!(f, "the engine of this window does not answer, and it has the session")
            }
            BootError::InUse(text) => write!(f, "{}", coda_render::text::sanitize(text)),
            BootError::NoSessions => write!(f, "No sessions in this directory yet."),
            BootError::Rpc(error) => write!(f, "the engine rejected the handshake: {error}"),
            BootError::Stopped(StopReason::Cancelled) => {
                write!(f, "the engine start was cancelled")
            }
            BootError::Stopped(StopReason::TimedOut(bound)) if *bound < Duration::from_secs(1) => {
                write!(f, "the engine did not finish starting within {:.1}s", bound.as_secs_f32())
            }
            BootError::Stopped(StopReason::TimedOut(bound)) => {
                write!(f, "the engine did not finish starting within {}s", bound.as_secs())
            }
            BootError::Internal(message) => {
                write!(f, "the restart failed unexpectedly: {message}")
            }
        }
    }
}

impl std::error::Error for BootError {}

/// A started, initialised engine and everything the caller needs to drive it.
pub struct Booted {
    pub engine: Engine,
    pub inbound: mpsc::UnboundedReceiver<Inbound>,
    pub connection: Connection,
    pub initialize: InitializeResult,
    /// The session the engine is actually running — after a fork, the *new*
    /// one.
    pub session_id: String,
    /// The session a fork was taken from, when one was.
    pub forked_from: Option<String>,
    /// Things worth telling the user about how the launch resolved.
    pub notices: Vec<String>,
}

/// The engine that a new one replaces. When it has the session that the new one opens, it hands it over.
#[derive(Clone)]
pub struct Predecessor {
    pub connection: Connection,
    pub session_id: Option<String>,
    /// Ends it when it hangs, if it belongs to this client. `false`: it does not.
    pub ends: Option<Ends>,
}

pub type Ends = std::sync::Arc<dyn Fn() -> futures::future::BoxFuture<'static, bool> + Send + Sync>;

impl Predecessor {
    /// The key for `initialize`. One that is gone, or does not know sessions that are active only once, gives
    /// none: then the new engine finds out by itself whether the session is free. One that hangs would keep the
    /// session for ever, and the person would be locked out by the own window.
    async fn hands_over(&self) -> Result<Option<String>, BootError> {
        let asked = self.connection.request(method::HAND_OVER, None);
        match tokio::time::timeout(HAND_OVER_WAIT, asked).await {
            Ok(Ok(answer)) => Ok(answer["key"].as_str().map(str::to_owned)),
            Ok(Err(error @ ClientError::Rpc(_))) if !is_unknown(&error) => Err(BootError::Rpc(error)),
            Ok(Err(_)) => Ok(None),
            Err(_) if self.ends_if_ours().await => Ok(None),
            Err(_) => Err(BootError::NoAnswer),
        }
    }

    pub async fn ends_if_ours(&self) -> bool {
        match &self.ends {
            Some(ends) => ends().await,
            None => false,
        }
    }

    /// The new engine did not come: the old one goes on with its session.
    pub async fn takes_back(&self) {
        let asked = self.connection.request(method::TAKE_BACK, None);
        let _ = tokio::time::timeout(TAKE_BACK_WAIT, asked).await;
    }
}

fn is_unknown(error: &ClientError) -> bool {
    matches!(error, ClientError::Rpc(rpc) if rpc.code == coda_proto::error_codes::METHOD_NOT_FOUND)
}

/// Runs the bootstrap for `intent`.
///
/// `client_info` is the front-end's own name (`coda-tui`, `coda-run`), which
/// the engine records; it is not used to grant anything.
pub async fn boot(
    command: EngineCommand,
    intent: &SessionIntent,
    client_info: &'static str,
) -> Result<Booted, BootError> {
    boot_observed(command, intent, client_info, &mut |_| {}, std::future::pending()).await
}

/// The one boot path: [`boot`] with its phases reported to `observer` and
/// stopped when `stop` resolves first.
///
/// [`PHASE_STARTING`] is reported before the engine is spawned; after that
/// the engine's own startup progress (see [`coda_proto::startup`]) drives
/// the status, ending at [`PHASE_OPENING`]. An engine that reports nothing
/// stays at [`PHASE_STARTING`].
///
/// A stopped boot shuts the half-started engine down without a grace period
/// and reaps it before returning, so cancelling or timing out never leaves an
/// orphan process holding the workspace.
pub async fn boot_observed(
    command: EngineCommand,
    intent: &SessionIntent,
    client_info: &'static str,
    observer: &mut (dyn FnMut(Status) + Send),
    stop: impl Future<Output = StopReason>,
) -> Result<Booted, BootError> {
    boot_replacing(command, intent, client_info, observer, stop, None).await
}

/// [`boot_observed`] for an engine that replaces another one of this client.
pub async fn boot_replacing(
    command: EngineCommand,
    intent: &SessionIntent,
    client_info: &'static str,
    observer: &mut (dyn FnMut(Status) + Send),
    stop: impl Future<Output = StopReason>,
    predecessor: Option<&Predecessor>,
) -> Result<Booted, BootError> {
    observer(Status::new(PHASE_STARTING));
    let command = command.env(STARTUP_PROGRESS_ENV, "1");
    let (engine, inbound) = Engine::spawn(command).map_err(BootError::Spawn)?;
    let connection = engine.connection();
    let mut progress = Some(engine.startup_progress());

    let outcome = {
        // Scoped so the in-flight resolve, which borrows the connection, is
        // dropped before a stopped engine is shut down.
        let resolve = async {
            let key = match (predecessor, intent) {
                (Some(old), SessionIntent::Resume(id)) if old.session_id.as_ref() == Some(id) => {
                    // Its answer means that the new engine is up. Only then the old one has to stand back.
                    connection.request(method::GET_STATE, None).await.map_err(BootError::Rpc)?;
                    old.hands_over().await?
                }
                _ => None,
            };
            resolve_with_key(&connection, intent, client_info, key).await
        };
        tokio::pin!(resolve, stop);
        loop {
            tokio::select! {
                resolved = &mut resolve => break Ok(resolved),
                reason = &mut stop => break Err(reason),
                changed = progress_changed(&mut progress), if progress.is_some() => {
                    match changed {
                        Some(payload) => {
                            if let Some(report) =
                                payload.as_deref().and_then(StartupProgress::parse_payload)
                            {
                                observer(describe(&report));
                            }
                        }
                        // The engine's stderr closed: nothing more will come.
                        None => progress = None,
                    }
                }
            }
        }
    };

    match outcome {
        Ok(Ok(opened)) => Ok(Booted {
            engine,
            inbound,
            connection,
            initialize: opened.initialize,
            session_id: opened.session_id,
            forked_from: opened.forked_from,
            notices: opened.notices,
        }),
        // A child left running behind a failed launch is a stray process
        // holding the workspace open, and on Windows it also holds file
        // handles.
        Ok(Err(error)) => {
            let _ = engine.shutdown(Duration::from_secs(5)).await;
            Err(error)
        }
        Err(reason) => {
            let _ = engine.shutdown(Duration::ZERO).await;
            Err(BootError::Stopped(reason))
        }
    }
}

/// The next startup progress payload, or `None` once the engine's stderr has
/// closed. Only polled while `progress` is `Some`.
async fn progress_changed(
    progress: &mut Option<watch::Receiver<Option<String>>>,
) -> Option<Option<String>> {
    let receiver = progress.as_mut()?;
    receiver.changed().await.ok()?;
    let payload = receiver.borrow_and_update().clone();
    Some(payload)
}

/// What the bootstrap RPCs resolved to.
#[derive(Debug)]
pub struct Opened {
    pub initialize: InitializeResult,
    pub session_id: String,
    pub forked_from: Option<String>,
    pub notices: Vec<String>,
}

/// Steps 2-4 of the bootstrap, over an already-connected engine.
///
/// Split out so the *actual* sequence the runtime runs can be driven against
/// a recording server in a test — proving which methods a launch really calls,
/// and therefore that it reads no engine-private files. A test against a
/// re-implementation of these steps would prove only that the test agrees
/// with itself.
pub async fn resolve_and_initialize(
    connection: &Connection,
    intent: &SessionIntent,
    client_info: &str,
) -> Result<Opened, BootError> {
    resolve_with_key(connection, intent, client_info, None).await
}

async fn resolve_with_key(
    connection: &Connection,
    intent: &SessionIntent,
    client_info: &str,
    hand_over_key: Option<String>,
) -> Result<Opened, BootError> {
    let mut notices = Vec::new();

    // Step 2: read-only discovery, only when the intent actually needs it.
    // An explicit `--resume <id>` does not: the engine validates the id
    // during `initialize` and answers with a typed "no such session", so
    // listing first would be a second round-trip that adds nothing.
    let resolved = match intent {
        SessionIntent::New => None,
        SessionIntent::Resume(id) => Some(id.clone()),
        SessionIntent::Latest => match latest(connection).await.map_err(BootError::Rpc)? {
            Some(id) => Some(id),
            None => {
                // "Carry on from where I was" in a directory with no history
                // means starting, not being told off. `--resume`/`--fork`,
                // which name a thing that should exist, still fail loudly.
                notices
                    .push("No previous session in this directory; starting a new one.".to_string());
                None
            }
        },
        SessionIntent::Fork(source) => {
            let sessions = super::list_sessions(connection, None)
                .await
                .map_err(BootError::Rpc)?
                .sessions;
            match source {
                Some(id) if sessions.iter().any(|s| &s.session_id == id) => Some(id.clone()),
                Some(id) => return Err(BootError::NotFound(id.clone())),
                None => match newest(&sessions) {
                    Some(id) => Some(id),
                    None => return Err(BootError::NoSessions),
                },
            }
        }
    };

    // Step 3: the handshake, resuming as part of it.
    let mut params = messages::InitializeParams::new(client_info)
        .with_client_capabilities(client_capabilities());
    params.session_id = resolved.clone();
    params.hand_over_key = hand_over_key;
    params.fork = matches!(intent, SessionIntent::Fork(_)).then_some(true);
    let params = serde_json::to_value(params).unwrap_or_default();
    let initialize: InitializeResult =
        match connection.request(method::INITIALIZE, Some(params)).await {
            Ok(value) => serde_json::from_value(value)
                .map_err(|error| BootError::Rpc(ClientError::Serde(error)))?,
            Err(error) => {
                return Err(match (&error, &resolved) {
                    (ClientError::Rpc(rpc), Some(id))
                        if rpc.code == messages::error_code::SESSION_NOT_FOUND =>
                    {
                        BootError::NotFound(id.clone())
                    }
                    (ClientError::Rpc(rpc), _) if rpc.code == messages::error_code::SESSION_IN_USE => {
                        BootError::InUse(rpc.message.clone())
                    }
                    _ => BootError::Rpc(error),
                })
            }
        };

    let mut session_id = initialize.session_id.clone();
    let mut forked_from = initialize.forked_from.clone();

    // Step 4: an engine of before opened the original, so it is asked for the copy now. The engine — not
    // this client — writes it.
    if matches!(intent, SessionIntent::Fork(_)) && forked_from.is_none() {
        let value = connection
            .request(method::FORK, Some(serde_json::json!({})))
            .await
            .map_err(BootError::Rpc)?;
        match value.get("newSessionId").and_then(|v| v.as_str()) {
            Some(new_id) => {
                forked_from = Some(session_id.clone());
                session_id = new_id.to_string();
            }
            None => notices.push("Forked, but the engine did not report the new id.".to_string()),
        }
    }

    Ok(Opened { initialize, session_id, forked_from, notices })
}

/// The most recent saved session, or `None` when there are none.
async fn latest(connection: &Connection) -> Result<Option<String>, ClientError> {
    let result = super::list_sessions(connection, None).await?;
    Ok(newest(&result.sessions))
}

/// Picks the newest summary explicitly rather than trusting document order.
///
/// The engine does sort newest-first today, but "most recent" is the property
/// that matters and the DTO carries the timestamp to decide it. `createdUtc`
/// is RFC 3339 in UTC, so a lexicographic maximum is the same ordering — the
/// comparison is on the value the engine published, not on a re-derived one.
fn newest(sessions: &[SessionSummaryDto]) -> Option<String> {
    sessions
        .iter()
        .max_by(|a, b| a.created_utc.cmp(&b.created_utc))
        .map(|s| s.session_id.clone())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn summary(id: &str, created: &str) -> SessionSummaryDto {
        SessionSummaryDto {
            session_id: id.into(),
            created_utc: created.into(),
            message_count: 2,
            preview: "hello".into(),
            preview_truncated: false,
            is_current: false,
            name: None,
        }
    }

    #[test]
    fn the_newest_session_is_chosen_by_its_timestamp_not_by_list_order() {
        let sessions = vec![
            summary("older", "2026-09-01T10:00:00+00:00"),
            summary("newest", "2026-09-08T09:00:00+00:00"),
            summary("middle", "2026-09-04T11:00:00+00:00"),
        ];
        assert_eq!(newest(&sessions).as_deref(), Some("newest"));
    }

    #[test]
    fn an_empty_workspace_has_no_newest_session() {
        assert_eq!(newest(&[]), None);
    }

    #[test]
    fn boot_errors_sanitise_an_id_that_came_from_the_command_line() {
        let error = BootError::NotFound("a\u{1b}[31mb".into());
        let text = error.to_string();
        assert!(!text.contains('\u{1b}'), "an escape sequence reached the terminal: {text:?}");
    }

    fn recorder(phases: &std::sync::Mutex<Vec<String>>) -> impl FnMut(Status) + Send + '_ {
        move |status: Status| phases.lock().unwrap().push(status.phase)
    }

    #[tokio::test]
    async fn a_spawn_failure_is_reported_before_opening() {
        let phases = std::sync::Mutex::new(Vec::new());
        let mut observer = recorder(&phases);
        let command = EngineCommand::new("coda-no-such-program-for-boot-tests");
        let result = boot_observed(
            command,
            &SessionIntent::New,
            "coda-test",
            &mut observer,
            std::future::pending(),
        )
        .await;
        assert!(matches!(result, Err(BootError::Spawn(_))), "{:?}", result.err());
        assert_eq!(*phases.lock().unwrap(), vec![PHASE_STARTING.to_string()]);
    }

    fn mcp(pending: &[&str], total: u32) -> StartupProgress {
        StartupProgress {
            phase: StartupPhase::Mcp,
            pending: pending.iter().map(|name| name.to_string()).collect(),
            total,
        }
    }

    #[test]
    fn startup_phases_read_as_boot_statuses() {
        let credentials = describe(&StartupProgress::phase(StartupPhase::Credentials));
        assert_eq!(credentials.phase, PHASE_STARTING);
        assert_eq!(credentials.detail.as_deref(), Some("connecting to the model provider"));
        let plugins = describe(&StartupProgress::phase(StartupPhase::Plugins));
        assert_eq!((plugins.phase.as_str(), plugins.detail), (PHASE_LOADING, None));
        let ready = describe(&StartupProgress::phase(StartupPhase::Ready));
        assert_eq!((ready.phase.as_str(), ready.detail), (PHASE_OPENING, None));
    }

    #[test]
    fn mcp_progress_names_the_servers_still_starting() {
        let one = describe(&mcp(&["slow"], 2));
        assert_eq!(one.phase, PHASE_LOADING);
        assert_eq!(one.detail.as_deref(), Some("waiting for MCP server: slow (1 of 2 ready)"));
        assert_eq!(
            describe(&mcp(&["a", "b", "c"], 4)).detail.as_deref(),
            Some("waiting for MCP servers: a, b, c (1 of 4 ready)")
        );
        assert_eq!(
            describe(&mcp(&["a", "b", "c", "d", "e"], 5)).detail.as_deref(),
            Some("waiting for MCP servers: a, b, c, and 2 more (0 of 5 ready)")
        );
        assert_eq!(
            describe(&mcp(&[], 4)).detail.as_deref(),
            Some("MCP servers ready (4 of 4)")
        );
    }

    #[test]
    fn mcp_server_names_are_sanitised_and_bounded() {
        let long = "x".repeat(100);
        let detail = describe(&mcp(&["a\u{1b}[31mb", &long], 2)).detail.unwrap();
        assert!(!detail.contains('\u{1b}'), "{detail:?}");
        assert!(!detail.contains(&"x".repeat(41)), "{detail:?}");
    }

    #[test]
    fn a_stop_reason_reads_as_what_happened() {
        assert_eq!(
            BootError::Stopped(StopReason::Cancelled).to_string(),
            "the engine start was cancelled"
        );
        assert_eq!(
            BootError::Stopped(StopReason::TimedOut(Duration::from_secs(30))).to_string(),
            "the engine did not finish starting within 30s"
        );
        assert_eq!(
            BootError::Stopped(StopReason::TimedOut(Duration::from_millis(300))).to_string(),
            "the engine did not finish starting within 0.3s"
        );
    }

    #[cfg(windows)]
    pub(crate) mod hanging {
        use super::*;
        use std::path::{Path, PathBuf};
        use std::time::Instant;

        /// A child that never answers the handshake and holds `path` open
        /// exclusively, so the file becoming openable proves it is gone.
        pub(crate) fn hanging_engine(path: &Path) -> EngineCommand {
            std::fs::write(path, b"held").expect("seed the held file");
            // A look of the test at this very moment makes the open fail, so it is tried again.
            let script = format!(
                "while (-not $f) {{ try {{ $f=[System.IO.File]::Open('{}','Open','Read','None') }} \
                 catch {{ Start-Sleep -Milliseconds 20 }} }}; Start-Sleep -Seconds 120",
                path.display()
            );
            EngineCommand::new("powershell.exe")
                .arg("-NoProfile")
                .arg("-NonInteractive")
                .arg("-Command")
                .arg(script)
        }

        pub(crate) fn openable(path: &Path) -> bool {
            std::fs::OpenOptions::new().read(true).open(path).is_ok()
        }

        /// Generous: starting a shell on a loaded machine is slow, and a slow
        /// start is not the property under test.
        pub(crate) async fn until_held(path: &Path) {
            for _ in 0..1200 {
                if !openable(path) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            panic!("the child never took the handle, so the test would prove nothing");
        }

        pub(crate) async fn released(path: &Path) -> bool {
            for _ in 0..120 {
                if openable(path) {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            false
        }

        /// Someone looks into the file at the very moment when the child takes it.
        #[tokio::test]
        async fn a_collision_does_not_cost_the_child_its_handle() {
            let dir = tempfile::tempdir().unwrap();
            let path = held_file(&dir);
            let command = hanging_engine(&path);
            let look = std::fs::File::open(&path).unwrap();
            let (engine, _inbound) = coda_client::Engine::spawn(command).expect("the child starts");
            tokio::time::sleep(Duration::from_secs(3)).await;
            drop(look);
            until_held(&path).await;
            let _ = engine.shutdown(Duration::ZERO).await;
            assert!(released(&path).await);
        }

        fn held_file(dir: &tempfile::TempDir) -> PathBuf {
            dir.path().join("held.txt")
        }

        #[tokio::test]
        async fn a_stop_cancels_a_hanging_engine_and_reaps_it() {
            let dir = tempfile::tempdir().unwrap();
            let path = held_file(&dir);
            let command = hanging_engine(&path);
            let (cancel, cancelled) = tokio::sync::oneshot::channel::<()>();
            let cancelled_at = std::sync::Mutex::new(None::<Instant>);
            let watcher = {
                let path = path.clone();
                tokio::spawn(async move {
                    until_held(&path).await;
                    Instant::now()
                })
            };
            let phases = std::sync::Mutex::new(Vec::new());
            let mut observer = recorder(&phases);
            let stop = async {
                let _ = cancelled.await;
                *cancelled_at.lock().unwrap() = Some(Instant::now());
                StopReason::Cancelled
            };
            let boot = boot_observed(command, &SessionIntent::New, "coda-test", &mut observer, stop);
            let canceller = async {
                watcher.await.unwrap();
                cancel.send(()).unwrap();
            };
            let (result, ()) = tokio::time::timeout(Duration::from_secs(60), async {
                tokio::join!(boot, canceller)
            })
            .await
            .expect("the boot must end once cancelled");
            let ended = Instant::now();
            assert!(
                matches!(result, Err(BootError::Stopped(StopReason::Cancelled))),
                "{:?}",
                result.err()
            );
            let at = cancelled_at.lock().unwrap().expect("the stop fired");
            assert!(ended - at < Duration::from_secs(5), "took {:?}", ended - at);
            assert!(released(&path).await, "the cancelled engine was left running");
            assert_eq!(*phases.lock().unwrap(), vec![PHASE_STARTING.to_string()]);
        }

        #[tokio::test]
        async fn a_timeout_stops_the_engine_and_reports_its_bound() {
            let dir = tempfile::tempdir().unwrap();
            let path = held_file(&dir);
            let command = hanging_engine(&path);
            let bound = Duration::from_millis(100);
            let stop = {
                let path = path.clone();
                async move {
                    until_held(&path).await;
                    tokio::time::sleep(bound).await;
                    StopReason::TimedOut(bound)
                }
            };
            let result = tokio::time::timeout(
                Duration::from_secs(60),
                boot_observed(command, &SessionIntent::New, "coda-test", &mut |_| {}, stop),
            )
            .await
            .expect("the boot must end at its bound");
            let error = result.err().expect("a hanging engine cannot boot");
            assert!(
                matches!(error, BootError::Stopped(StopReason::TimedOut(d)) if d == bound),
                "{error:?}"
            );
            assert!(error.to_string().contains("did not finish starting"), "{error}");
            assert!(released(&path).await, "the timed-out engine was left running");
        }

        #[tokio::test]
        async fn an_engine_that_exits_reports_an_error_and_leaves_no_process() {
            let command = EngineCommand::new("powershell.exe")
                .arg("-NoProfile")
                .arg("-NonInteractive")
                .arg("-Command")
                .arg("exit 3");
            let result = tokio::time::timeout(
                Duration::from_secs(10),
                boot_observed(
                    command,
                    &SessionIntent::New,
                    "coda-test",
                    &mut |_| {},
                    std::future::pending(),
                ),
            )
            .await
            .expect("an exited engine must not hang the boot");
            assert!(matches!(result, Err(BootError::Rpc(_))), "{:?}", result.err());
        }

        #[tokio::test]
        async fn engine_startup_progress_reaches_the_observer() {
            let script = "if ($env:CODA_STARTUP_PROGRESS -ne '1') { exit 9 }; \
                 [Console]::Error.WriteLine('@coda-progress {\"phase\":\"plugins\"}'); \
                 [Console]::Error.Flush(); Start-Sleep -Milliseconds 800; \
                 [Console]::Error.WriteLine('@coda-progress {\"phase\":\"mcp\",\"pending\":[\"slow\"],\"total\":1}'); \
                 [Console]::Error.Flush(); Start-Sleep -Milliseconds 800; exit 3";
            let command = EngineCommand::new("powershell.exe")
                .arg("-NoProfile")
                .arg("-NonInteractive")
                .arg("-Command")
                .arg(script);
            let statuses = std::sync::Mutex::new(Vec::<Status>::new());
            let mut observer = |status: Status| statuses.lock().unwrap().push(status);
            let result = tokio::time::timeout(
                Duration::from_secs(30),
                boot_observed(
                    command,
                    &SessionIntent::New,
                    "coda-test",
                    &mut observer,
                    std::future::pending(),
                ),
            )
            .await
            .expect("an exited engine must not hang the boot");
            assert!(matches!(result, Err(BootError::Rpc(_))), "{:?}", result.err());
            let seen: Vec<(String, Option<String>)> = statuses
                .lock()
                .unwrap()
                .iter()
                .map(|status| (status.phase.clone(), status.detail.clone()))
                .collect();
            assert_eq!(
                seen,
                vec![
                    (PHASE_STARTING.to_string(), None),
                    (PHASE_LOADING.to_string(), None),
                    (
                        PHASE_LOADING.to_string(),
                        Some("waiting for MCP server: slow (0 of 1 ready)".to_string())
                    ),
                ]
            );
        }
    }
}
