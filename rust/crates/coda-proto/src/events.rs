//! Server-to-client `event/*` notifications.
//!
//! [`Event::parse`] turns a raw `(method, params)` pair into a typed value.
//! Unknown methods become [`Event::Unknown`] rather than an error: the engine
//! may add events, and a front-end that refuses to run against a newer engine
//! would be needlessly brittle.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::messages::Correlation;
use crate::responses::AgentMessageDeliveredItemDto;

/// Event method names.
pub mod event_method {
    pub const ASSISTANT_TEXT: &str = "event/assistantText";
    pub const ASSISTANT_TEXT_COMPLETE: &str = "event/assistantTextComplete";
    pub const THINKING: &str = "event/thinking";
    pub const THINKING_COMPLETE: &str = "event/thinkingComplete";
    pub const TOOL_CALL: &str = "event/toolCall";
    pub const TOOL_PROGRESS: &str = "event/toolProgress";
    pub const TOOL_RESULT: &str = "event/toolResult";
    pub const TURN_COMPLETE: &str = "event/turnComplete";
    pub const STOP: &str = "event/stop";
    pub const USAGE: &str = "event/usage";
    pub const ERROR: &str = "event/error";
    pub const LIMIT_REACHED: &str = "event/limitReached";
    /// One line for the person. It is no error, and the turn goes on.
    pub const NOTICE: &str = "event/notice";
    pub const STREAM_PROGRESS: &str = "event/streamProgress";
    pub const STEERING_DELIVERED: &str = "event/steeringDelivered";
    pub const TASK_COMPLETED: &str = "event/taskCompleted";
    /// A task (shell command, subagent, scheduled run, wrapped tool call)
    /// was registered and is running (non-blocking runtime, Phase 3).
    pub const TASK_STARTED: &str = "event/taskStarted";
    /// New, secret-redacted output of a running task. Throttled per task and
    /// bounded per frame; a frame says when output was skipped.
    pub const TASK_OUTPUT: &str = "event/taskOutput";
    /// A subagent paused at a safe point (`reason`: `requested`, `parent`
    /// or `restart`). It is not finished; its status is `suspended`.
    pub const TASK_SUSPENDED: &str = "event/taskSuspended";
    /// A suspended subagent continues running.
    pub const TASK_RESUMED: &str = "event/taskResumed";
    pub const SCHEDULE_LIFECYCLE: &str = "event/scheduleLifecycle";
    pub const PROMPT_REWRITTEN: &str = "event/promptRewritten";
    pub const RESPONSE_REWRITTEN: &str = "event/responseRewritten";
    pub const TOOL_INPUT_MODIFIED: &str = "event/toolInputModified";
    pub const TOOL_RESULT_MODIFIED: &str = "event/toolResultModified";
    pub const PERMISSION_DECIDED: &str = "event/permissionDecided";
    pub const PERMISSIONS_UPDATED: &str = "event/permissionsUpdated";
    pub const SUBAGENT_BLOCKED: &str = "event/subagentBlocked";
    pub const SUBAGENT_RESULT_MODIFIED: &str = "event/subagentResultModified";
    pub const COMPACTION_CANCELLED: &str = "event/compactionCancelled";
    pub const POST_COMPACT_CONTEXT_INJECTED: &str = "event/postCompactContextInjected";
    /// One compaction attempt finished (compacted, not compacted, failed or
    /// cancelled). Content-free: counts and closed labels only.
    pub const COMPACTION: &str = "event/compaction";
    /// The effective context window (and its source) changed for this
    /// session's model. Content-free.
    pub const CONTEXT_WINDOW: &str = "event/contextWindow";

    // ── New, gated behind `stateEvents` (§2.4 of the serve API implementation
    // plan). Not modelled as `Event` enum variants: they are synthesised
    // directly from `coda-serve`'s `EngineState`/`EventBus`, never routed
    // through the `AgentEvent` adapter, so no existing `Event::parse` /
    // `to_notification` match arm changes. An ordinary seq, never a fixed 0.
    //
    // Every constant below is wired and published today. Method names the
    // plan reserves but this stage does not emit (`event/engineHello`,
    // `event/steeringOutcome`, `event/turnStarted`, `event/modelRequest`,
    // `event/toolBatch`) are deliberately **not** declared here: a named
    // constant no publisher uses is a promise the engine does not keep.
    // `event/activity` already carries the phase machine (including turn
    // start), `event/steeringQueue` already carries the full queue state
    // after every outcome, and the rest arrive with Stage D.
    pub const ACTIVITY: &str = "event/activity";
    /// A turn reached its terminal outcome: the live view was cleared, the
    /// committed-history fence moved and any in-flight tool call was
    /// finalised — all in one transaction. Carries everything a state client
    /// needs to converge on those changes without re-snapshotting.
    pub const TURN_ENDED: &str = "event/turnEnded";
    /// `EngineLifecycle` changed (initialised, the engine became available
    /// again after a turn, shutdown began/completed).
    pub const LIFECYCLE: &str = "event/lifecycle";
    /// The running turn's `activeConfig` was resolved or replaced.
    pub const CONFIG_CHANGED: &str = "event/configChanged";
    pub const STEERING_QUEUE: &str = "event/steeringQueue";
    pub const SESSION_CHANGED: &str = "event/sessionChanged";
    pub const EVENTS_DROPPED: &str = "event/eventsDropped";
    /// A server-initiated request became outstanding (Stage D). Carries the
    /// new `PendingRequestDto` and the full pending list, so a client that
    /// missed one frame still converges.
    pub const REQUEST_PENDING: &str = "event/requestPending";
    /// A server-initiated request reached a terminal outcome — answered,
    /// denied, rejected, or explicitly not answered with a typed reason.
    pub const REQUEST_RESOLVED: &str = "event/requestResolved";
    /// A background context (scheduled run, subagent, or trusted main)
    /// published a passive user-facing notification via `notify_user`
    /// (Stage 2). Carries the message bus's own `cursor` — distinct from
    /// this constant's own `EventBus` seq, which is only the wire-delivery
    /// position. Never implies the user has seen the notification; recovery
    /// goes through `session/pendingMessages`, not event replay.
    pub const AGENT_MESSAGE: &str = "event/agentMessage";
    /// The single trusted main `AgentLoop` consumer drained one or more
    /// `ask_main` requests and their injected text was projected into the
    /// running turn's own live history in the SAME transaction as this
    /// announcement (Stage 3 chunk B, `coda_serve`'s
    /// `EngineState::main_messages_delivered`). Metadata only — see
    /// `Event::AgentMessageDelivered`. Reflected by history, unlike
    /// `AGENT_MESSAGE`'s passive Stage 2 notification.
    pub const AGENT_MESSAGE_DELIVERED: &str = "event/agentMessageDelivered";
    /// Session usage moved: one response was accounted for and the running
    /// session totals changed.
    ///
    /// Distinct from the ungated `event/usage`, which reports **one
    /// response** and nothing else. A client that only watched that frame had
    /// to keep its own running total, and any frame it replayed, missed or
    /// double-applied silently corrupted it. This carries the engine's own
    /// authoritative totals instead, so applying it is idempotent: a client
    /// assigns rather than accumulates, and a duplicate frame changes
    /// nothing. It also carries the active model's context window, which is
    /// the denominator a client needs to show how full the window is and
    /// which no other event reports.
    pub const USAGE_UPDATED: &str = "event/usageUpdated";
    /// A presentation record was accepted or changed (capability
    /// `presentationTimeline`). The params are the
    /// [`PresentationRecord`](crate::presentation::PresentationRecord)
    /// itself. Display-only: applying it never runs, schedules or delivers
    /// anything.
    pub const PRESENTATION_RECORD: &str = "event/presentationRecord";
}

#[cfg(feature = "schema")]
pub(crate) mod schema;

/// Status reported alongside a tool result.
///
/// Serialised by the C# host as `ToString()` on its enum, hence PascalCase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub enum ToolCallStatus {
    Pending,
    AwaitingApproval,
    Running,
    Succeeded,
    Failed,
    Cancelled,
    Skipped,
}

impl ToolCallStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            ToolCallStatus::Succeeded
                | ToolCallStatus::Failed
                | ToolCallStatus::Cancelled
                | ToolCallStatus::Skipped
        )
    }
}

