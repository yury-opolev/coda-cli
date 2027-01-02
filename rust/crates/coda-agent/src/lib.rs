//! The Coda agent core.
//!
//! This crate is the porting target for the C# `Coda.Agent` library.  It is
//! built incrementally; this module exposes everything that has landed so far.
//!
//! ## Phase 2 — Agent loop, goals, events, and steering
//!
//! - **`tool`**: the `Tool` trait, `ToolResult`, `ToolOutcome`, `ToolRegistry`,
//!   `ToolNameFilter`, `ToolQuarantine`, and the path sandbox (`ToolContext`).
//! - **`permission`**: `PermissionMode`, `PermissionDecision`,
//!   `PermissionPrompt`, `PermissionPolicy::decide`, `PermissionModeState`,
//!   `PermissionRule`, `PermissionRuleStore`, and the full prompt chain
//!   (`DenyRulesPrompt`, `ModePermissionPrompt`, `AllowRulesPrompt`,
//!   `LiveBypassClassifierPermissionPrompt`, `ClassifierPermissionPrompt`),
//!   plus the `ToolActionClassifier` trait and its LLM-backed implementation.
//! - **`autonomy`**: `AutonomySupervisor`, `GoalBudget`, `GoalVerdict`, `GoalStatus`,
//!   `GoalOutcome`, `CompletionJudgePrompt`, `GoalRetryPolicy`, `ForkedAgent`,
//!   `AssumptionLedger`, `LedgerEntry`, `BlockerKind`, `Confidence`,
//!   `StuckDetector`, `StuckObservation`, `StuckPattern`, `PermissionResolver`,
//!   `RecoveryGuard`, `RecoveryExecutor`, `RecoveryKind`.
//! - **`steering`**: `SteeringInbox`, `SteeringEntry`.
//! - **`events`**: `AgentEvent`, `AgentSink`, `ProtoAdapter`, `NullSink`,
//!   `CollectingSink`, `ToolCallStatus`.
//! - **`agent`**: `AgentLoop`, `AgentLoopBuilder`, `AgentError`, and the
//!   compaction trigger's `OccupancyTracker` / `Projection`.
//!
//! ## Phase 3 — Built-in tools
//!
//! - **`todos`**: `TodoItem`, `TodoStatus`, `TodoStore`.
//! - **`tools`**: all built-in tools; `built_in_tools()` returns the full set,
//!   `built_in_file_tools()` returns the Phase-2 subset.
//!
//! ## Phase 5 — Subagents, hooks, compaction, output styles
//!
//! - **`subagents`**: `SubagentHost`, `SubagentDefinition`, `BuiltInAgents`,
//!   `SubagentFactory`, `SubagentRequest`.
//! - **`hooks`**: `HookRunner`, `UserHook`, `HookScope`, `HookEventPolicy`,
//!   `HookMatcher`, `HookContentHash`, `HookTrustStore`, `HookTrustGuard`,
//!   and the decision result types.
//! - **`compaction`**: `CompactionService`, `CompactionRequest`,
//!   `CompactionOutcome`, `CompactionReport`, `Summarizer`, `CheckpointSink`,
//!   `CompactionLimits`, `TokenEstimator`, `CompactionPolicy`,
//!   `CompactionTrigger`, `compaction_tail_start`;
//!   `compaction::tail` (exchange-based protected tail) and
//!   `compaction::render` (summariser input and checkpoint message).
//! - **`output_styles`**: `OutputStyle`, `BuiltInOutputStyles`.

pub mod agent;
pub mod autonomy;
pub mod compaction;
pub mod events;
pub mod hooks;
pub mod lsp;
pub mod message;
pub mod output_styles;
pub mod permission;
pub mod scheduling;
pub mod session;
pub mod steering;
pub mod subagents;
pub mod system_context;
pub mod tasks;
pub mod todos;
pub mod tool;
pub mod tools;

// Convenience re-exports — the most frequently used public surface.
pub use agent::{AgentError, AgentLoop, AgentLoopBuilder, DEFAULT_MAX_TOKENS};
pub use agent::occupancy::{
    OccupancyTracker, Projection, request_fingerprint, request_overhead_tokens,
};
pub use agent::output_budget::{
    clamp_to_context_window, resolve_max_output_tokens, ModelBudget, OutputBudgetSource,
    FALLBACK_MAX_OUTPUT_TOKENS, MIN_MAX_OUTPUT_TOKENS,
};
pub use compaction::{
    CheckpointMeta, CheckpointRef, CheckpointSink, CompactionLimits, CompactionOutcome,
    CompactionPolicy, CompactionReport, CompactionRequest, CompactionService, CompactionTrigger,
    CompactionTriggerKind, SummarizerError, Summarizer, SummaryRequest, SummaryResponse,
    TokenEstimator, WindowSource, compaction_tail_start,
};
pub use events::{AgentEvent, AgentSink, CollectingSink, NullSink, ToolCallStatus};
pub use autonomy::{
    AssumptionLedger, AutonomySupervisor, BlockerKind, CompletionJudgePrompt, Confidence,
    ForkedAgent, GoalBudget, GoalOutcome, GoalRetryPolicy, GoalStatus, GoalVerdict, LedgerEntry,
    LedgerError, LedgerSnapshot, PermissionResolver, ProxyAnswer, ProxyAnswerer, RecoveryExecutor,
    RecoveryGuard, RecoveryKind, StuckDetector, StuckObservation, StuckPattern, WorkItemRef,
};
pub use hooks::{
    HookContentHash, HookEventPolicy, HookMatcher, HookRunEntry, HookRunLog, HookRunner,
    HookScope, HookTrustGuard, HookTrustStore, InMemoryHookTrustStore, UserHook,
};
pub use message::{
    AskMainError, AskReceipt, AskStatus, MainMessage, MessageBus, MessageBusObserver,
    MessageSource, PublishError, PublishReceipt, SinceResult, UserMessage,
};
pub use output_styles::{BuiltInOutputStyles, DynOutputStyle, OutputStyle};
pub use permission::{
    PermissionDecision, PermissionMode, PermissionModeState, PermissionPrompt, PermissionRule,
    PermissionRuleStore,
};
pub use scheduling::{
    NullScheduleLifecycleSink, ScheduleClock, ScheduleLifecycleEvent, ScheduleLifecycleSink,
    ScheduleRuntimeSnapshot, ScheduleRuntimeState, ScheduleRuntimeStatus, ScheduleRuntimeView,
    ScheduleRuntime, ScheduledAgentRunner, ScheduledRun, SystemClock, TaskManagerRunner,
};
pub use session::{
    AuditToolCall, AuditTurn, BundleTurn, ImportError, SessionAuditStore, SessionBundle,
    SessionBundleService, SessionSummary, SessionTranscriptStore, StoredSession, StoredUsage,
    fork as fork_session, fork_to as fork_session_to, new_session_id, rewind as rewind_session, session_id_is_valid,
};
pub use steering::{SteeringEntry, SteeringInbox};
pub use subagents::{BuiltInAgents, SubagentDefinition, SubagentFactory, SubagentRequest, SubagentRegistry, PluginAgentLoader};
pub use todos::{TodoItem, TodoStatus, TodoStore};
pub use tool::{
    AnswerOutcome, NoAnswerReason, PlanApprover, ScheduleOrigin, Tool, ToolContext, ToolControl,
    ToolDescriptor, ToolNameFilter, ToolOutcome, ToolQuarantine, ToolRegistry, ToolResult,
        ToolSource, UserQuestion,
};
pub use tools::{built_in_file_tools, built_in_tools};

#[cfg(test)]
coda_test_home::guard!();
