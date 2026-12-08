//! Opt-in engine startup progress, reported on stderr.
//!
//! `coda serve` does credential selection, plugin discovery and MCP server
//! connection before it reads its first protocol frame, so the protocol
//! itself cannot describe that phase. A client that sets
//! [`STARTUP_PROGRESS_ENV`] to `"1"` receives one stderr line per step, each
//! [`STARTUP_PROGRESS_PREFIX`] followed by a compact JSON
//! [`StartupProgress`]. This is a best-effort side channel, not a wire
//! method: stdout is unaffected and older engines emit nothing.

use serde::{Deserialize, Serialize};

/// Environment variable that enables startup progress lines (`"1"`).
pub const STARTUP_PROGRESS_ENV: &str = "CODA_STARTUP_PROGRESS";

/// Prefix of every startup progress line on stderr.
pub const STARTUP_PROGRESS_PREFIX: &str = "@coda-progress ";

/// One startup progress report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartupProgress {
    pub phase: StartupPhase,
    /// MCP servers whose connection attempt has not finished yet.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending: Vec<String>,
    /// Number of MCP servers being connected.
    #[serde(default)]
    pub total: u32,
}

/// The startup step the engine has entered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StartupPhase {
    Credentials,
    Plugins,
    Mcp,
    Ready,
}

impl StartupProgress {
    /// A report for `phase` with no MCP details.
    pub fn phase(phase: StartupPhase) -> Self {
        Self {
            phase,
            pending: Vec::new(),
            total: 0,
        }
    }

    /// The full stderr line (prefix and compact JSON, no newline).
    pub fn to_line(&self) -> String {
        let json = serde_json::to_string(self).expect("startup progress always serializes");
        format!("{STARTUP_PROGRESS_PREFIX}{json}")
    }

    /// Parses the JSON that follows [`STARTUP_PROGRESS_PREFIX`].
    pub fn parse_payload(payload: &str) -> Option<Self> {
        serde_json::from_str(payload.trim()).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_the_prefix_then_compact_camel_case_json() {
        let progress = StartupProgress {
            phase: StartupPhase::Mcp,
            pending: vec!["x".into()],
            total: 2,
        };
        assert_eq!(
            progress.to_line(),
            r#"@coda-progress {"phase":"mcp","pending":["x"],"total":2}"#
        );
        assert_eq!(
            StartupProgress::phase(StartupPhase::Ready).to_line(),
            r#"@coda-progress {"phase":"ready","total":0}"#
        );
    }

    #[test]
    fn a_payload_round_trips_and_tolerates_missing_fields() {
        let progress = StartupProgress {
            phase: StartupPhase::Mcp,
            pending: vec!["a".into(), "b".into()],
            total: 3,
        };
        let line = progress.to_line();
        let payload = line.strip_prefix(STARTUP_PROGRESS_PREFIX).expect("prefix");
        assert_eq!(StartupProgress::parse_payload(payload), Some(progress));
        assert_eq!(
            StartupProgress::parse_payload(r#"{"phase":"plugins"}"#),
            Some(StartupProgress::phase(StartupPhase::Plugins))
        );
    }

    #[test]
    fn garbage_and_unknown_phases_do_not_parse() {
        assert_eq!(StartupProgress::parse_payload("not json"), None);
        assert_eq!(StartupProgress::parse_payload(r#"{"phase":"warp"}"#), None);
    }
}
