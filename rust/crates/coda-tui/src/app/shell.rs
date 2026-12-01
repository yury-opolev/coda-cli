//! The `!` shell escape: run a command yourself, without the model.
//!
//! `!git status` runs the command and puts its output in the transcript. It is
//! deliberately *your* command, not the agent's:
//!
//! - It runs immediately, with no model round-trip and no tokens spent.
//! - It runs on its own task, off the UI owner: you can keep typing, scrolling
//!   and watching a turn while it runs, and its output appears when it ends.
//!   One runs at a time; a second is kept in the composer. Leaving the session
//!   stops a command that is still running.
//! - It is not subject to the permission policy. Permission modes exist to
//!   govern what the *agent* may do on your behalf; asking you to approve a
//!   command you just typed yourself would be theatre, and training people to
//!   dismiss approval prompts is how real ones stop being read.
//! - Its output is shown to you, and is **not** silently added to the model's
//!   context. Quietly injecting command output would spend tokens you did not
//!   ask to spend and change the model's answers for reasons invisible in the
//!   transcript. The agent has its own `run_command` tool for when *it* needs
//!   to run something.
//!
//! The shell and its arguments deliberately match the agent's `run_command`
//! tool — PowerShell on Windows, `sh` elsewhere — so the same string behaves
//! the same way whichever of you runs it.

use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::transcript::NoticeLevel;

/// How long a `!` command may run before it is given up on.
///
/// Bounded because an interactive command that waits for input it will never
/// get would otherwise run forever. The front-end stays responsive while it
/// runs, but only one `!` command runs at a time, so a hung one would block
/// every later one until the session ended.
const TIMEOUT: Duration = Duration::from_secs(120);

/// Output beyond this is truncated, with a note saying so.
///
/// A command that prints a megabyte would otherwise push the whole
/// conversation off the screen.
const MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// Extracts the command from a `!`-prefixed submission.
///
/// `!!` escapes a literal leading bang, mirroring how `//` escapes a leading
/// slash for slash commands — otherwise a message that genuinely starts with
/// an exclamation could never be sent.
pub(super) fn parse(input: &str) -> Option<&str> {
    let rest = input.trim_start().strip_prefix('!')?;
    if rest.starts_with('!') {
        return None;
    }
    let command = rest.trim();
    if command.is_empty() {
        return None;
    }
    Some(command)
}

/// What running a command produced.
pub(super) struct Output {
    pub(super) text: String,
    pub(super) failed: bool,
}

/// Runs `command` in the platform shell and collects its output.
///
/// stdout and stderr are interleaved into one stream because that is how a
/// terminal shows them and how the reader expects to read them; keeping them
/// apart would reorder a command's own diagnostics away from the output they
/// describe.
pub(super) async fn run(command: &str, working_dir: &std::path::Path) -> Output {
    let mut builder = Command::new(shell_program());
    builder
        .args(shell_args(command))
        .current_dir(working_dir)
        // Inherited stdin is what makes an interactive command hang forever
        // holding the front-end open. Closed, so anything reading stdin sees
        // EOF and exits instead.
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // Not this terminal's console either: a nested program writing to the
    // console directly (a `Read-Host` prompt, `echo > CON`) would otherwise
    // paint over the screen behind the renderer's back. The shell gets a
    // hidden console of its own, as the agent's `run_command` does.
    #[cfg(windows)]
    builder.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    let mut child = match builder.spawn() {
        Ok(child) => child,
        Err(error) => {
            return Output { text: format!("Could not run the command: {error}"), failed: true };
        }
    };

    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();

    let collect = async {
        let mut out = String::new();
        if let Some(pipe) = stdout.as_mut() {
            let _ = pipe.read_to_string(&mut out).await;
        }
        if let Some(pipe) = stderr.as_mut() {
            let mut err = String::new();
            let _ = pipe.read_to_string(&mut err).await;
            if !err.trim().is_empty() {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str(&err);
            }
        }
        let status = child.wait().await;
        (out, status)
    };

    match tokio::time::timeout(TIMEOUT, collect).await {
        Ok((out, status)) => {
            let failed = !status.map(|s| s.success()).unwrap_or(false);
            let mut text = truncate(out);
            if text.trim().is_empty() {
                text = if failed {
                    "(no output)".to_owned()
                } else {
                    "(no output)".to_owned()
                };
            }
            Output { text, failed }
        }
        // `kill_on_drop` reaps the child when the future is dropped, so the
        // timeout does not leave the process running unattended.
        Err(_) => Output {
            text: format!("Timed out after {} seconds.", TIMEOUT.as_secs()),
            failed: true,
        },
    }
}

