//! Spawns and supervises a `coda serve` engine process.
//!
//! The engine talks JSON-RPC on stdin/stdout, so stdout is reserved for the
//! protocol and stderr is drained separately into a bounded ring that we can
//! surface in diagnostics when the engine dies unexpectedly.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use coda_proto::startup::STARTUP_PROGRESS_PREFIX;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, watch};

use crate::error::ClientError;
use crate::transport::{connect, Connection, ConnectionTasks, Inbound};

/// Number of stderr lines retained for crash diagnostics.
const STDERR_RING_LINES: usize = 200;

/// How to launch the engine.
#[derive(Debug, Clone)]
pub struct EngineCommand {
    /// Executable to run. Defaults to `coda` resolved from `PATH`.
    pub program: OsString,
    /// Arguments. Defaults to `["serve"]`.
    pub args: Vec<OsString>,
    /// Working directory for the session.
    pub working_dir: Option<PathBuf>,
    /// Extra environment variables.
    pub env: Vec<(OsString, OsString)>,
    /// Environment variables to remove from the child's inherited environment.
    ///
    /// Adding a variable cannot express "make sure this inherited secret is
    /// gone" — an empty value is still a present, empty variable, which some
    /// readers treat differently from absence. Removal is required to isolate a
    /// child from inherited credentials (`ANTHROPIC_API_KEY`) and configuration
    /// (`CODA_SERVE_*`) so a test environment cannot leak into it.
    pub env_remove: Vec<OsString>,
}

impl Default for EngineCommand {
    fn default() -> Self {
        Self {
            program: OsString::from("coda"),
            args: vec![OsString::from("serve")],
            working_dir: None,
            env: Vec::new(),
            env_remove: Vec::new(),
        }
    }
}

impl EngineCommand {
    /// A command with no arguments preset. Use [`EngineCommand::default`] for
    /// the usual `coda serve` invocation.
    pub fn new(program: impl Into<OsString>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            working_dir: None,
            env: Vec::new(),
            env_remove: Vec::new(),
        }
    }

    pub fn arg(mut self, arg: impl Into<OsString>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn working_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.working_dir = Some(dir.into());
        self
    }

    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    /// Removes an inherited environment variable from the child.
    ///
    /// Use this to strip credentials and configuration the child must not see
    /// (e.g. `ANTHROPIC_API_KEY`, `CODA_SERVE_API_KEY`, other `CODA_SERVE_*`),
    /// which setting an empty value cannot guarantee.
    pub fn env_remove(mut self, key: impl Into<OsString>) -> Self {
        self.env_remove.push(key.into());
        self
    }
}

/// A running engine process and its protocol connection.
#[derive(Debug)]
pub struct Engine {
    child: Child,
    connection: Connection,
    tasks: ConnectionTasks,
    stderr: Arc<Mutex<VecDeque<String>>>,
    startup_progress: watch::Receiver<Option<String>>,
}

impl Engine {
    /// Launches the engine and wires up its protocol streams.
    pub fn spawn(
        command: EngineCommand,
    ) -> Result<(Self, mpsc::UnboundedReceiver<Inbound>), ClientError> {
        let program = command.program.to_string_lossy().into_owned();

        let mut builder = Command::new(&command.program);
        builder
            .args(&command.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // Deliberately *not* started without a console (CREATE_NO_WINDOW) on
        // Windows, unlike the shells the engine runs. The engine hosts the
        // Entra broker sign-in, whose interactive Windows (WAM) dialog is
        // parented to `GetConsoleWindow()`'s root owner — the user's terminal.
        // Without the console that returns no window and the dialog has no
        // owner. Isolation is enforced where it matters instead: every shell
        // the engine starts (`run_command`) gets a console of its own, which
        // also protects engines launched by other clients.

        if let Some(dir) = &command.working_dir {
            builder.current_dir(dir);
        }
        for (key, value) in &command.env {
            builder.env(key, value);
        }
        for key in &command.env_remove {
            builder.env_remove(key);
        }

        let mut child = builder
            .spawn()
            .map_err(|source| ClientError::Spawn { program, source })?;

        if let Some(ctx) = coda_diagnostics::current() {
            ctx.record(coda_diagnostics::Event::EngineStart { pid: child.id() });
        }

        let stdin = child.stdin.take().ok_or(ClientError::MissingStdio("stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or(ClientError::MissingStdio("stdout"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or(ClientError::MissingStdio("stderr"))?;

        let ring = Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_RING_LINES)));
        let (progress_tx, startup_progress) = watch::channel(None);
        tokio::spawn(drain_stderr(stderr, Arc::clone(&ring), progress_tx));

        let (connection, inbound, tasks) = connect(stdout, stdin);

        Ok((
            Self {
                child,
                connection,
                tasks,
                stderr: ring,
                startup_progress,
            },
            inbound,
        ))
    }

