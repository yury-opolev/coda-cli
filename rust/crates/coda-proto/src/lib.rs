//! Wire protocol for the Coda `serve` engine.
//!
//! This crate is transport-agnostic and I/O free: it defines the framing codec,
//! the JSON-RPC 2.0 envelopes, and the Coda-specific method and event payloads.
//! Driving an actual engine process lives in `coda-client`.

pub mod config;
pub mod events;
pub mod framing;
pub mod goal_budget;
pub mod history;
pub mod jsonrpc;
pub mod mcp;
pub mod presentation;
pub mod messages;
pub mod plugins;
pub mod requests;
pub mod responses;
pub mod session_name;
#[cfg(feature = "schema")]
pub mod schema;
pub mod startup;
pub mod state;
pub mod state_events;

pub use events::{Event, ToolCallStatus};
pub use framing::{encode_frame, FrameDecoder, FramingError};
pub use goal_budget::{
    is_unlimited_token, parse_max_continuations, UNLIMITED_CONTINUATIONS, UNLIMITED_TOKENS,
};
pub use jsonrpc::{
    error_codes, Message, Notification, Request, RequestId, Response, ResponseError, Version,
};
pub use messages::{Correlation, PROTOCOL_VERSION};
pub use session_name::session_name;

#[cfg(test)]
coda_test_home::guard!();