/// Caps output at [`MAX_OUTPUT_BYTES`], keeping the **end**.
///
/// The end is what a command's verdict lives in — the error, the summary, the
/// last line of a build — so a head-truncated log is usually the useless half.
fn truncate(text: String) -> String {
    if text.len() <= MAX_OUTPUT_BYTES {
        return text;
    }
    // Cut on a character boundary at or after the target, so a multi-byte
    // character is never split.
    let start = text.len() - MAX_OUTPUT_BYTES;
    let start = (start..text.len())
        .find(|i| text.is_char_boundary(*i))
        .unwrap_or(text.len());
    format!("[… earlier output truncated …]\n{}", &text[start..])
}

#[cfg(windows)]
fn shell_program() -> &'static str {
    "powershell.exe"
}

#[cfg(not(windows))]
fn shell_program() -> &'static str {
    "sh"
}

#[cfg(windows)]
fn shell_args(command: &str) -> Vec<String> {
    vec!["-NonInteractive".into(), "-NoProfile".into(), "-Command".into(), command.into()]
}

#[cfg(not(windows))]
fn shell_args(command: &str) -> Vec<String> {
    vec!["-c".into(), command.into()]
}

/// A finished `!` command, on its way back to the event loop.
pub(crate) struct ShellReply {
    command: String,
    output: Output,
}

/// Aborts the task it holds when dropped.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The running `!` command, if any, and the channel its result returns on.
///
/// Dropping this aborts the running command's task, and with it the child
/// process (`kill_on_drop`), so a command never outlives the session.
pub(crate) struct ShellJobs {
    tx: mpsc::UnboundedSender<ShellReply>,
    rx: Option<mpsc::UnboundedReceiver<ShellReply>>,
    running: Option<AbortOnDrop>,
}

impl Default for ShellJobs {
    fn default() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self { tx, rx: Some(rx), running: None }
    }
}

impl ShellJobs {
    /// The receiving end, for the event loop to select on. Taken once.
    pub(crate) fn take_replies(&mut self) -> mpsc::UnboundedReceiver<ShellReply> {
        self.rx.take().unwrap_or_else(|| mpsc::unbounded_channel().1)
    }

    pub(crate) fn is_running(&self) -> bool {
        self.running.is_some()
    }

    /// Starts `command` on its own task.
    fn start(&mut self, command: String, working_dir: std::path::PathBuf) {
        let tx = self.tx.clone();
        let task = tokio::spawn(async move {
            let output = run(&command, &working_dir).await;
            let _ = tx.send(ShellReply { command, output });
        });
        self.running = Some(AbortOnDrop(task));
    }

    /// Stops the running command, if any. Used on teardown: a `!` command
    /// still running is the user's, not the session's, so it is stopped
    /// rather than waited for.
    pub(crate) fn abort(&mut self) {
        self.running = None;
    }
}

impl super::App {
    /// Starts a `!` command without waiting for it: the event loop keeps
    /// reading input and drawing, and the result arrives as a [`ShellReply`].
    ///
    /// One at a time. A second command while one runs is put back in the
    /// composer rather than queued or dropped.
    pub(super) fn start_shell(&mut self, text: String, command: &str) {
        if self.shell_jobs.is_running() {
            self.composer.set_text(text);
            self.notice(
                "A ! command is still running, so this one was not started. Your draft is still here.",
                NoticeLevel::Warning,
            );
            return;
        }
        self.shell_jobs.start(command.to_owned(), self.paths.project_root.clone());
        self.hint(format!("Running: ! {command}"));
    }