    /// A cloneable handle for sending requests and notifications.
    pub fn connection(&self) -> Connection {
        self.connection.clone()
    }

    /// The latest startup progress payload the engine wrote to stderr (the
    /// JSON after [`STARTUP_PROGRESS_PREFIX`]), when it was asked to via
    /// [`coda_proto::startup::STARTUP_PROGRESS_ENV`]. The sender closes when
    /// the engine's stderr does.
    pub fn startup_progress(&self) -> watch::Receiver<Option<String>> {
        self.startup_progress.clone()
    }

    /// The most recent engine stderr lines, oldest first.
    pub fn recent_stderr(&self) -> Vec<String> {
        self.stderr
            .lock()
            .expect("stderr ring poisoned")
            .iter()
            .cloned()
            .collect()
    }

    /// The engine's process, while it runs.
    pub fn process_id(&self) -> Option<u32> {
        self.child.id()
    }

    /// Returns the exit status if the engine has already terminated.
    pub fn try_exit_status(&mut self) -> Option<std::process::ExitStatus> {
        self.child.try_wait().ok().flatten()
    }

    /// Closes stdin and waits for a graceful exit, killing the process if it
    /// outlives the grace period.
    ///
    /// The connection is *closed*, not merely dropped. Dropping only ends the
    /// connection when the last clone goes, and the application keeps one:
    /// after a sign-out the writer therefore stayed alive on somebody else's
    /// sender, so a command issued afterwards was queued for a process that no
    /// longer exists and its caller waited for ever. Closing fails every
    /// outstanding request now, refuses new ones, and lets the writer drain
    /// what was already queued — the reply to a reverse request the engine is
    /// blocked on is still written — before it closes the engine's stdin,
    /// which is what a healthy engine exits on.
    pub async fn shutdown(self, grace: std::time::Duration) -> std::io::Result<()> {
        self.shutdown_until(tokio::time::Instant::now() + grace)
            .await
    }

    /// Shares one deadline across writer drain and process exit. Forced
    /// termination and reaping have at most one additional second, measured
    /// from that same deadline even when several owned engines are stopped.
    pub async fn shutdown_until(mut self, deadline: tokio::time::Instant) -> std::io::Result<()> {
        let started = std::time::Instant::now();
        let termination_deadline = deadline + std::time::Duration::from_secs(1);
        self.connection.close();
        let writer_result = match tokio::time::timeout_at(deadline, &mut self.tasks.writer).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(std::io::Error::other(format!(
                "engine writer failed: {error}"
            ))),
            Err(_) => {
                self.tasks.writer.abort();
                let _ = tokio::time::timeout_at(termination_deadline, &mut self.tasks.writer).await;
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "engine writer timed out",
                ))
            }
        };
        self.tasks.reader.abort();
        if let Some(ctx) = coda_diagnostics::current() {
            ctx.record(coda_diagnostics::Event::ShutdownPhase {
                phase: "engine_writer",
                duration_ms: started.elapsed().as_millis() as u64,
                outcome: if writer_result.is_ok() {
                    "completed"
                } else {
                    "failed"
                },
            });
        }

        let result = match tokio::time::timeout_at(deadline, self.child.wait()).await {
            Ok(Ok(status)) if status.success() => writer_result,
            Ok(Ok(status)) => Err(std::io::Error::other(format!(
                "engine exited with {status}"
            ))),
            Ok(Err(error)) => Err(error),
            Err(_) => {
                tracing::warn!("engine did not exit within the grace period; killing it");
                if let Some(ctx) = coda_diagnostics::current() {
                    ctx.record(coda_diagnostics::Event::ShutdownPhase {
                        phase: "engine_process",
                        duration_ms: started.elapsed().as_millis() as u64,
                        outcome: "forced",
                    });
                }
                match self.child.start_kill() {
                    Err(error) => Err(error),
                    Ok(()) => match tokio::time::timeout_at(termination_deadline, self.child.wait()).await {
                    Ok(Ok(_)) => Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "engine shutdown timed out; process was forcibly stopped",
                    )),
                    Ok(Err(error)) => Err(error),
                    Err(_) => Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "engine termination could not be confirmed within the shutdown allowance",
                    )),
                    },
                }
            }
        };

        if let Some(ctx) = coda_diagnostics::current() {
            // Exit code and correlation only — never the stderr ring, however
            // plausible its contents look; that stays a narrowly-scoped,
            // explicit crash-diagnostic feature, not routine logging.
            if let Ok(Some(status)) = self.child.try_wait() {
                ctx.record(coda_diagnostics::Event::EngineEnd {
                    exit_code: status.code(),
                });
            }
            ctx.record(coda_diagnostics::Event::ShutdownPhase {
                phase: "engine_exit_observed",
                duration_ms: started.elapsed().as_millis() as u64,
                outcome: if result.is_ok() {
                    "completed"
                } else {
                    "failed"
                },
            });
        }

        result
    }
}

