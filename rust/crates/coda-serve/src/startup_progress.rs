//! Opt-in startup progress on stderr (see [`coda_proto::startup`]).
//!
//! The engine reports which startup step it is in before it reads its first
//! protocol frame. Only step names and MCP server names (user configuration)
//! are ever written: no paths, no errors, no secrets.

use std::sync::Mutex;

use coda_proto::startup::{take_startup_progress_request, StartupPhase, StartupProgress};

type Sink = Box<dyn Fn(&str) + Send + Sync>;

/// Writes startup progress lines when enabled; a no-op otherwise.
pub(crate) struct StartupReporter {
    sink: Option<Sink>,
    mcp: Mutex<McpProgress>,
}

#[derive(Default)]
struct McpProgress {
    pending: Vec<String>,
    total: u32,
}

impl StartupReporter {
    /// Enabled when [`STARTUP_PROGRESS_ENV`](coda_proto::startup::STARTUP_PROGRESS_ENV) was `"1"` (see
    /// [`take_startup_progress_request`], which has already removed it from
    /// the environment when `coda serve` prepared its startup), writing to
    /// stderr.
    pub(crate) fn from_env() -> Self {
        if take_startup_progress_request() {
            Self::with_sink(Box::new(|line| {
                use std::io::Write;
                // Best-effort: a closed stderr must never fail startup. One
                // write per line, so it cannot interleave with other output.
                let mut stderr = std::io::stderr().lock();
                let _ = stderr.write_all(format!("{line}\n").as_bytes());
                let _ = stderr.flush();
            }))
        } else {
            Self::disabled()
        }
    }

    pub(crate) fn disabled() -> Self {
        Self { sink: None, mcp: Mutex::new(McpProgress::default()) }
    }

    pub(crate) fn with_sink(sink: Sink) -> Self {
        Self { sink: Some(sink), mcp: Mutex::new(McpProgress::default()) }
    }

    pub(crate) fn report(&self, progress: &StartupProgress) {
        if let Some(sink) = &self.sink {
            sink(&progress.to_line());
        }
    }

    pub(crate) fn phase(&self, phase: StartupPhase) {
        self.report(&StartupProgress::phase(phase));
    }

    /// Starts tracking MCP servers that are about to be connected.
    pub(crate) fn begin_mcp(&self, names: Vec<String>) {
        let mut mcp = self.mcp.lock().expect("startup progress lock poisoned");
        mcp.total = u32::try_from(names.len()).unwrap_or(u32::MAX);
        mcp.pending = names;
        self.report_mcp(&mcp);
    }

    /// Marks one MCP server's connection attempt as finished.
    pub(crate) fn mcp_done(&self, name: &str) {
        let mut mcp = self.mcp.lock().expect("startup progress lock poisoned");
        if let Some(index) = mcp.pending.iter().position(|pending| pending == name) {
            mcp.pending.remove(index);
            self.report_mcp(&mcp);
        }
    }

    fn report_mcp(&self, mcp: &McpProgress) {
        self.report(&StartupProgress {
            phase: StartupPhase::Mcp,
            pending: mcp.pending.clone(),
            total: mcp.total,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn capturing() -> (StartupReporter, Arc<Mutex<Vec<String>>>) {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink_lines = Arc::clone(&lines);
        let reporter = StartupReporter::with_sink(Box::new(move |line| {
            sink_lines.lock().unwrap().push(line.to_owned());
        }));
        (reporter, lines)
    }

    #[test]
    fn the_reporter_stays_enabled_after_the_request_left_the_environment() {
        // Environment mutation runs in a child process, never alongside
        // sibling tests that may read the process environment.
        const CHILD: &str = "CODA_SERVE_STARTUP_PROGRESS_TEST_CHILD";
        if std::env::var(CHILD).as_deref() != Ok("1") {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "startup_progress::tests::the_reporter_stays_enabled_after_the_request_left_the_environment",
                ])
                .env(CHILD, "1")
                .env(coda_proto::startup::STARTUP_PROGRESS_ENV, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        assert!(take_startup_progress_request());
        assert!(std::env::var_os(coda_proto::startup::STARTUP_PROGRESS_ENV).is_none());
        assert!(StartupReporter::from_env().sink.is_some());
    }

    #[test]
    fn mcp_progress_tracks_pending_servers_until_all_are_done() {
        let (reporter, lines) = capturing();
        reporter.phase(StartupPhase::Plugins);
        reporter.begin_mcp(vec!["a".into(), "b".into()]);
        reporter.mcp_done("b");
        reporter.mcp_done("unknown");
        reporter.mcp_done("a");
        reporter.phase(StartupPhase::Ready);
        assert_eq!(
            *lines.lock().unwrap(),
            [
                r#"@coda-progress {"phase":"plugins","total":0}"#,
                r#"@coda-progress {"phase":"mcp","pending":["a","b"],"total":2}"#,
                r#"@coda-progress {"phase":"mcp","pending":["a"],"total":2}"#,
                r#"@coda-progress {"phase":"mcp","total":2}"#,
                r#"@coda-progress {"phase":"ready","total":0}"#,
            ]
        );
    }
}