/// A typed `event/*` notification.
#[derive(Debug, Clone)]
pub enum Event {
    /// A chunk of assistant text. The host coalesces bursts, so a single event
    /// may carry many characters; deltas must be concatenated in arrival order.
    AssistantText { delta: String },
    AssistantTextComplete,
    Thinking { delta: String },
    ThinkingComplete {
        elapsed_ms: i64,
        thinking_tokens: Option<i32>,
    },
    ToolCall {
        tool_name: String,
        /// A *string* containing JSON, not a JSON object.
        input_json: String,
        correlation: Correlation,
    },
    ToolProgress {
        tool_name: String,
        elapsed_ms: i64,
        correlation: Correlation,
    },
    ToolResult {
        tool_name: String,
        content: String,
        is_error: bool,
        status: Option<ToolCallStatus>,
        correlation: Correlation,
    },
    TurnComplete {
        stop_reason: Option<String>,
        interrupted: bool,
        root_turn_id: Option<String>,
        activity_id: Option<String>,
    },
    Stop { stop_reason: Option<String> },
    /// One response's token counts. `inputTokens` is **uncached** input;
    /// the cache categories ride alongside it — see
    /// [`crate::state::UsagePair`].
    Usage(crate::state::UsagePair),
    Error { message: String },
    LimitReached { kind: String, message: String },
    /// One line for the person. `kind` is `permissionRuleRefused`, `permissionRuleInvalid`,
    /// `sessionNotLocked`, `sessionLost` or `subagentsNotRestored`.
    Notice { kind: String, message: String },
    StreamProgress {
        /// `"first-token"`, `"progress"` or `"complete"`.
        phase: String,
        chunks: i64,
        chars: i64,
        elapsed_ms: i64,
    },
    SteeringDelivered { message_ids: Vec<String> },
    TaskCompleted {
        task_id: String,
        /// `"completed"`, `"failed"` or `"stopped"`.
        status: String,
        /// Short task label; absent for legacy tasks and older senders.
        title: Option<String>,
        description: String,
        report: Option<String>,
        /// The task id of the agent that started it; absent when the main
        /// agent did (or the sender predates this field).
        owner_task_id: Option<String>,
        /// `"shell"`, `"subagent"`, `"scheduled"` or `"tool"`, when known.
        kind: Option<String>,
        /// `"foreground"` when the agent that started it observed the end
        /// inline (its tool result already says how it ended), `"background"`
        /// when the completion is reported separately. Absent from older
        /// senders.
        mode: Option<String>,
    },
    /// A task started running (non-blocking runtime, Phase 3).
    TaskStarted {
        task_id: String,
        /// `"shell"`, `"subagent"`, `"scheduled"` or `"tool"`.
        kind: String,
        /// Short task label; absent for legacy tasks and older senders.
        title: Option<String>,
        description: String,
        /// The task id of the agent that started it; absent for the main agent.
        owner_task_id: Option<String>,
        /// `"foreground"` (an agent is waiting on it) or `"background"`.
        mode: String,
        /// `Some(true)` for a subagent re-created after a planned restart.
        resumed: Option<bool>,
    },
    /// A subagent paused at a safe point.
    TaskSuspended {
        task_id: String,
        owner_task_id: Option<String>,
        kind: String,
        /// `"requested"`, `"parent"` or `"restart"`.
        reason: String,
    },
    /// A suspended subagent continues.
    TaskResumed {
        task_id: String,
        owner_task_id: Option<String>,
        kind: String,
    },
    /// New output of a running task: secret-redacted, at most a few frames
    /// per second per task and a bounded number of characters per frame.
    /// `truncated` means output between the previous frame and this text was
    /// skipped (too much, or the client was not keeping up); the task log
    /// and `session/listTasks` still have the retained tail.
    TaskOutput {
        task_id: String,
        text: String,
        truncated: bool,
    },
    ScheduleLifecycle {
        definition_id: String,
        definition_name: Option<String>,
        task_id: Option<String>,
        /// `"started"`, `"completed"`, `"failed"` or `"stopped"`.
        state: String,
        timestamp: Option<String>,
        summary: Option<String>,
    },
    /// A background context (scheduled run, subagent, or trusted main)
    /// published a passive user-facing notification via `notify_user`
    /// (Stage 2). `cursor` is the message bus's own cursor — distinct from
    /// this notification's `EventBus` seq (carried separately in the
    /// envelope, not in this variant). `source` is one of `"scheduledTask"`
    /// | `"subagent"` | `"main"`. Receiving this only means the bus accepted
    /// the notification; it never means the user has seen it.
    AgentMessage {
        id: String,
        cursor: i64,
        label: String,
        text: String,
        context: Option<String>,
        source: String,
        /// The trusted task id this notification is scoped to (`None` for
        /// `source == "main"`).
        task_id: Option<String>,
        /// The scheduled definition id this notification originated from,
        /// set exactly when `source == "scheduledTask"`.
        schedule_definition_id: Option<String>,
    },
    /// The single trusted main `AgentLoop` consumer (see
    /// `crate::agent::AgentLoop` step 4c in `coda-agent`) drained one or
    /// more `ask_main` requests and their `MainMessage::injected_text()` was
    /// projected into `turn_id`'s running live history in the SAME
    /// transaction as this announcement (Stage 3 chunk B,
    /// `coda_serve::state::EngineState::main_messages_delivered`).
    ///
    /// Deliberately METADATA ONLY: never re-carries the injected text — a
    /// client recovers the authoritative entry via `session/getHistory`.
    /// Reflected by history, unlike [`Event::AgentMessage`]'s passive Stage 2
    /// notification (display-only): a client must treat this as
    /// history-affecting, not merely a UI notice.
    AgentMessageDelivered {
        turn_id: String,
        items: Vec<AgentMessageDeliveredItemDto>,
    },
    PromptRewritten {
        hook_command: String,
        original_prompt: String,
        modified_prompt: String,
    },
    ResponseRewritten {
        hook_command: String,
        original_response: String,
        display_content: String,
        modified_response: Option<String>,
    },
    ToolInputModified {
        hook_command: String,
        tool_name: String,
        original_input: String,
        modified_input: String,
    },
    ToolResultModified {
        hook_command: String,
        tool_name: String,
        original_result: String,
        modified_result: String,
    },
    PermissionDecided {
        hook_command: String,
        tool_name: String,
        /// `"allow"` or `"deny"`.
        decision: String,
    },
    PermissionsUpdated {
        hook_command: String,
        mode_applied: Option<String>,
        added_allow: Vec<String>,
        added_deny: Vec<String>,
    },
    SubagentBlocked {
        hook_command: String,
        task_id: String,
        reason: String,
    },
    /// The C# engine ran a hook that modified the result of a finished subagent.
    SubagentResultModified {
        hook_command: String,
        task_id: String,
        original_result: String,
        modified_result: String,
    },
    /// A hook cancelled a compaction pass.
    CompactionCancelled { hook_command: String, trigger: String },
    /// A hook injected extra context immediately after compaction.
    PostCompactContextInjected { additional_context: String },
    /// One compaction attempt finished; see [`CompactionInfo`].
    Compaction(CompactionInfo),
    /// The effective context window was resolved or changed; see
    /// [`ContextWindowInfo`].
    ContextWindow(ContextWindowInfo),
    /// A presentation record was accepted or changed; see
    /// [`event_method::PRESENTATION_RECORD`].
    PresentationRecord(Box<crate::presentation::PresentationRecord>),
    /// An event this build does not model. Kept so newer engines still work.
    Unknown { method: String, params: Option<Value> },
}

/// Helper: parse params, falling back to the type's default when absent.
fn parse<T: for<'de> Deserialize<'de> + Default>(params: Option<&Value>) -> T {
    match params {
        Some(value) => serde_json::from_value(value.clone()).unwrap_or_default(),
        None => T::default(),
    }
}

/// `event/compaction` payload: a content-free account of one compaction
/// attempt. Every field is a number or a closed label; no conversation text
/// ever travels here.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct CompactionInfo {
    /// `"auto"`, `"overflow"` or `"manual"`.
    pub trigger: String,
    /// `"compacted"`, `"not_compacted"`, `"failed"` or `"cancelled"`.
    pub outcome: String,
    /// Why the history was not compacted; absent when it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Fixed, content-free sentence suitable for display.
    pub message: String,
    /// Where the context window came from: `"live"`, `"catalog"`,
    /// `"setting"` or `"fallback"`.
    pub window_source: String,
    pub context_window: u64,
    /// Auto-compaction threshold, when one applied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threshold: Option<u64>,
    /// Projected request size when compaction was considered.
    pub estimated_tokens: u64,
    /// The measured (provider-reported) part of `estimatedTokens`, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_tokens: Option<u64>,
    pub messages_before: u32,
    pub messages_after: u32,
    pub tokens_before: u64,
    pub tokens_after: u64,
    /// Messages (and their estimated tokens) kept verbatim as the protected tail.
    pub tail_messages: u32,
    pub tail_tokens: u64,
    /// Output token allowance of the first summariser attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_allowance: Option<u32>,
    /// Output token allowance of the retry, when one was made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_allowance: Option<u32>,
    /// Summariser output tokens, summed over attempts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u32>,
    /// Normalised stop reason of the last summariser attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    pub attempts: u32,
    pub duration_ms: u64,
    pub abbreviated_tool_outputs: u32,
    pub omitted_tool_outputs: u32,
    pub omitted_messages: u32,
    pub previewed_tail_results: u32,
    /// File name (never a path) of the pre-compaction checkpoint, if saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<String>,
}

