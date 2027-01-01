//! Remote control: the session in this terminal is also a chat in push-messenger.
//!
//! The terminal starts `push-agent-bridge attach` as a child and stands between it and the
//! engine. The contract is chapter 27 of push-messenger's `docs/agent-bridge.md`. The engine
//! knows only the tools of the bridge.

pub mod bridge;
pub mod history;
pub mod kept;
pub mod link;
pub mod requests;
pub mod settings;

pub use settings::RemoteSettings;
