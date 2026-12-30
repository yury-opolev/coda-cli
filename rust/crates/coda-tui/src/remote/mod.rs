//! Remote control: the session in this terminal is also a chat in push-messenger.
//!
//! The terminal starts `push-agent-bridge attach` as a child and stands between it and the
//! engine. The contract is chapter 27 of push-messenger's `docs/agent-bridge.md`. The engine
//! does not know about any of this.

pub mod bridge;
pub mod history;
pub mod link;
pub mod settings;
pub mod tools;

pub use settings::RemoteSettings;