/// `event/contextWindow` payload: the effective context window for the
/// session's model. Content-free.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ContextWindowInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    pub model: String,
    /// The effective window used for inference, compaction and display.
    pub context_window: u64,
    /// `"live"`, `"catalog"`, `"setting"`, `"tier"` or `"fallback"`.
    pub source: String,
    /// Auto-compaction threshold resolved against this window.
    pub compaction_threshold: u64,
    /// The requested context tier (`"default"`/`"long_context"`); absent when
    /// unset. Older engines never send it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_tier: Option<String>,
    /// The tier the effective window belongs to, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_tier: Option<String>,
    /// Why the requested tier is not in effect (`single_window`,
    /// `tier_unavailable`, `capability_unknown`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier_note: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct DeltaPayload {
    #[serde(default)]
    delta: String,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct ThinkingCompletePayload {
    #[serde(default)]
    elapsed_ms: i64,
    #[serde(default)]
    thinking_tokens: Option<i32>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct ToolCallPayload {
    #[serde(default)]
    tool_name: String,
    #[serde(default)]
    input_json: String,
    #[serde(flatten)]
    correlation: Correlation,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct ToolProgressPayload {
    #[serde(default)]
    tool_name: String,
    #[serde(default)]
    elapsed_ms: i64,
    #[serde(flatten)]
    correlation: Correlation,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct ToolResultPayload {
    #[serde(default)]
    tool_name: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    is_error: bool,
    #[serde(default)]
    status: Option<ToolCallStatus>,
    #[serde(flatten)]
    correlation: Correlation,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct TurnCompletePayload {
    #[serde(default)]
    stop_reason: Option<String>,
    #[serde(default)]
    interrupted: bool,
    #[serde(default)]
    root_turn_id: Option<String>,
    #[serde(default)]
    activity_id: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct StopPayload {
    #[serde(default)]
    stop_reason: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct UsagePayload {
    /// Uncached input tokens.
    #[serde(default)]
    input_tokens: i64,
    #[serde(default)]
    output_tokens: i64,
    /// Absent from engines that predate cache reporting: the cache counts
    /// are then unknown, not zero.
    #[serde(default)]
    cache_read_tokens: Option<i64>,
    #[serde(default)]
    cache_write_tokens: Option<i64>,
    #[serde(default)]
    cache_write_5m_tokens: Option<i64>,
    #[serde(default)]
    cache_write_1h_tokens: Option<i64>,
    /// `inputTokens + cacheReadTokens + cacheWriteTokens`.
    #[serde(default)]
    total_input_tokens: Option<i64>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct MessagePayload {
    #[serde(default)]
    message: String,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct NoticePayload {
    #[serde(default)]
    kind: String,
    #[serde(default)]
    message: String,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct LimitReachedPayload {
    #[serde(default)]
    kind: String,
    #[serde(default)]
    message: String,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct StreamProgressPayload {
    #[serde(default)]
    phase: String,
    #[serde(default)]
    chunks: i64,
    #[serde(default)]
    chars: i64,
    #[serde(default)]
    elapsed_ms: i64,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct SteeringDeliveredPayload {
    #[serde(default)]
    message_ids: Vec<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct TaskCompletedPayload {
    #[serde(default)]
    task_id: String,
    #[serde(default)]
    status: String,
    /// Short task label; absent for legacy tasks and older senders.
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    description: String,
    #[serde(default)]
    report: Option<String>,
    /// The task id of the agent that started the task; absent for the main
    /// agent.
    #[serde(default)]
    owner_task_id: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    mode: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct TaskStartedPayload {
    #[serde(default)]
    task_id: String,
    #[serde(default)]
    kind: String,
    /// Short task label; absent for legacy tasks and older senders.
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    description: String,
    /// The task id of the agent that started the task; absent for the main
    /// agent.
    #[serde(default)]
    owner_task_id: Option<String>,
    #[serde(default)]
    mode: String,
    /// `true` for a subagent re-created after a planned restart.
    #[serde(default)]
    resumed: Option<bool>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct TaskSuspendedPayload {
    #[serde(default)]
    task_id: String,
    /// The task id of the agent that started the task; absent for the main
    /// agent.
    #[serde(default)]
    owner_task_id: Option<String>,
    #[serde(default)]
    kind: String,
    /// `"requested"`, `"parent"` or `"restart"`.
    #[serde(default)]
    reason: String,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct TaskResumedPayload {
    #[serde(default)]
    task_id: String,
    /// The task id of the agent that started the task; absent for the main
    /// agent.
    #[serde(default)]
    owner_task_id: Option<String>,
    #[serde(default)]
    kind: String,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct TaskOutputPayload {
    #[serde(default)]
    task_id: String,
    /// Secret-redacted output since the previous frame (bounded).
    #[serde(default)]
    text: String,
    /// Output before `text` was skipped.
    #[serde(default)]
    truncated: bool,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct AgentMessagePayload {
    #[serde(default)]
    id: String,
    #[serde(default)]
    cursor: i64,
    #[serde(default)]
    label: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    context: Option<String>,
    #[serde(default)]
    source: String,
    #[serde(default)]
    task_id: Option<String>,
    #[serde(default)]
    schedule_definition_id: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct AgentMessageDeliveredPayload {
    #[serde(default)]
    turn_id: String,
    #[serde(default)]
    items: Vec<AgentMessageDeliveredItemDto>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct ScheduleLifecyclePayload {
    #[serde(default)]
    definition_id: String,
    #[serde(default)]
    definition_name: Option<String>,
    #[serde(default)]
    task_id: Option<String>,
    #[serde(default)]
    state: String,
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(default)]
    summary: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct PromptRewrittenPayload {
    #[serde(default)]
    hook_command: String,
    #[serde(default)]
    original_prompt: String,
    #[serde(default)]
    modified_prompt: String,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct ResponseRewrittenPayload {
    #[serde(default)]
    hook_command: String,
    #[serde(default)]
    original_response: String,
    #[serde(default)]
    display_content: String,
    #[serde(default)]
    modified_response: Option<String>,
}

/// `event/toolInputModified` carries the input before and after the hook ran.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct ToolInputModifiedPayload {
    #[serde(default)]
    hook_command: String,
    #[serde(default)]
    tool_name: String,
    #[serde(default)]
    original_input: String,
    #[serde(default)]
    modified_input: String,
}

/// `event/toolResultModified` carries the result before and after the hook ran.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct ToolResultModifiedPayload {
    #[serde(default)]
    hook_command: String,
    #[serde(default)]
    tool_name: String,
    #[serde(default)]
    original_result: String,
    #[serde(default)]
    modified_result: String,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct CompactionCancelledPayload {
    #[serde(default)]
    hook_command: String,
    #[serde(default)]
    trigger: String,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct PostCompactContextInjectedPayload {
    #[serde(default)]
    additional_context: String,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct PermissionDecidedPayload {
    #[serde(default)]
    hook_command: String,
    #[serde(default)]
    tool_name: String,
    #[serde(default)]
    decision: String,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct PermissionsUpdatedPayload {
    #[serde(default)]
    hook_command: String,
    #[serde(default)]
    mode_applied: Option<String>,
    #[serde(default)]
    added_allow: Vec<String>,
    #[serde(default)]
    added_deny: Vec<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct SubagentBlockedPayload {
    #[serde(default)]
    hook_command: String,
    #[serde(default)]
    task_id: String,
    #[serde(default)]
    reason: String,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct SubagentResultModifiedPayload {
    #[serde(default)]
    hook_command: String,
    #[serde(default)]
    task_id: String,
    #[serde(default)]
    original_result: String,
    #[serde(default)]
    modified_result: String,
}

// ─────────────────────────────────────────────────────────────────────────────
// Envelope metadata + replay DTOs (§2.1, §2.2 of the serve API implementation
// plan). `seq`/`engineInstanceId` are injected into a notification's `params`
// object by `EventBus`, *after* `Event::to_notification()` (or, for the new
// gated methods, after direct DTO serialisation) produces it — they are
// transport-envelope metadata, not part of any typed `Event` payload.
// ─────────────────────────────────────────────────────────────────────────────

/// One stored/replayed notification, exactly as `session/getEvents` returns
/// it. `params` is the whole original payload (already carrying `seq` and
/// `engineInstanceId`, since the bus injects them before storing) — a
/// replayed frame is never truncated or re-summarised.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct EventEnvelope {
    pub seq: i64,
    pub engine_instance_id: String,
    pub method: String,
    pub params: Value,
}

/// Result of `session/getEvents`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct GetEventsResult {
    pub engine_instance_id: String,
    pub events: Vec<EventEnvelope>,
    pub next_cursor: i64,
    pub truncated: bool,
    pub oldest_available_cursor: i64,
}

impl Event {
    /// Converts a raw notification into a typed event.
    pub fn parse(method: &str, params: Option<&Value>) -> Event {
        use event_method as m;

        match method {
            m::ASSISTANT_TEXT => Event::AssistantText {
                delta: parse::<DeltaPayload>(params).delta,
            },
            m::ASSISTANT_TEXT_COMPLETE => Event::AssistantTextComplete,
            m::THINKING => Event::Thinking {
                delta: parse::<DeltaPayload>(params).delta,
            },
            m::THINKING_COMPLETE => {
                let p: ThinkingCompletePayload = parse(params);
                Event::ThinkingComplete {
                    elapsed_ms: p.elapsed_ms,
                    thinking_tokens: p.thinking_tokens,
                }
            }
            m::TOOL_CALL => {
                let p: ToolCallPayload = parse(params);
                Event::ToolCall {
                    tool_name: p.tool_name,
                    input_json: p.input_json,
                    correlation: p.correlation,
                }
            }
            m::TOOL_PROGRESS => {
                let p: ToolProgressPayload = parse(params);
                Event::ToolProgress {
                    tool_name: p.tool_name,
                    elapsed_ms: p.elapsed_ms,
                    correlation: p.correlation,
                }
            }
            m::TOOL_RESULT => {
                let p: ToolResultPayload = parse(params);
                Event::ToolResult {
                    tool_name: p.tool_name,
                    content: p.content,
                    is_error: p.is_error,
                    status: p.status,
                    correlation: p.correlation,
                }
            }
            m::TURN_COMPLETE => {
                let p: TurnCompletePayload = parse(params);
                Event::TurnComplete {
                    stop_reason: p.stop_reason,
                    interrupted: p.interrupted,
                    root_turn_id: p.root_turn_id,
                    activity_id: p.activity_id,
                }
            }
            m::STOP => Event::Stop {
                stop_reason: parse::<StopPayload>(params).stop_reason,
            },
            m::USAGE => {
                let p: UsagePayload = parse(params);
                Event::Usage(crate::state::UsagePair {
                    input_tokens: p.input_tokens,
                    output_tokens: p.output_tokens,
                    cache_read_tokens: p.cache_read_tokens,
                    cache_write_tokens: p.cache_write_tokens,
                    cache_write_5m_tokens: p.cache_write_5m_tokens,
                    cache_write_1h_tokens: p.cache_write_1h_tokens,
                    total_input_tokens: p.total_input_tokens,
                })
            }
            m::ERROR => Event::Error {
                message: parse::<MessagePayload>(params).message,
            },
            m::LIMIT_REACHED => {
                let p: LimitReachedPayload = parse(params);
                Event::LimitReached {
                    kind: p.kind,
                    message: p.message,
                }
            }
            m::NOTICE => {
                let p: NoticePayload = parse(params);
                Event::Notice { kind: p.kind, message: p.message }
            }
            m::STREAM_PROGRESS => {
                let p: StreamProgressPayload = parse(params);
                Event::StreamProgress {
                    phase: p.phase,
                    chunks: p.chunks,
                    chars: p.chars,
                    elapsed_ms: p.elapsed_ms,
                }
            }
            m::STEERING_DELIVERED => Event::SteeringDelivered {
                message_ids: parse::<SteeringDeliveredPayload>(params).message_ids,
            },
            m::TASK_COMPLETED => {
                let p: TaskCompletedPayload = parse(params);
                Event::TaskCompleted {
                    task_id: p.task_id,
                    status: p.status,
                    title: p.title,
                    description: p.description,
                    report: p.report,
                    owner_task_id: p.owner_task_id,
                    kind: p.kind,
                    mode: p.mode,
                }
            }
            m::TASK_STARTED => {
                let p: TaskStartedPayload = parse(params);
                Event::TaskStarted {
                    task_id: p.task_id,
                    kind: p.kind,
                    title: p.title,
                    description: p.description,
                    owner_task_id: p.owner_task_id,
                    mode: p.mode,
                    resumed: p.resumed,
                }
            }
            m::TASK_SUSPENDED => {
                let p: TaskSuspendedPayload = parse(params);
                Event::TaskSuspended {
                    task_id: p.task_id,
                    owner_task_id: p.owner_task_id,
                    kind: p.kind,
                    reason: p.reason,
                }
            }
            m::TASK_RESUMED => {
                let p: TaskResumedPayload = parse(params);
                Event::TaskResumed { task_id: p.task_id, owner_task_id: p.owner_task_id, kind: p.kind }
            }
            m::TASK_OUTPUT => {
                let p: TaskOutputPayload = parse(params);
                Event::TaskOutput { task_id: p.task_id, text: p.text, truncated: p.truncated }
            }
            m::SCHEDULE_LIFECYCLE => {
                let p: ScheduleLifecyclePayload = parse(params);
                Event::ScheduleLifecycle {
                    definition_id: p.definition_id,
                    definition_name: p.definition_name,
                    task_id: p.task_id,
                    state: p.state,
                    timestamp: p.timestamp,
                    summary: p.summary,
                }
            }
            m::AGENT_MESSAGE => {
                let p: AgentMessagePayload = parse(params);
                Event::AgentMessage {
                    id: p.id,
                    cursor: p.cursor,
                    label: p.label,
                    text: p.text,
                    context: p.context,
                    source: p.source,
                    task_id: p.task_id,
                    schedule_definition_id: p.schedule_definition_id,
                }
            }
            m::AGENT_MESSAGE_DELIVERED => {
                let p: AgentMessageDeliveredPayload = parse(params);
                Event::AgentMessageDelivered { turn_id: p.turn_id, items: p.items }
            }
            m::PROMPT_REWRITTEN => {
                let p: PromptRewrittenPayload = parse(params);
                Event::PromptRewritten {
                    hook_command: p.hook_command,
                    original_prompt: p.original_prompt,
                    modified_prompt: p.modified_prompt,
                }
            }
            m::RESPONSE_REWRITTEN => {
                let p: ResponseRewrittenPayload = parse(params);
                Event::ResponseRewritten {
                    hook_command: p.hook_command,
                    original_response: p.original_response,
                    display_content: p.display_content,
                    modified_response: p.modified_response,
                }
            }
            m::TOOL_INPUT_MODIFIED => {
                let p: ToolInputModifiedPayload = parse(params);
                Event::ToolInputModified {
                    hook_command: p.hook_command,
                    tool_name: p.tool_name,
                    original_input: p.original_input,
                    modified_input: p.modified_input,
                }
            }
            m::TOOL_RESULT_MODIFIED => {
                let p: ToolResultModifiedPayload = parse(params);
                Event::ToolResultModified {
                    hook_command: p.hook_command,
                    tool_name: p.tool_name,
                    original_result: p.original_result,
                    modified_result: p.modified_result,
                }
            }
            m::PERMISSION_DECIDED => {
                let p: PermissionDecidedPayload = parse(params);
                Event::PermissionDecided {
                    hook_command: p.hook_command,
                    tool_name: p.tool_name,
                    decision: p.decision,
                }
            }
            m::PERMISSIONS_UPDATED => {
                let p: PermissionsUpdatedPayload = parse(params);
                Event::PermissionsUpdated {
                    hook_command: p.hook_command,
                    mode_applied: p.mode_applied,
                    added_allow: p.added_allow,
                    added_deny: p.added_deny,
                }
            }
            m::SUBAGENT_BLOCKED => {
                let p: SubagentBlockedPayload = parse(params);
                Event::SubagentBlocked {
                    hook_command: p.hook_command,
                    task_id: p.task_id,
                    reason: p.reason,
                }
            }
            m::SUBAGENT_RESULT_MODIFIED => {
                let p: SubagentResultModifiedPayload = parse(params);
                Event::SubagentResultModified {
                    hook_command: p.hook_command,
                    task_id: p.task_id,
                    original_result: p.original_result,
                    modified_result: p.modified_result,
                }
            }
            m::COMPACTION_CANCELLED => {
                let p: CompactionCancelledPayload = parse(params);
                Event::CompactionCancelled {
                    hook_command: p.hook_command,
                    trigger: p.trigger,
                }
            }
            m::POST_COMPACT_CONTEXT_INJECTED => {
                let p: PostCompactContextInjectedPayload = parse(params);
                Event::PostCompactContextInjected {
                    additional_context: p.additional_context,
                }
            }
            m::COMPACTION => Event::Compaction(parse(params)),
            m::CONTEXT_WINDOW => Event::ContextWindow(parse(params)),
            m::PRESENTATION_RECORD => match params
                .cloned()
                .map(serde_json::from_value::<crate::presentation::PresentationRecord>)
            {
                Some(Ok(record)) => Event::PresentationRecord(Box::new(record)),
                // A malformed record is not guessed at: it stays visible as
                // an unknown event rather than becoming a default record.
                _ => Event::Unknown { method: method.to_string(), params: params.cloned() },
            },
            other => Event::Unknown {
                method: other.to_string(),
                params: params.cloned(),
            },
        }
    }

    /// Whether this event ends the active turn.
    pub fn ends_turn(&self) -> bool {
        matches!(self, Event::TurnComplete { .. })
    }

    /// Encodes this event as a `(method, params)` pair for a notification.
    ///
    /// This is the inverse of [`Event::parse`] and exists for the server half
    /// of the protocol.  The C# host omits null-valued properties rather than
    /// writing `null`, so optional fields are inserted only when `Some`; a
    /// round trip through [`Event::parse`] must therefore reproduce the
    /// original event, which is what the round-trip tests assert.
    ///
    /// Returns `None` for [`Event::Unknown`] with no captured method, which
    /// cannot be re-encoded.
    pub fn to_notification(&self) -> Option<(String, Value)> {
        use event_method as m;
        use serde_json::Map;

        // Inserts only when present, mirroring the C# null-omitting policy.
        fn put_opt(map: &mut Map<String, Value>, key: &str, value: &Option<String>) {
            if let Some(v) = value {
                map.insert(key.to_string(), Value::String(v.clone()));
            }
        }

        fn correlation_fields(map: &mut Map<String, Value>, c: &Correlation) {
            put_opt(map, "rootTurnId", &c.root_turn_id);
            put_opt(map, "activityId", &c.activity_id);
            put_opt(map, "callId", &c.call_id);
            put_opt(map, "sourceId", &c.source_id);
            put_opt(map, "batchId", &c.batch_id);
        }

        let (method, params): (&str, Value) = match self {
            Event::AssistantText { delta } => {
                (m::ASSISTANT_TEXT, serde_json::json!({ "delta": delta }))
            }
            Event::AssistantTextComplete => {
                (m::ASSISTANT_TEXT_COMPLETE, Value::Object(Map::new()))
            }
            Event::Thinking { delta } => (m::THINKING, serde_json::json!({ "delta": delta })),
            Event::ThinkingComplete { elapsed_ms, thinking_tokens } => {
                let mut map = Map::new();
                map.insert("elapsedMs".into(), (*elapsed_ms).into());
                if let Some(t) = thinking_tokens {
                    map.insert("thinkingTokens".into(), (*t).into());
                }
                (m::THINKING_COMPLETE, Value::Object(map))
            }
            Event::ToolCall { tool_name, input_json, correlation } => {
                let mut map = Map::new();
                map.insert("toolName".into(), tool_name.clone().into());
                map.insert("inputJson".into(), input_json.clone().into());
                correlation_fields(&mut map, correlation);
                (m::TOOL_CALL, Value::Object(map))
            }
            Event::ToolProgress { tool_name, elapsed_ms, correlation } => {
                let mut map = Map::new();
                map.insert("toolName".into(), tool_name.clone().into());
                map.insert("elapsedMs".into(), (*elapsed_ms).into());
                correlation_fields(&mut map, correlation);
                (m::TOOL_PROGRESS, Value::Object(map))
            }
            Event::ToolResult { tool_name, content, is_error, status, correlation } => {
                let mut map = Map::new();
                map.insert("toolName".into(), tool_name.clone().into());
                map.insert("content".into(), content.clone().into());
                map.insert("isError".into(), (*is_error).into());
                correlation_fields(&mut map, correlation);
                if let Some(s) = status {
                    map.insert("status".into(), format!("{s:?}").into());
                }
                (m::TOOL_RESULT, Value::Object(map))
            }
            Event::TurnComplete { stop_reason, interrupted, root_turn_id, activity_id } => {
                let mut map = Map::new();
                put_opt(&mut map, "stopReason", stop_reason);
                map.insert("interrupted".into(), (*interrupted).into());
                put_opt(&mut map, "rootTurnId", root_turn_id);
                put_opt(&mut map, "activityId", activity_id);
                (m::TURN_COMPLETE, Value::Object(map))
            }
            Event::Stop { stop_reason } => {
                let mut map = Map::new();
                put_opt(&mut map, "stopReason", stop_reason);
                (m::STOP, Value::Object(map))
            }
            Event::Usage(usage) => (
                m::USAGE,
                serde_json::to_value(usage).unwrap_or(Value::Null),
            ),
            Event::Error { message } => (m::ERROR, serde_json::json!({ "message": message })),
            Event::LimitReached { kind, message } => (
                m::LIMIT_REACHED,
                serde_json::json!({ "kind": kind, "message": message }),
            ),
            Event::Notice { kind, message } => (
                m::NOTICE,
                serde_json::json!({ "kind": kind, "message": message }),
            ),
            Event::StreamProgress { phase, chunks, chars, elapsed_ms } => (
                m::STREAM_PROGRESS,
                serde_json::json!({
                    "phase": phase, "chunks": chunks, "chars": chars, "elapsedMs": elapsed_ms
                }),
            ),
            Event::SteeringDelivered { message_ids } => (
                m::STEERING_DELIVERED,
                serde_json::json!({ "messageIds": message_ids }),
            ),
            Event::TaskCompleted {
                task_id,
                status,
                title,
                description,
                report,
                owner_task_id,
                kind,
                mode,
            } => {
                let mut map = Map::new();
                map.insert("taskId".into(), task_id.clone().into());
                map.insert("status".into(), status.clone().into());
                put_opt(&mut map, "title", title);
                map.insert("description".into(), description.clone().into());
                put_opt(&mut map, "report", report);
                put_opt(&mut map, "ownerTaskId", owner_task_id);
                put_opt(&mut map, "kind", kind);
                put_opt(&mut map, "mode", mode);
                (m::TASK_COMPLETED, Value::Object(map))
            }
            Event::TaskStarted { task_id, kind, title, description, owner_task_id, mode, resumed } => {
                let mut map = Map::new();
                map.insert("taskId".into(), task_id.clone().into());
                map.insert("kind".into(), kind.clone().into());
                put_opt(&mut map, "title", title);
                map.insert("description".into(), description.clone().into());
                put_opt(&mut map, "ownerTaskId", owner_task_id);
                map.insert("mode".into(), mode.clone().into());
                if let Some(resumed) = resumed {
                    map.insert("resumed".into(), (*resumed).into());
                }
                (m::TASK_STARTED, Value::Object(map))
            }
            Event::TaskSuspended { task_id, owner_task_id, kind, reason } => {
                let mut map = Map::new();
                map.insert("taskId".into(), task_id.clone().into());
                put_opt(&mut map, "ownerTaskId", owner_task_id);
                map.insert("kind".into(), kind.clone().into());
                map.insert("reason".into(), reason.clone().into());
                (m::TASK_SUSPENDED, Value::Object(map))
            }
            Event::TaskResumed { task_id, owner_task_id, kind } => {
                let mut map = Map::new();
                map.insert("taskId".into(), task_id.clone().into());
                put_opt(&mut map, "ownerTaskId", owner_task_id);
                map.insert("kind".into(), kind.clone().into());
                (m::TASK_RESUMED, Value::Object(map))
            }
            Event::TaskOutput { task_id, text, truncated } => (
                m::TASK_OUTPUT,
                serde_json::json!({ "taskId": task_id, "text": text, "truncated": truncated }),
            ),
            Event::ScheduleLifecycle {
                definition_id,
                definition_name,
                task_id,
                state,
                timestamp,
                summary,
            } => {
                let mut map = Map::new();
                map.insert("definitionId".into(), definition_id.clone().into());
                put_opt(&mut map, "definitionName", definition_name);
                put_opt(&mut map, "taskId", task_id);
                map.insert("state".into(), state.clone().into());
                put_opt(&mut map, "timestamp", timestamp);
                put_opt(&mut map, "summary", summary);
                (m::SCHEDULE_LIFECYCLE, Value::Object(map))
            }
            Event::AgentMessage { id, cursor, label, text, context, source, task_id, schedule_definition_id } => {
                let mut map = Map::new();
                map.insert("id".into(), id.clone().into());
                map.insert("cursor".into(), (*cursor).into());
                map.insert("label".into(), label.clone().into());
                map.insert("text".into(), text.clone().into());
                put_opt(&mut map, "context", context);
                map.insert("source".into(), source.clone().into());
                put_opt(&mut map, "taskId", task_id);
                put_opt(&mut map, "scheduleDefinitionId", schedule_definition_id);
                (m::AGENT_MESSAGE, Value::Object(map))
            }
            Event::AgentMessageDelivered { turn_id, items } => (
                m::AGENT_MESSAGE_DELIVERED,
                serde_json::json!({ "turnId": turn_id, "items": items }),
            ),
            Event::PromptRewritten { hook_command, original_prompt, modified_prompt } => (
                m::PROMPT_REWRITTEN,
                serde_json::json!({
                    "hookCommand": hook_command,
                    "originalPrompt": original_prompt,
                    "modifiedPrompt": modified_prompt
                }),
            ),
            Event::ResponseRewritten {
                hook_command,
                original_response,
                display_content,
                modified_response,
            } => {
                let mut map = Map::new();
                map.insert("hookCommand".into(), hook_command.clone().into());
                map.insert("originalResponse".into(), original_response.clone().into());
                map.insert("displayContent".into(), display_content.clone().into());
                put_opt(&mut map, "modifiedResponse", modified_response);
                (m::RESPONSE_REWRITTEN, Value::Object(map))
            }
            Event::ToolInputModified { hook_command, tool_name, original_input, modified_input } => (
                m::TOOL_INPUT_MODIFIED,
                serde_json::json!({
                    "hookCommand": hook_command,
                    "toolName": tool_name,
                    "originalInput": original_input,
                    "modifiedInput": modified_input
                }),
            ),
            Event::ToolResultModified {
                hook_command,
                tool_name,
                original_result,
                modified_result,
            } => (
                m::TOOL_RESULT_MODIFIED,
                serde_json::json!({
                    "hookCommand": hook_command,
                    "toolName": tool_name,
                    "originalResult": original_result,
                    "modifiedResult": modified_result
                }),
            ),
            Event::PermissionDecided { hook_command, tool_name, decision } => (
                m::PERMISSION_DECIDED,
                serde_json::json!({
                    "hookCommand": hook_command, "toolName": tool_name, "decision": decision
                }),
            ),
            Event::PermissionsUpdated { hook_command, mode_applied, added_allow, added_deny } => {
                let mut map = Map::new();
                map.insert("hookCommand".into(), hook_command.clone().into());
                put_opt(&mut map, "modeApplied", mode_applied);
                map.insert("addedAllow".into(), added_allow.clone().into());
                map.insert("addedDeny".into(), added_deny.clone().into());
                (m::PERMISSIONS_UPDATED, Value::Object(map))
            }
            Event::SubagentBlocked { hook_command, task_id, reason } => (
                m::SUBAGENT_BLOCKED,
                serde_json::json!({
                    "hookCommand": hook_command, "taskId": task_id, "reason": reason
                }),
            ),
            Event::SubagentResultModified {
                hook_command,
                task_id,
                original_result,
                modified_result,
            } => (
                m::SUBAGENT_RESULT_MODIFIED,
                serde_json::json!({
                    "hookCommand": hook_command,
                    "taskId": task_id,
                    "originalResult": original_result,
                    "modifiedResult": modified_result
                }),
            ),
            Event::CompactionCancelled { hook_command, trigger } => (
                m::COMPACTION_CANCELLED,
                serde_json::json!({ "hookCommand": hook_command, "trigger": trigger }),
            ),
            Event::PostCompactContextInjected { additional_context } => (
                m::POST_COMPACT_CONTEXT_INJECTED,
                serde_json::json!({ "additionalContext": additional_context }),
            ),
            Event::Compaction(info) => (
                m::COMPACTION,
                serde_json::to_value(info).unwrap_or(Value::Null),
            ),
            Event::ContextWindow(info) => (
                m::CONTEXT_WINDOW,
                serde_json::to_value(info).unwrap_or(Value::Null),
            ),
            Event::PresentationRecord(record) => (
                m::PRESENTATION_RECORD,
                serde_json::to_value(record).unwrap_or(Value::Null),
            ),
            Event::Unknown { method, params } => {
                return Some((
                    method.clone(),
                    params.clone().unwrap_or(Value::Object(Map::new())),
                ));
            }
        };

        Some((method.to_string(), params))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Encoding an event and parsing it back must reproduce it exactly.
    ///
    /// This is the parity net for the server half: every field the C# host
    /// puts on the wire has to survive the round trip, so a field dropped
    /// from either direction fails here rather than silently degrading a
    /// client that expects it.
    mod round_trip {
        use super::*;

        fn assert_round_trips(event: Event) {
            let (method, params) = event
                .to_notification()
                .unwrap_or_else(|| panic!("{event:?} did not encode"));
            let parsed = Event::parse(&method, Some(&params));
            assert_eq!(
                format!("{event:?}"),
                format!("{parsed:?}"),
                "round trip changed the event via {method}"
            );
        }

        fn correlation() -> Correlation {
            Correlation {
                root_turn_id: Some("root".into()),
                activity_id: Some("act".into()),
                call_id: Some("call".into()),
                source_id: Some("src".into()),
                batch_id: Some("act".into()),
            }
        }

        #[test]
        fn every_hook_event_keeps_its_before_and_after_payloads() {
            assert_round_trips(Event::ResponseRewritten {
                hook_command: "cmd".into(),
                original_response: "before".into(),
                display_content: "shown".into(),
                modified_response: Some("after".into()),
            });
            assert_round_trips(Event::ToolInputModified {
                hook_command: "cmd".into(),
                tool_name: "read".into(),
                original_input: "before".into(),
                modified_input: "after".into(),
            });
            assert_round_trips(Event::ToolResultModified {
                hook_command: "cmd".into(),
                tool_name: "read".into(),
                original_result: "before".into(),
                modified_result: "after".into(),
            });
        }

        #[test]
        fn compaction_events_round_trip() {
            assert_round_trips(Event::CompactionCancelled {
                hook_command: "cmd".into(),
                trigger: "auto".into(),
            });
            assert_round_trips(Event::PostCompactContextInjected {
                additional_context: "extra".into(),
            });
            assert_round_trips(Event::Compaction(CompactionInfo {
                trigger: "auto".into(),
                outcome: "failed".into(),
                reason: Some("summary_truncated".into()),
                message: "Compaction failed.".into(),
                window_source: "live".into(),
                context_window: 1_000_000,
                threshold: Some(800_000),
                estimated_tokens: 810_000,
                measured_tokens: Some(805_000),
                messages_before: 312,
                messages_after: 312,
                tokens_before: 810_000,
                tokens_after: 810_000,
                tail_messages: 12,
                tail_tokens: 20_000,
                summary_allowance: Some(8_000),
                retry_allowance: Some(16_000),
                output_tokens: Some(24_000),
                stop_reason: Some("max_tokens".into()),
                attempts: 2,
                duration_ms: 4_200,
                abbreviated_tool_outputs: 3,
                omitted_tool_outputs: 1,
                omitted_messages: 0,
                previewed_tail_results: 2,
                checkpoint: Some("20261113T120000000Z.json".into()),
            }));
            assert_round_trips(Event::ContextWindow(ContextWindowInfo {
                provider_id: Some("anthropic".into()),
                model: "claude".into(),
                context_window: 200_000,
                source: "fallback".into(),
                compaction_threshold: 160_000,
                ..Default::default()
            }));
        }

        #[test]
        fn compaction_payloads_with_only_required_fields_parse() {
            let event = Event::parse(
                event_method::COMPACTION,
                Some(&serde_json::json!({
                    "trigger": "manual", "outcome": "not_compacted",
                    "message": "Nothing to compact.", "windowSource": "catalog",
                    "contextWindow": 200000, "estimatedTokens": 10,
                    "messagesBefore": 4, "messagesAfter": 4, "tokensBefore": 10,
                    "tokensAfter": 10, "tailMessages": 4, "tailTokens": 10,
                    "attempts": 0, "durationMs": 1, "abbreviatedToolOutputs": 0,
                    "omittedToolOutputs": 0, "omittedMessages": 0, "previewedTailResults": 0
                })),
            );
            let Event::Compaction(info) = event else { panic!("not compaction: {event:?}") };
            assert_eq!(info.trigger, "manual");
            assert_eq!(info.context_window, 200_000);
            assert_eq!(info.reason, None);
            assert_eq!(info.checkpoint, None);

            let event = Event::parse(
                event_method::CONTEXT_WINDOW,
                Some(&serde_json::json!({
                    "model": "m", "contextWindow": 200000, "source": "fallback",
                    "compactionThreshold": 160000
                })),
            );
            let Event::ContextWindow(info) = event else { panic!("not contextWindow: {event:?}") };
            assert_eq!(info.provider_id, None);
            assert_eq!(info.source, "fallback");
            assert_eq!(info.compaction_threshold, 160_000);
        }

        #[test]
        fn compaction_payload_omits_absent_optionals() {
            let (_, params) =
                Event::Compaction(CompactionInfo::default()).to_notification().expect("encodes");
            for key in ["reason", "threshold", "measuredTokens", "stopReason", "checkpoint"] {
                assert!(params.get(key).is_none(), "{key} must be omitted, got {params}");
            }
        }

        #[test]
        fn core_stream_events_round_trip() {
            assert_round_trips(Event::AssistantText { delta: "hi".into() });
            assert_round_trips(Event::AssistantTextComplete);
            assert_round_trips(Event::Thinking { delta: "hmm".into() });
            assert_round_trips(Event::ThinkingComplete {
                elapsed_ms: 12,
                thinking_tokens: Some(34),
            });
            assert_round_trips(Event::ThinkingComplete {
                elapsed_ms: 12,
                thinking_tokens: None,
            });
            assert_round_trips(Event::Usage(crate::state::UsagePair {
                input_tokens: 1,
                output_tokens: 2,
                ..Default::default()
            }));
            assert_round_trips(Event::Error { message: "boom".into() });
            assert_round_trips(Event::LimitReached {
                kind: "context".into(),
                message: "full".into(),
            });
            assert_round_trips(Event::Notice { kind: "permissionRuleRefused".into(), message: "no".into() });
            assert_round_trips(Event::StreamProgress {
                phase: "progress".into(),
                chunks: 3,
                chars: 40,
                elapsed_ms: 7,
            });
        }

        #[test]
        fn tool_events_round_trip_with_correlation() {
            assert_round_trips(Event::ToolCall {
                tool_name: "read".into(),
                input_json: "{}".into(),
                correlation: correlation(),
            });
            assert_round_trips(Event::ToolProgress {
                tool_name: "read".into(),
                elapsed_ms: 5,
                correlation: correlation(),
            });
            for status in [
                ToolCallStatus::Pending,
                ToolCallStatus::AwaitingApproval,
                ToolCallStatus::Running,
                ToolCallStatus::Succeeded,
                ToolCallStatus::Failed,
                ToolCallStatus::Cancelled,
                ToolCallStatus::Skipped,
            ] {
                assert_round_trips(Event::ToolResult {
                    tool_name: "read".into(),
                    content: "ok".into(),
                    is_error: false,
                    status: Some(status),
                    correlation: correlation(),
                });
            }
        }

        #[test]
        fn turn_and_lifecycle_events_round_trip() {
            assert_round_trips(Event::TurnComplete {
                stop_reason: Some("end_turn".into()),
                interrupted: false,
                root_turn_id: Some("root".into()),
                activity_id: Some("act".into()),
            });
            assert_round_trips(Event::Stop { stop_reason: None });
            assert_round_trips(Event::SteeringDelivered {
                message_ids: vec!["a".into(), "b".into()],
            });
            assert_round_trips(Event::TaskCompleted {
                task_id: "t1".into(),
                status: "completed".into(),
                title: None,
                description: "did a thing".into(),
                report: None,
                owner_task_id: None,
                kind: None,
                mode: None,
            });
            assert_round_trips(Event::TaskCompleted {
                task_id: "t2".into(),
                status: "failed".into(),
                title: Some("Review auth".into()),
                description: "lint".into(),
                report: Some("exit code: 1".into()),
                owner_task_id: Some("task-0001".into()),
                kind: Some("shell".into()),
                mode: Some("background".into()),
            });
            assert_round_trips(Event::TaskStarted {
                task_id: "t3".into(),
                kind: "subagent".into(),
                title: Some("Review auth".into()),
                description: "deep review".into(),
                owner_task_id: None,
                mode: "background".into(),
                resumed: None,
            });
            assert_round_trips(Event::TaskStarted {
                task_id: "t4".into(),
                kind: "shell".into(),
                title: None,
                description: "cargo test".into(),
                owner_task_id: Some("t3".into()),
                mode: "foreground".into(),
                resumed: None,
            });
            assert_round_trips(Event::TaskOutput {
                task_id: "t4".into(),
                text: "running 12 tests\n".into(),
                truncated: true,
            });
            assert_round_trips(Event::ScheduleLifecycle {
                definition_id: "d1".into(),
                definition_name: Some("nightly".into()),
                task_id: None,
                state: "started".into(),
                timestamp: Some("2026-01-01T00:00:00Z".into()),
                summary: None,
            });
            assert_round_trips(Event::AgentMessage {
                id: "msg1".into(),
                cursor: 7,
                label: "nightly audit".into(),
                text: "report ready".into(),
                context: Some("see logs".into()),
                source: "scheduledTask".into(),
                task_id: Some("task-77".into()),
                schedule_definition_id: Some("def-9".into()),
            });
            assert_round_trips(Event::AgentMessage {
                id: "msg2".into(),
                cursor: 8,
                label: "main".into(),
                text: "hi".into(),
                context: None,
                source: "main".into(),
                task_id: None,
                schedule_definition_id: None,
            });
            assert_round_trips(Event::AgentMessageDelivered {
                turn_id: "t1".into(),
                items: vec![
                    AgentMessageDeliveredItemDto {
                        id: "m1".into(),
                        seq: 3,
                        label: "nightly audit".into(),
                        source: "scheduledTask".into(),
                        task_id: Some("task-77".into()),
                        schedule_definition_id: Some("def-9".into()),
                    },
                    AgentMessageDeliveredItemDto {
                        id: "m2".into(),
                        seq: 4,
                        label: "worker".into(),
                        source: "subagent".into(),
                        task_id: Some("task-2".into()),
                        schedule_definition_id: None,
                    },
                ],
            });
            assert_round_trips(Event::AgentMessageDelivered { turn_id: "t2".into(), items: Vec::new() });
        }

        #[test]
        fn permission_and_subagent_events_round_trip() {
            assert_round_trips(Event::PermissionDecided {
                hook_command: "cmd".into(),
                tool_name: "bash".into(),
                decision: "allow".into(),
            });
            assert_round_trips(Event::PermissionsUpdated {
                hook_command: "cmd".into(),
                mode_applied: Some("acceptEdits".into()),
                added_allow: vec!["read".into()],
                added_deny: vec!["bash".into()],
            });
            assert_round_trips(Event::SubagentBlocked {
                hook_command: "cmd".into(),
                task_id: "t1".into(),
                reason: "denied".into(),
            });
            assert_round_trips(Event::SubagentResultModified {
                hook_command: "cmd".into(),
                task_id: "t1".into(),
                original_result: "before".into(),
                modified_result: "after".into(),
            });
            assert_round_trips(Event::PromptRewritten {
                hook_command: "cmd".into(),
                original_prompt: "before".into(),
                modified_prompt: "after".into(),
            });
        }

        /// The C# host omits null-valued properties rather than emitting
        /// `null`, so absent optionals must not appear as keys at all.
        #[test]
        fn absent_optionals_are_omitted_not_null() {
            let (_, params) = Event::ThinkingComplete { elapsed_ms: 1, thinking_tokens: None }
                .to_notification()
                .expect("encodes");
            assert!(
                params.get("thinkingTokens").is_none(),
                "absent optional must be omitted, got {params}"
            );

            let (_, params) = Event::ToolCall {
                tool_name: "read".into(),
                input_json: "{}".into(),
                correlation: Correlation::default(),
            }
            .to_notification()
            .expect("encodes");
            for key in ["rootTurnId", "activityId", "callId", "sourceId"] {
                assert!(params.get(key).is_none(), "{key} must be omitted, got {params}");
            }
        }

        /// The method names must match the C# constants verbatim.
        #[test]
        fn encodes_to_the_documented_method_names() {
            let cases = [
                (Event::AssistantTextComplete, "event/assistantTextComplete"),
                (
                    Event::CompactionCancelled {
                        hook_command: String::new(),
                        trigger: String::new(),
                    },
                    "event/compactionCancelled",
                ),
                (
                    Event::PostCompactContextInjected { additional_context: String::new() },
                    "event/postCompactContextInjected",
                ),
                (Event::Compaction(CompactionInfo::default()), "event/compaction"),
                (Event::ContextWindow(ContextWindowInfo::default()), "event/contextWindow"),
            ];
            for (event, expected) in cases {
                let (method, _) = event.to_notification().expect("encodes");
                assert_eq!(method, expected);
            }
        }
    }

    use serde_json::json;

    fn parse_event(method: &str, params: serde_json::Value) -> Event {
        Event::parse(method, Some(&params))
    }

    #[test]
    fn parses_an_assistant_text_delta() {
        let event = parse_event(event_method::ASSISTANT_TEXT, json!({ "delta": "Hello" }));
        assert!(matches!(event, Event::AssistantText { delta } if delta == "Hello"));
    }

    #[test]
    fn parses_a_text_complete_event_with_empty_params() {
        let event = parse_event(event_method::ASSISTANT_TEXT_COMPLETE, json!({}));
        assert!(matches!(event, Event::AssistantTextComplete));
    }

    #[test]
    fn parses_an_event_with_no_params_at_all() {
        let event = Event::parse(event_method::ASSISTANT_TEXT_COMPLETE, None);
        assert!(matches!(event, Event::AssistantTextComplete));
    }

    #[test]
    fn parses_a_tool_call_with_flattened_correlation_ids() {
        let event = parse_event(
            event_method::TOOL_CALL,
            json!({
                "toolName": "read_file",
                "inputJson": "{\"path\":\"a.txt\"}",
                "rootTurnId": "t1",
                "activityId": "a1",
                "callId": "c1",
                "sourceId": "root:t1"
            }),
        );
        let Event::ToolCall {
            tool_name,
            input_json,
            correlation,
        } = event
        else {
            panic!("expected a tool call");
        };
        assert_eq!(tool_name, "read_file");
        assert_eq!(input_json, r#"{"path":"a.txt"}"#);
        assert!(correlation.is_complete());
        assert_eq!(correlation.call_id.as_deref(), Some("c1"));
    }

    #[test]
    fn parses_a_tool_call_that_omits_correlation_ids() {
        let event = parse_event(
            event_method::TOOL_CALL,
            json!({ "toolName": "glob", "inputJson": "{}" }),
        );
        let Event::ToolCall { correlation, .. } = event else {
            panic!("expected a tool call");
        };
        assert!(!correlation.is_complete());
        assert!(correlation.call_id.is_none());
    }

    #[test]
    fn parses_a_tool_result_status() {
        let event = parse_event(
            event_method::TOOL_RESULT,
            json!({
                "toolName": "run_command",
                "content": "done",
                "isError": false,
                "status": "Succeeded"
            }),
        );
        let Event::ToolResult { status, .. } = event else {
            panic!("expected a tool result");
        };
        assert_eq!(status, Some(ToolCallStatus::Succeeded));
        assert!(status.unwrap().is_terminal());
    }

    #[test]
    fn parses_a_failed_tool_result() {
        let event = parse_event(
            event_method::TOOL_RESULT,
            json!({ "toolName": "edit", "content": "boom", "isError": true }),
        );
        let Event::ToolResult {
            is_error, status, ..
        } = event
        else {
            panic!("expected a tool result");
        };
        assert!(is_error);
        assert!(status.is_none());
    }

    #[test]
    fn parses_an_interrupted_turn_complete() {
        let event = parse_event(
            event_method::TURN_COMPLETE,
            json!({ "interrupted": true, "rootTurnId": "t9" }),
        );
        let Event::TurnComplete {
            interrupted,
            stop_reason,
            root_turn_id,
            ..
        } = event
        else {
            panic!("expected turn complete");
        };
        assert!(interrupted);
        assert!(stop_reason.is_none());
        assert_eq!(root_turn_id.as_deref(), Some("t9"));
        assert!(Event::TurnComplete {
            stop_reason: None,
            interrupted: true,
            root_turn_id: None,
            activity_id: None
        }
        .ends_turn());
    }

    #[test]
    fn parses_usage_counters() {
        // An engine that predates cache reporting: the cache counts are
        // unknown, so the measured input is only a lower bound.
        let event = parse_event(
            event_method::USAGE,
            json!({ "inputTokens": 1500, "outputTokens": 320 }),
        );
        let Event::Usage(usage) = event else { panic!("not usage: {event:?}") };
        assert_eq!((usage.input_tokens, usage.output_tokens), (1500, 320));
        assert!(!usage.reports_cache());
        assert_eq!(usage.total_input(), 1500);
    }

    #[test]
    fn usage_carries_cache_categories_end_to_end() {
        let usage = crate::state::UsagePair::from_counts(4, 170_000, 15_000, 5_000, 449);
        let (method, params) = Event::Usage(usage).to_notification().unwrap();
        assert_eq!(method, event_method::USAGE);
        assert_eq!(
            params,
            json!({
                "inputTokens": 4,
                "outputTokens": 449,
                "cacheReadTokens": 170_000,
                "cacheWriteTokens": 20_000,
                "cacheWrite5mTokens": 15_000,
                "cacheWrite1hTokens": 5_000,
                "totalInputTokens": 190_004,
            })
        );
        let Event::Usage(parsed) = parse_event(event_method::USAGE, params) else {
            panic!("not usage")
        };
        assert_eq!(parsed, usage);
        assert!(parsed.reports_cache());
        assert_eq!(parsed.total_input(), 190_004);
    }

    #[test]
    fn parses_a_limit_reached_event() {
        let event = parse_event(
            event_method::LIMIT_REACHED,
            json!({ "kind": "max_tool_iterations", "message": "too many steps" }),
        );
        assert!(matches!(event, Event::LimitReached { kind, .. } if kind == "max_tool_iterations"));
    }

    #[test]
    fn parses_steering_delivery_ids() {
        let event = parse_event(
            event_method::STEERING_DELIVERED,
            json!({ "messageIds": ["s1", "s2"] }),
        );
        assert!(matches!(event, Event::SteeringDelivered { message_ids } if message_ids.len() == 2));
    }

    #[test]
    fn parses_a_completed_background_task() {
        let event = parse_event(
            event_method::TASK_COMPLETED,
            json!({ "taskId": "t1", "status": "failed", "description": "build" }),
        );
        let Event::TaskCompleted { status, report, owner_task_id, mode, .. } = event else {
            panic!("expected task completed");
        };
        assert_eq!(status, "failed");
        assert!(report.is_none());
        assert!(owner_task_id.is_none() && mode.is_none(), "an older sender's frame still parses");

        let event = parse_event(
            event_method::TASK_COMPLETED,
            json!({ "taskId": "t2", "status": "completed", "description": "lint",
                    "ownerTaskId": "task-0001", "kind": "shell", "mode": "background" }),
        );
        let Event::TaskCompleted { owner_task_id, kind, mode, .. } = event else {
            panic!("expected task completed");
        };
        assert_eq!(owner_task_id.as_deref(), Some("task-0001"));
        assert_eq!((kind.as_deref(), mode.as_deref()), (Some("shell"), Some("background")));
    }

    #[test]
    fn task_title_is_optional_on_task_events() {
        let event = parse_event(
            event_method::TASK_COMPLETED,
            json!({ "taskId": "t", "status": "completed", "description": "x" }),
        );
        assert!(matches!(event, Event::TaskCompleted { title: None, .. }));
        let (_, params) = event.to_notification().unwrap();
        assert!(params.get("title").is_none(), "an absent title is omitted");

        let event = parse_event(
            event_method::TASK_STARTED,
            json!({ "taskId": "t", "kind": "shell", "description": "x", "mode": "foreground" }),
        );
        assert!(matches!(event, Event::TaskStarted { title: None, .. }));
        let (_, params) = event.to_notification().unwrap();
        assert!(params.get("title").is_none(), "an absent title is omitted");

        let completed = Event::TaskCompleted {
            task_id: "t".into(),
            status: "completed".into(),
            title: Some("Review auth".into()),
            description: "Review the whole auth module in depth".into(),
            report: None,
            owner_task_id: None,
            kind: Some("subagent".into()),
            mode: Some("background".into()),
        };
        let (_, params) = completed.to_notification().unwrap();
        assert_eq!(params["title"], "Review auth");
        assert_eq!(params["description"], "Review the whole auth module in depth");

        let started = Event::TaskStarted {
            task_id: "t".into(),
            kind: "subagent".into(),
            title: Some("Review auth".into()),
            description: "Review the whole auth module in depth".into(),
            owner_task_id: None,
            mode: "background".into(),
            resumed: None,
        };
        let (_, params) = started.to_notification().unwrap();
        assert_eq!(params["title"], "Review auth");
    }

    #[test]
    fn task_suspended_event_shape() {
        let suspended = Event::TaskSuspended {
            task_id: "task-00000002".into(),
            owner_task_id: Some("task-00000001".into()),
            kind: "subagent".into(),
            reason: "restart".into(),
        };
        let (method, params) = suspended.to_notification().unwrap();
        assert_eq!(method, "event/taskSuspended");
        assert_eq!(params, json!({
            "taskId": "task-00000002", "ownerTaskId": "task-00000001",
            "kind": "subagent", "reason": "restart",
        }));
        assert_eq!(format!("{:?}", Event::parse(&method, Some(&params))), format!("{suspended:?}"));

        let resumed = Event::TaskResumed {
            task_id: "task-00000002".into(),
            owner_task_id: None,
            kind: "subagent".into(),
        };
        let (method, params) = resumed.to_notification().unwrap();
        assert_eq!(method, "event/taskResumed");
        assert_eq!(params, json!({ "taskId": "task-00000002", "kind": "subagent" }));
        assert_eq!(format!("{:?}", Event::parse(&method, Some(&params))), format!("{resumed:?}"));

        let started = Event::TaskStarted {
            task_id: "task-00000002".into(),
            kind: "subagent".into(),
            title: Some("Review".into()),
            description: "review".into(),
            owner_task_id: None,
            mode: "background".into(),
            resumed: Some(true),
        };
        let (_, params) = started.to_notification().unwrap();
        assert_eq!(params["resumed"], true);
        assert_eq!(format!("{:?}", Event::parse(event_method::TASK_STARTED, Some(&params))), format!("{started:?}"));
        let fresh = parse_event(
            event_method::TASK_STARTED,
            json!({ "taskId": "t1", "kind": "shell", "description": "x", "mode": "foreground" }),
        );
        assert!(matches!(fresh, Event::TaskStarted { resumed: None, .. }));
        let (_, params) = fresh.to_notification().unwrap();
        assert!(params.get("resumed").is_none());
    }

    #[test]
    fn parses_task_started_and_task_output() {
        let event = parse_event(
            event_method::TASK_STARTED,
            json!({ "taskId": "t1", "kind": "shell", "description": "cargo build", "mode": "foreground" }),
        );
        assert!(matches!(
            event,
            Event::TaskStarted { ref task_id, ref kind, owner_task_id: None, .. }
                if task_id == "t1" && kind == "shell"
        ));
        let event = parse_event(event_method::TASK_OUTPUT, json!({ "taskId": "t1", "text": "ok\n" }));
        assert!(matches!(
            event,
            Event::TaskOutput { ref text, truncated: false, .. } if text == "ok\n"
        ));
    }

    #[test]
    fn keeps_unknown_events_instead_of_failing() {
        let event = parse_event("event/somethingNew", json!({ "a": 1 }));
        let Event::Unknown { method, params } = event else {
            panic!("expected an unknown event");
        };
        assert_eq!(method, "event/somethingNew");
        assert_eq!(params.unwrap()["a"], 1);
    }

    #[test]
    fn tolerates_a_payload_whose_fields_have_the_wrong_type() {
        // A malformed payload degrades to defaults rather than crashing the UI.
        let event = parse_event(event_method::ASSISTANT_TEXT, json!({ "delta": 42 }));
        assert!(matches!(event, Event::AssistantText { delta } if delta.is_empty()));
    }

    #[test]
    fn every_terminal_status_is_reported_as_terminal() {
        for status in [
            ToolCallStatus::Succeeded,
            ToolCallStatus::Failed,
            ToolCallStatus::Cancelled,
            ToolCallStatus::Skipped,
        ] {
            assert!(status.is_terminal(), "{status:?} should be terminal");
        }
        for status in [
            ToolCallStatus::Pending,
            ToolCallStatus::AwaitingApproval,
            ToolCallStatus::Running,
        ] {
            assert!(!status.is_terminal(), "{status:?} should not be terminal");
        }
    }

    #[test]
    fn parses_subagent_result_modified() {
        // MINOR 8: was previously unhandled; the C# engine emits this event.
        let event = parse_event(
            event_method::SUBAGENT_RESULT_MODIFIED,
            json!({
                "hookCommand": "hook.sh",
                "taskId": "task-0001",
                "originalResult": "orig",
                "modifiedResult": "new"
            }),
        );
        let Event::SubagentResultModified {
            hook_command,
            task_id,
            original_result,
            modified_result,
        } = event
        else {
            panic!("expected SubagentResultModified, got {event:?}");
        };
        assert_eq!(hook_command, "hook.sh");
        assert_eq!(task_id, "task-0001");
        assert_eq!(original_result, "orig");
        assert_eq!(modified_result, "new");
    }
}
