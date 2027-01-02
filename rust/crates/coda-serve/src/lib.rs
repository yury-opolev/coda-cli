//! `coda-serve` — the Rust engine host.
//!
//! Exposes a `serve_stdio` entry point that speaks JSON-RPC 2.0 over
//! `Content-Length`-framed stdio, wire-compatible with the C# `coda serve`
//! engine.
//!
//! Module layout
//! - `dispatch`   — pure: routes `(method, params) -> Result<Value, RpcError>`
//! - `host`       — `ServeHost` implements `ServeBackend`
//! - `sink`       — `ServeSink` bridges `AgentSink` to outbound notifications
//! - `prompts`    — server-initiated `request/*` round-trips (fail-closed)
//! - `history`    — UI-safe projection of `coda_llm::Message` (Stage D)
//! - `config_api` — `config/describe` / `config/set` (Stage D)
//! - `mcp_list`   — read-only, secret-free `mcp/list` (Stage D)
//! - `talk`       — messages to the person's other sessions, and when they need no approval
//! - `turn_scope` — which API turn a unit of execution belongs to
//! - `transport`  — stdio read/write loop
//! - `session`    — per-session state
//! - `task_events`— `event/taskStarted` / throttled `event/taskOutput` /
//!   `event/taskCompleted` (non-blocking runtime, Phase 3)
//! - `aside`      — `session/askAside` side questions (Phase 3)
//! - `restart`    — the planned-restart file (`session/prepareRestart`)
//! - `presentation_persist` — writes the presentation timeline into the
//!   session transcript, off the observers' call paths

pub mod aside;
pub mod catalog;
pub mod bus;
mod attached;
pub mod capabilities;
pub mod config_api;
pub mod dispatch;
pub mod history;
pub mod host;
mod images;
mod mcp;
pub mod mcp_list;
pub mod output_budget;
pub mod plugins;
pub mod presentation_persist;
pub mod prompts;
pub mod recovery_executor;
pub mod restart;
mod rules;
pub mod session;
pub mod session_lease;
pub mod settings;
pub mod sink;
pub mod skills;
mod startup_progress;
pub mod state;
pub mod state_sink;
mod talk;
pub mod task_events;
pub mod transport;
pub mod turn_scope;
pub mod usage;

pub use dispatch::{dispatch, RpcError, ServeBackend};
pub use transport::serve_stdio;

#[cfg(test)]
coda_test_home::guard!();
