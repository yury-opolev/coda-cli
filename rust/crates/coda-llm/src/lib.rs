//! Provider clients and the neutral chat model used by the Coda engine.
//!
//! The engine works in provider-neutral types; each client translates them to
//! and from its wire format. Protocol decoding is kept pure and separate from
//! transport so it can be tested without a network.

pub mod anthropic;
pub mod client;
pub mod context_tier;
pub mod copilot;
pub mod credential_source;
pub mod diagnostics;
pub mod error;
mod headers;
pub mod message;
pub mod reasoning;
pub mod retry;
pub mod sse;
pub mod thinking;
pub(crate) mod pump;

pub use client::{CompletedResponse, LlmClient, ResponseStream};
pub use context_tier::{ContextTier, ContextTiers};
pub use copilot::{CopilotClient, CopilotConfig};
pub use credential_source::CredentialSource;
pub use error::{FailureKind, LlmError};
pub use reasoning::{ReasoningCapability, resolve as resolve_reasoning, resolve_applied_level};
pub use retry::RetryPolicy;
pub use message::{
    ChatRequest, Content, Correlation, Effort, Message, MessageOrigin, MessageOriginKind, ModelInfo,
    Role, ToolDefinition, Usage,
};
pub use sse::{SseDecoder, SseEvent};
pub use thinking::{ThinkingMode, ThinkingPolicy, ThinkingSource, ThinkingSupport};

#[cfg(test)]
coda_test_home::guard!();