async fn drain_stderr(
    stderr: tokio::process::ChildStderr,
    ring: Arc<Mutex<VecDeque<String>>>,
    progress: watch::Sender<Option<String>>,
) {
    // Raw bytes, decoded lossily: a line that is not UTF-8 must not end the
    // drain, or progress stops and a chatty child blocks on a full pipe.
    let mut reader = BufReader::new(stderr);
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        match reader.read_until(b'\n', &mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        while matches!(buffer.last(), Some(b'\n' | b'\r')) {
            buffer.pop();
        }
        let line = String::from_utf8_lossy(&buffer).into_owned();
        if let Some(payload) = line.strip_prefix(STARTUP_PROGRESS_PREFIX) {
            progress.send_replace(Some(payload.to_owned()));
            continue;
        }
        // Scrubbed: no raw stderr content in tracing — it can contain
        // anything the engine process wrote, including provider error text
        // or a credential-bearing URL. The ring buffer below still retains
        // the actual lines for on-demand crash diagnostics (an explicit,
        // narrowly-scoped feature, not routine logging).
        tracing::debug!(target: "coda::engine::stderr", bytes = line.len(), "engine stderr line received");
        let mut ring = ring.lock().expect("stderr ring poisoned");
        if ring.len() == STDERR_RING_LINES {
            ring.pop_front();
        }
        ring.push_back(line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_to_the_coda_serve_command() {
        let command = EngineCommand::default();
        assert_eq!(command.program, OsString::from("coda"));
        assert_eq!(command.args, vec![OsString::from("serve")]);
    }

    #[test]
    fn builder_appends_arguments_in_order() {
        let command = EngineCommand::new("coda.exe")
            .arg("serve")
            .args(["--api-key", "secret"]);
        assert_eq!(
            command.args,
            vec![
                OsString::from("serve"),
                OsString::from("--api-key"),
                OsString::from("secret")
            ]
        );
    }

    #[test]
    fn new_does_not_preset_arguments() {
        assert!(EngineCommand::new("coda.exe").args.is_empty());
    }

    #[tokio::test]
    async fn reports_a_spawn_failure_with_the_program_name() {
        let result = Engine::spawn(EngineCommand::new(
            "definitely-not-a-real-executable-xyz",
        ));
        match result {
            Err(ClientError::Spawn { program, .. }) => {
                assert_eq!(program, "definitely-not-a-real-executable-xyz");
            }
            other => panic!("expected a spawn error, got {other:?}"),
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn startup_progress_lines_reach_the_watch_and_stay_out_of_the_crash_ring() {
        let command = EngineCommand::new("powershell.exe")
            .arg("-NoProfile")
            .arg("-NonInteractive")
            .arg("-Command")
            .arg(
                "[Console]::Error.WriteLine('plain warning'); \
                 [Console]::Error.WriteLine('@coda-progress {\"phase\":\"plugins\"}'); \
                 [Console]::Error.Flush(); Start-Sleep -Seconds 30",
            );
        let (engine, _inbound) = Engine::spawn(command).expect("the child starts");
        let mut progress = engine.startup_progress();
        let payload = tokio::time::timeout(
            NO_HANG,
            progress.wait_for(|value| value.is_some()),
        )
        .await
        .expect("no progress line arrived")
        .expect("the progress sender closed early")
        .clone();
        assert_eq!(payload.as_deref(), Some(r#"{"phase":"plugins"}"#));

        let stderr = engine.recent_stderr();
        assert_eq!(stderr, vec!["plain warning".to_owned()]);
        let _ = engine.shutdown(std::time::Duration::from_millis(250)).await;
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_line_that_is_not_utf8_does_not_end_the_stderr_drain() {
        let command = EngineCommand::new("powershell.exe")
            .arg("-NoProfile")
            .arg("-NonInteractive")
            .arg("-Command")
            .arg(
                "$e = [Console]::OpenStandardError(); \
                 $e.Write([byte[]](0xff,0xfe,0x0a),0,3); $e.Flush(); \
                 [Console]::Error.WriteLine('@coda-progress {\"phase\":\"mcp\"}'); \
                 [Console]::Error.Flush(); Start-Sleep -Seconds 30",
            );
        let (engine, _inbound) = Engine::spawn(command).expect("the child starts");
        let mut progress = engine.startup_progress();
        let payload = tokio::time::timeout(
            NO_HANG,
            progress.wait_for(|value| value.is_some()),
        )
        .await
        .expect("no progress line arrived after the invalid bytes")
        .expect("the progress sender closed early")
        .clone();
        assert_eq!(payload.as_deref(), Some(r#"{"phase":"mcp"}"#));
        assert_eq!(engine.recent_stderr(), vec!["\u{fffd}\u{fffd}".to_owned()]);
        let _ = engine.shutdown(std::time::Duration::from_millis(250)).await;
    }

    // ── Stopping an engine other handles still hold ──────────────────────────

    /// The bound these tests await under. The failure they cover is a caller
    /// that waits for ever, so a hang has to be a failed assertion rather than
    /// a run that never ends.
    const NO_HANG: std::time::Duration = std::time::Duration::from_secs(10);

    /// A child that stays alive and never speaks the protocol — exactly what
    /// an engine looks like between "stop this" and "it is gone".
    fn idle_child() -> EngineCommand {
        if cfg!(windows) {
            EngineCommand::new("powershell.exe")
                .arg("-NoProfile")
                .arg("-NonInteractive")
                .arg("-Command")
                .arg("Start-Sleep -Seconds 30")
        } else {
            EngineCommand::new("sleep").arg("30")
        }
    }

    #[tokio::test]
    async fn shutdown_reports_a_nonzero_child_exit() {
        let command = if cfg!(windows) {
            EngineCommand::new("cmd.exe").args(["/c", "exit 7"])
        } else {
            EngineCommand::new("sh").args(["-c", "exit 7"])
        };
        let (engine, _) = Engine::spawn(command).expect("spawn");
        let result = engine.shutdown(std::time::Duration::from_secs(3)).await;
        assert!(
            result.is_err(),
            "a failed engine exit must not look successful"
        );
    }

    #[tokio::test]
    async fn writer_and_child_share_the_shutdown_budget() {
        let (mut engine, _) = Engine::spawn(idle_child()).expect("spawn");
        engine.tasks.writer.abort();
        engine.tasks.writer = tokio::spawn(std::future::pending());
        let writer = engine.tasks.writer.abort_handle();
        let started = std::time::Instant::now();
        let _ = engine.shutdown(std::time::Duration::from_millis(200)).await;
        assert!(
            started.elapsed() < std::time::Duration::from_millis(350),
            "writer and child were each granted a fresh grace period"
        );
        assert!(writer.is_finished(), "the blocked writer survived shutdown");
    }

    #[tokio::test]
    async fn a_request_made_after_a_shutdown_fails_rather_than_waiting_for_a_dead_engine() {
        // The hang this closes. A sign-out stops the engine but the
        // application keeps its own clone of the connection, so the writer
        // task survives on that clone's sender. A command issued afterwards
        // registered a waiter, the frame was written into a pipe whose reader
        // is a killed process, and nothing ever failed the waiter: the UI
        // awaited it inline and the terminal was lost.
        let (engine, _inbound) = Engine::spawn(idle_child()).expect("the child starts");
        let connection = engine.connection();
        let _ = engine.shutdown(std::time::Duration::from_millis(250)).await;

        let error = tokio::time::timeout(NO_HANG, connection.request("session/fork", None))
            .await
            .expect("a request made after a shutdown never returned")
            .expect_err("a stopped engine cannot answer");
        assert!(
            matches!(
                error,
                ClientError::ConnectionClosed | ClientError::Rpc(_) | ClientError::Io(_)
            ),
            "got {error:?}"
        );
        assert!(connection.is_closed(), "the stopped engine's connection still reports open");
    }

    #[tokio::test]
    async fn shutting_down_fails_the_requests_already_in_flight() {
        let (engine, _inbound) = Engine::spawn(idle_child()).expect("the child starts");
        let connection = engine.connection();
        let waiter = connection.send_request("session/getState", None).expect("send");

        let _ = engine.shutdown(std::time::Duration::from_millis(250)).await;

        let outcome = tokio::time::timeout(NO_HANG, waiter)
            .await
            .expect("an in-flight request outlived the engine that was to answer it")
            .expect("a stopped engine must fail its waiters, not drop them");
        assert!(outcome.is_err(), "a stopped engine answered a request");
    }

    #[tokio::test]
    async fn a_graceful_stop_answers_over_the_connection_before_the_child_goes_away() {
        // The other side of the fail-fast tests, and the one they must not
        // break. A stop is a *conversation*: the client asks the engine to
        // shut down over the live connection, the engine answers, and only
        // then is the process stopped — which it does by seeing its stdin
        // close, not by being killed. Closing the connection when that
        // request is sent would refuse it before it reached the wire; killing
        // instead of closing stdin would deny the child the chance to flush.
        // Both are visible here: the answer must come back, and the marker is
        // only written on a clean end-of-input.
        let dir = tempfile::tempdir().expect("temp dir");
        let marker = dir.path().join("stopped-after-answering.marker");
        let (engine, _inbound) =
            Engine::spawn(answering_child(&marker)).expect("the child starts");
        let connection = engine.connection();

        let answer = tokio::time::timeout(NO_HANG, connection.request("shutdown", None))
            .await
            .expect("the engine never answered the stop request")
            .expect("a live engine must answer over an open connection");
        assert_eq!(answer["ok"], true, "{answer}");

        let _ = engine.shutdown(std::time::Duration::from_secs(5)).await;

        assert!(
            marker.exists(),
            "the child was killed rather than allowed to finish on end-of-input"
        );
        assert!(connection.is_closed(), "the stopped engine's connection still reports open");
    }

    /// A child that answers the first framed request it is sent, then exits
    /// when its stdin closes — the minimum that makes "asked, answered, then
    /// stopped" observable against a real process.
    fn answering_child(marker: &std::path::Path) -> EngineCommand {
        // `Content-Length: N\r\n\r\n<body>`, the same framing the transport
        // writes: the reply is built for request id 1, which is the first id a
        // fresh connection mints.
        let marker = marker.display().to_string();
        if cfg!(windows) {
            EngineCommand::new("powershell.exe")
                .arg("-NoProfile")
                .arg("-NonInteractive")
                .arg("-Command")
                .arg(format!(
                    "$null = [Console]::In.ReadLine(); \
                     $body = '{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"ok\":true}}}}'; \
                     $out = [Console]::OpenStandardOutput(); \
                     $bytes = [Text.Encoding]::ASCII.GetBytes(\
                     \"Content-Length: $($body.Length)`r`n`r`n$body\"); \
                     $out.Write($bytes, 0, $bytes.Length); $out.Flush(); \
                     $null = [Console]::In.ReadToEnd(); \
                     New-Item -ItemType File -Force -Path '{marker}' | Out-Null"
                ))
        } else {
            EngineCommand::new("sh").arg("-c").arg(format!(
                "read _header; \
                 body='{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"ok\":true}}}}'; \
                 printf 'Content-Length: %s\\r\\n\\r\\n%s' \"${{#body}}\" \"$body\"; \
                 cat >/dev/null; touch '{marker}'"
            ))
        }
    }
}