    /// A `!` command finished: show what it printed.
    ///
    /// The echoed command line goes in first, so the output is never an
    /// orphaned block of text with nothing saying what produced it.
    pub(super) fn on_shell_reply(&mut self, reply: ShellReply) {
        self.shell_jobs.running = None;
        let body = reply.output.text.trim_end().to_owned();
        let body = if reply.output.failed { format!("{body}\n\n(command failed)") } else { body };
        self.output(format!("! {}\n{body}", reply.command));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bang_prefix_names_a_command() {
        assert_eq!(parse("!git status"), Some("git status"));
        assert_eq!(parse("  !ls -la"), Some("ls -la"));
        assert_eq!(parse("!  spaced  "), Some("spaced"));
    }

    #[test]
    fn a_doubled_bang_is_ordinary_text() {
        // Otherwise a message that genuinely starts with an exclamation could
        // never be sent to the model at all.
        assert_eq!(parse("!!not a command"), None);
    }

    #[test]
    fn a_bare_bang_is_not_a_command() {
        assert_eq!(parse("!"), None);
        assert_eq!(parse("!   "), None);
    }

    #[test]
    fn text_without_a_bang_is_left_alone() {
        assert_eq!(parse("git status"), None);
        assert_eq!(parse("what does ! mean"), None);
    }

    #[tokio::test]
    async fn a_command_reports_its_output() {
        let dir = std::env::current_dir().expect("cwd");
        let out = run("echo hello-from-shell", &dir).await;
        assert!(out.text.contains("hello-from-shell"), "{}", out.text);
        assert!(!out.failed);
    }

    #[tokio::test]
    async fn a_failing_command_is_reported_as_failed() {
        let dir = std::env::current_dir().expect("cwd");
        let out = run("exit 3", &dir).await;
        assert!(out.failed, "a non-zero exit must be reported: {}", out.text);
    }

    /// stderr must be shown. A command whose only output is a diagnostic is
    /// exactly the case where silence is worst.
    #[tokio::test]
    async fn stderr_is_shown_alongside_stdout() {
        let dir = std::env::current_dir().expect("cwd");
        let out = run("[Console]::Error.WriteLine('to-stderr')", &dir).await;
        assert!(out.text.contains("to-stderr"), "{}", out.text);
    }

    #[test]
    fn truncation_keeps_the_end_where_the_verdict_is() {
        let text = format!("{}TAIL-MARKER", "x".repeat(MAX_OUTPUT_BYTES * 2));
        let out = truncate(text);
        assert!(out.ends_with("TAIL-MARKER"), "the end must survive");
        assert!(out.starts_with("[… earlier output truncated …]"), "and say it was cut");
        assert!(out.len() < MAX_OUTPUT_BYTES + 100);
    }

    #[test]
    fn truncation_never_splits_a_character() {
        // A multi-byte character straddling the cut point must not be halved.
        let text = "é".repeat(MAX_OUTPUT_BYTES);
        let out = truncate(text);
        assert!(out.is_char_boundary(0));
        // Round-trips as valid UTF-8 by construction; the assertion is that
        // building it did not panic and the tail is intact.
        assert!(out.ends_with('é'));
    }

    fn sleeping_then(echo: &str) -> String {
        if cfg!(windows) {
            format!("Start-Sleep -Milliseconds 1500; echo {echo}")
        } else {
            format!("sleep 1.5; echo {echo}")
        }
    }

    async fn next_reply(replies: &mut tokio::sync::mpsc::UnboundedReceiver<ShellReply>) -> ShellReply {
        tokio::time::timeout(Duration::from_secs(30), replies.recv())
            .await
            .expect("the command reported back")
            .expect("the reply channel is open")
    }

    #[tokio::test]
    async fn a_bang_command_runs_without_holding_the_ui_owner() {
        use crate::app::serve::tests::{app_with, outputs};
        let mut harness = app_with(crate::local::AccessMode::TrustedLocal, |_, _| serde_json::json!({}));
        let app = &mut harness.app;
        let mut replies = app.shell_jobs.take_replies();
        let command = sleeping_then("done");
        app.composer.set_text(format!("!{command}"));

        tokio::time::timeout(Duration::from_millis(200), app.submit())
            .await
            .expect("submitting a ! command returns while it runs");
        app.composer.insert("still typing");
        assert_eq!(app.composer.text(), "still typing");
        assert!(outputs(app).is_empty(), "nothing is reported before the command ends");

        let reply = next_reply(&mut replies).await;
        app.on_shell_reply(reply);
        assert_eq!(outputs(app), [format!("! {command}\ndone")]);
        assert!(!app.shell_jobs.is_running());
    }

    #[tokio::test]
    async fn a_second_bang_command_waits_in_the_composer() {
        use crate::app::serve::tests::{app_with, warnings};
        let mut harness = app_with(crate::local::AccessMode::TrustedLocal, |_, _| serde_json::json!({}));
        let app = &mut harness.app;
        let _replies = app.shell_jobs.take_replies();
        app.composer.set_text(format!("!{}", sleeping_then("first")));
        app.submit().await;

        app.composer.set_text("!echo second");
        app.submit().await;

        assert_eq!(app.composer.text(), "!echo second", "the draft was kept");
        let warned = warnings(app);
        assert!(warned.iter().any(|w| w.contains("still running")), "{warned:?}");
    }

    #[tokio::test]
    async fn dropping_the_jobs_kills_a_running_command() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/shell-kill-test")
            .join(std::process::id().to_string());
        std::fs::create_dir_all(&dir).expect("test dir");
        let marker = dir.join("marker");
        let _ = std::fs::remove_file(&marker);
        let command = if cfg!(windows) {
            format!("Start-Sleep -Seconds 2; New-Item -ItemType File -Path '{}'", marker.display())
        } else {
            format!("sleep 2; touch '{}'", marker.display())
        };

        let mut jobs = ShellJobs::default();
        jobs.start(command, dir.clone());
        tokio::time::sleep(Duration::from_millis(200)).await;
        drop(jobs);
        tokio::time::sleep(Duration::from_secs(3)).await;

        let survived = marker.exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!survived, "the command outlived the jobs that owned it");
    }
}
