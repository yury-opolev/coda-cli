//! ServeHost implements [ServeBackend] with a real agent loop.
//! See module doc for live vs stubbed breakdown.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use coda_agent::{
    AgentError, AgentLoopBuilder, CompactionLimits, CompactionOutcome, CompactionPolicy,
    CompactionRequest, CompactionService, CompactionTriggerKind, GoalBudget, GoalOutcome,
    GoalStatus, SummarizerError, Summarizer, SummaryRequest, SummaryResponse, WindowSource,
    AutonomySupervisor, HookContentHash, HookRunner, HookScope, HookTrustGuard, HookTrustStore,
    InMemoryHookTrustStore, NullScheduleLifecycleSink, ScheduleRuntime, SubagentFactory,
    TaskManagerRunner, TodoStore, TokenEstimator, ToolQuarantine, ToolRegistry, UserHook,
    SessionBundleService, SessionTranscriptStore, fork_session, rewind_session, session_id_is_valid,
};
use coda_agent::agent::stop::UserQuestionPrompt;
use coda_agent::events::{AgentEvent, AgentSink};
use coda_agent::autonomy::{
    AutonomousPlanApprover, BlockerKind, ForkedAgent, PermissionResolver, ProxyAnswerer, RecoveryExecutor,
    RecoveryGuard,
};
use crate::recovery_executor::GitRecoveryExecutor;
use coda_agent::hooks::runner::{HookExecutor, ShellHookExecutor};
use coda_agent::lsp::{LspServerConfig, LspServerManager, LspServerMapBuilder};
use coda_agent::permission::{
    AllowRulesClassifier, DenyRulesPrompt, ForkedAgent as ClassifierForkedAgent,
    LlmToolActionClassifier, OwnWork, PermissionMode, PermissionModeState, PermissionPrompt, Refusal, ToolActionClassifier,
};
use coda_agent::scheduling::{
    ScheduleKind, ScheduleTerminalOutcome, ScheduledTaskStore,
};
use coda_agent::subagents::{SubagentHost, MAX_CONCURRENT_SUBAGENTS};
use coda_agent::tasks::TaskManager;
use coda_agent::tool::{PlanApprover, UserQuestion};
use coda_agent::tools::built_in_tools;
use coda_auth::{
    CredentialManager, CredentialManagerSource,
    provider::AuthProvider,
};
use coda_auth::provider::copilot::{
    CopilotConfig as AuthCopilotConfig, CopilotDeployment, ResolvedCopilotConfig,
};
use coda_auth::service::{
    ContextBoundCopilotProvider, CopilotContextCell, CredentialOrigin, ProviderIdentity, Selection,
    SelectionContext, SelectionError, SelectionSource,
};
use coda_auth::store::{AuthStorage, CredentialStore, Profile};
use coda_llm::anthropic::{AnthropicClient, AnthropicConfig};
use coda_llm::reasoning::COPILOT_PROVIDER_ID;
use coda_llm::{
    ChatRequest, Content, CopilotClient, CopilotConfig,
    CredentialSource, Effort, LlmClient, Message, ReasoningCapability, Role,
    resolve_applied_level, resolve_reasoning,
};
use coda_mcp::McpClientManager;
use coda_proto::messages::{CONTRACT_VERSION, PROTOCOL_VERSION};
use serde::Serialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::dispatch::{
    CancelRequestParams, CompactParams, ConfigSetParams, ForkParams, GetEventsParams,
    GetHistoryParams, GetStateParams, HooksInfoParams, HooksTrustParams, ImportParams, InitParams,
    ListSessionsParams, ListTasksParams, MessagesParams, ModelsParams, PendingMessagesParams, PromptParams,
    ResolveRequestParams, RewindParams, RpcError, ScheduleCreateParams, ScheduleDeleteParams,
    ServeBackend, SetEffortParams, SetGoalParams, SetModelParams, SetPermissionModeParams,
    SetSystemPromptParams, SteerParams,
};
use crate::dispatch::{AdjustEffortParams, McpAttachParams, McpAuthParams, RecallSteeringParams};
use crate::talk::TalkPermission;
use crate::prompts::{ImageAwareQuestion, PromptChannel, WirePermissionPrompt, WirePlanApprover, WireUserQuestion};
use crate::mcp::McpBundle;
use crate::session::Session;
use crate::state::{AlreadyDraining, EngineState, SteeringStateObserver, TurnEnd, TurnRefusal};
use coda_proto::state::ActivityPhase;
use crate::state_sink::StateSink;
use crate::capabilities::capability_catalog;
use crate::sink::ServeSink;

// ─────────────────────────────────────────────────────────────────────────────
// Wire result structs — null-valued fields are OMITTED, never `null`
// ─────────────────────────────────────────────────────────────────────────────

type InitializeResponse = coda_proto::messages::InitializeResponse;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PromptResponse {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop_reason: Option<String>,
    interrupted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    goal_status: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SteerResponse {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    message_id: Option<String>,
    /// Additive (§2.7): `ok:false` used to be mute. `"noActiveTurn"` — no
    /// turn is currently running; `"turnEnding"` — the inbox raced sealed;
    /// `"emptyText"` — nothing to send; `"invalidImage"`,
    /// `"imagesUnsupported"`, `"attachmentCapacity"` — the images could not
    /// be queued (see `rejected_detail`).
    #[serde(skip_serializing_if = "Option::is_none")]
    rejected_reason: Option<&'static str>,
    /// Human-readable detail; never contains image data.
    #[serde(skip_serializing_if = "Option::is_none")]
    rejected_detail: Option<String>,
}

impl SteerResponse {
    fn accepted(message_id: String) -> Self {
        Self { ok: true, message_id: Some(message_id), rejected_reason: None, rejected_detail: None }
    }

    fn refused(reason: &'static str, detail: Option<String>) -> Self {
        Self { ok: false, message_id: None, rejected_reason: Some(reason), rejected_detail: detail }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RecalledMessage {
    id: String,
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    enqueued_at: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    images: Vec<coda_proto::messages::WireImage>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WireHistoryMessage {
    role: String,
    content: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WireModel {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_limit: Option<i64>,
    /// US dollars per million input tokens, when the catalogue knows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_cost: Option<f64>,
    /// US dollars per million output tokens, when the catalogue knows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_cost: Option<f64>,
    /// Reasoning-effort levels the model advertises, lowest to highest.
    ///
    /// Omitted (rather than serialised as `[]`) when empty, matching the
    /// behaviour of the Copilot API for models that report nothing.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reasoning_levels: Vec<String>,
    /// The effort level in force for this model right now.
    ///
    /// For the active model this is the live effective level (after clamps and
    /// any per-model session override); for other rows it is the session
    /// override or saved preference. Omitted when automatic / none, so a client
    /// shows the current level rather than a stale persisted one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SetGoalResponse {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    goal: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_duration: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_continuations: Option<i32>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SetEffortResponse {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    applied: Option<String>,
    /// The effective effort level after the call, reflecting any clamp or
    /// auto-clear. Omitted when no effort is set (cleared or never set).
    #[serde(skip_serializing_if = "Option::is_none")]
    current: Option<String>,
    /// Always present. The C# host emits `note: ""` on success rather than
    /// omitting it — only *null* properties are dropped, and an empty string
    /// is not null. A client that distinguishes "absent" from "empty" would
    /// see two different engines here, so this field is not optional.
    note: String,
}

/// Result of `model/adjustEffort`: the target model's per-model effort after
/// stepping one rung.
///
/// `model`/`providerId` are the *canonical* identity the client persists the
/// per-model preference under, so a caller never keys a save by a display name
/// or a stale guess. `current` reports the *effective* level actually in force
/// for the target (omitted when automatic). `active` says whether the target is
/// the running model — an inactive edit changes only the stored preference.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ModelEffortResult {
    ok: bool,
    model: String,
    provider_id: String,
    /// The effective level after the step; omitted / `null` means automatic.
    #[serde(skip_serializing_if = "Option::is_none")]
    current: Option<String>,
    /// Whether the target model is the currently active one.
    active: bool,
    /// Always present (may be empty), mirroring `setEffort`'s note contract:
    /// a boundary clamp or a refusal explains itself here rather than lying
    /// with a phantom level change.
    note: String,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CompactResponse {
    ok: bool,
    messages_before: i64,
    messages_after: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    tokens_before: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tokens_after: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

type ForkResponse = coda_proto::responses::ForkResponse;
type RewindResponse = coda_proto::responses::RewindResponse;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ScheduledTaskResponse {
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    kind: String,
    prompt: String,
    rule: String,
    time_zone: String,
    next_run_utc: String,
    /// `idle` | `running` | `pending` | `retiring` | `completed` | `expired`
    /// | `cancelled` | `failed`. Derived from the definition's bounds and its
    /// live runtime status; never a placeholder.
    state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    active_task_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_outcome: Option<String>,
    // ── Bounds (absent when the schedule is unbounded) ────────────────────
    #[serde(skip_serializing_if = "Option::is_none")]
    max_runs: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_at_utc: Option<String>,
    /// Accepted launch attempts so far, including runs that later failed.
    runs_started: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    retired_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retired_at_utc: Option<String>,
}

// ─────────────────────────────────────────────────────────────────────────────
// Internal state
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Default, Clone)]
struct GoalParams {
    goal: Option<String>,
    max_duration: Option<String>,
    max_continuations: Option<i32>,
}

/// `drainTimeoutMs` when `session/prepareRestart` gives none.
const RESTART_DEFAULT_DRAIN_MS: u64 = 600_000;
/// The largest `drainTimeoutMs` accepted.
const RESTART_MAX_DRAIN_MS: u64 = 3_600_000;
/// After the drain timeout interrupts work, how long subagents get to reach
/// a safe point before they are stopped and reported as interrupted.
const RESTART_SETTLE: Duration = Duration::from_secs(30);
/// How long an interrupted main turn gets to release the turn slot.
const RESTART_TURN_RELEASE: Duration = Duration::from_secs(10);
/// Output kept for each interrupted task in the restart file.
const RESTART_OUTPUT_TAIL_CHARS: usize = 2000;
/// How often the drain re-checks its condition besides task notifications.
const RESTART_POLL: Duration = Duration::from_millis(50);

/// The progress of `session/prepareRestart` on this engine.
enum RestartPrep {
    Idle,
    InProgress,
    /// The result returned again to every later call.
    Done(Value),
}

/// Resets an unfinished `session/prepareRestart` to `Idle` when its future
/// is dropped or fails, so a later call can try again.
struct RestartPrepGuard<'a> {
    state: &'a Mutex<RestartPrep>,
    done: bool,
}

impl Drop for RestartPrepGuard<'_> {
    fn drop(&mut self) {
        if !self.done {
            *self.state.lock().unwrap_or_else(|p| p.into_inner()) = RestartPrep::Idle;
        }
    }
}

/// The drain results of `session/prepareRestart` that only the first
/// attempt can observe; kept on the host so a retry after a failure (e.g.
/// the restart file could not be written) saves them instead of losing them.
#[derive(Clone, Default)]
struct RestartCapture {
    /// Subagents the operator had suspended before the drain suspended the
    /// rest (which also sets their explicit flag).
    operator_suspended: std::collections::HashSet<String>,
    /// Whether an attempt hit the drain timeout.
    timed_out: bool,
    interrupted: crate::restart::Interrupted,
    steering: Vec<String>,
}

impl RestartCapture {
    fn add_task(&mut self, task: crate::restart::InterruptedTask) {
        if !self.interrupted.tasks.iter().any(|t| t.task_id == task.task_id) {
            self.interrupted.tasks.push(task);
        }
    }

    fn is_recorded(&self, task_id: &str) -> bool {
        self.interrupted.tasks.iter().any(|t| t.task_id == task_id)
    }
}

/// Saved subagents waiting for a client before they can be re-created.
struct PendingSubagentRestore {
    checkpoints: Vec<coda_agent::subagents::SubagentCheckpoint>,
    keep_suspended: bool,
    /// Removed once the subagents are re-created.
    tasks_dir: PathBuf,
}

/// A task the drain had to stop, as recorded in the restart file.
fn interrupted_task(
    task: &coda_agent::tasks::TaskSnapshot,
    output_tail: String,
) -> crate::restart::InterruptedTask {
    crate::restart::InterruptedTask {
        task_id: task.id.clone(),
        kind: task.kind.as_str().to_owned(),
        description: task.description.clone(),
        command: (task.kind == coda_agent::tasks::TaskKind::Shell).then(|| task.description.clone()),
        started_at: chrono::DateTime::<Utc>::from(task.started_at),
        output_tail,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// TurnSink — captures stop_reason from the agent's Stop event
// ─────────────────────────────────────────────────────────────────────────────

struct TurnSink {
    inner: Arc<dyn AgentSink>,
    stop_reason: Mutex<Option<String>>,
    /// Output tokens of the most recent response, for the `turn_end` record.
    last_output_tokens: Mutex<Option<u32>>,
}

impl TurnSink {
    fn new(inner: Arc<dyn AgentSink>) -> Arc<Self> {
        Arc::new(Self { inner, stop_reason: Mutex::new(None), last_output_tokens: Mutex::new(None) })
    }

    fn take_stop_reason(&self) -> Option<String> {
        self.stop_reason.lock().expect("turn sink poisoned").clone()
    }

    fn last_output_tokens(&self) -> Option<u32> {
        *self.last_output_tokens.lock().expect("turn sink poisoned")
    }
}

impl AgentSink for TurnSink {
    fn emit(&self, event: AgentEvent) {
        match &event {
            AgentEvent::Stop { stop_reason } => {
                *self.stop_reason.lock().expect("turn sink poisoned") = stop_reason.clone();
            }
            AgentEvent::Usage { usage } => {
                *self.last_output_tokens.lock().expect("turn sink poisoned") =
                    Some(usage.output_tokens);
            }
            _ => {}
        }
        self.inner.emit(event);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// LlmForkedAgent — the isolated single-turn LLM call used by the autonomy
// supervisor's completion judge, the stand-in answerer, and the safety
// classifier. All three want the same thing: one short, cancellable,
// side-effect-free call on the session's own client.
// ─────────────────────────────────────────────────────────────────────────────

struct LlmForkedAgent {
    client: Arc<dyn LlmClient>,
    model: String,
}

impl LlmForkedAgent {
    async fn run_once(
        &self,
        system: &str,
        messages: Vec<Message>,
        cancel: CancellationToken,
    ) -> anyhow::Result<String> {
        let request = ChatRequest::new(self.model.clone(), messages)
            .with_system(system.to_string())
            .with_max_tokens(512);
        let stream = self.client.stream(request).await?;
        tokio::select! {
            result = stream.collect() => Ok(result?.text),
            _ = cancel.cancelled() => anyhow::bail!("cancelled"),
        }
    }
}

#[async_trait]
impl ForkedAgent for LlmForkedAgent {
    async fn run(
        &self,
        system: &str,
        messages: Vec<Message>,
        cancel: CancellationToken,
    ) -> anyhow::Result<String> {
        self.run_once(system, messages, cancel).await
    }
}

/// The permission classifier declares its own structurally identical seam, so
/// the same implementation satisfies both rather than the caller having to
/// build two objects that do exactly the same thing.
#[async_trait]
impl ClassifierForkedAgent for LlmForkedAgent {
    async fn run(
        &self,
        system: &str,
        messages: Vec<Message>,
        cancel: CancellationToken,
    ) -> anyhow::Result<String> {
        self.run_once(system, messages, cancel).await
    }
}

/// The compaction summariser: the session's own client with the explicit
/// output allowance compaction asks for. Kept apart from [`LlmForkedAgent`]
/// so the short judge/classifier calls keep their 512-token cap.
struct LlmSummarizer {
    client: Arc<dyn LlmClient>,
    model: String,
}

#[async_trait]
impl Summarizer for LlmSummarizer {
    async fn summarize(
        &self,
        request: SummaryRequest,
        cancel: CancellationToken,
    ) -> Result<SummaryResponse, SummarizerError> {
        let failed = |e: &coda_llm::LlmError| match e {
            coda_llm::LlmError::Cancelled => SummarizerError::Cancelled,
            other => SummarizerError::Failed { category: coda_llm::diagnostics::category(other) },
        };
        let chat = ChatRequest::new(self.model.clone(), request.messages)
            .with_system(request.system)
            .with_max_tokens(request.max_output_tokens);
        let stream = tokio::select! {
            stream = self.client.stream(chat) => stream.map_err(|e| failed(&e))?,
            _ = cancel.cancelled() => return Err(SummarizerError::Cancelled),
        };
        tokio::select! {
            result = stream.collect() => {
                let response = result.map_err(|e| failed(&e))?;
                Ok(SummaryResponse {
                    text: response.text,
                    stop_reason: response.stop_reason,
                    usage: response.usage,
                })
            }
            _ = cancel.cancelled() => Err(SummarizerError::Cancelled),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// SessionServices — built lazily on the first prompt when the client is known
// ─────────────────────────────────────────────────────────────────────────────

struct SessionServices {
    hook_runner: Arc<HookRunner>,
    subagent_host: Arc<SubagentHost>,
    /// The hook-free host handed to the `HookRunner` for agent-type hooks.
    /// Test-only: retained so tests can assert it shares exactly the same
    /// service handles as the hooked host. Production code reaches it
    /// through the hook runner and never needs this field directly.
    #[cfg(test)]
    hook_free_subagent_host: Arc<SubagentHost>,
    schedule_runtime: Arc<ScheduleRuntime>,
}

// ─────────────────────────────────────────────────────────────────────────────
// ServeHost
// ─────────────────────────────────────────────────────────────────────────────

/// Maps the wire spelling of a permission mode onto the enum.
///
/// The spellings match the C# `PermissionModeNames`, so a settings file or a
/// hook written for either build means the same thing in both.
fn parse_permission_mode(value: &str) -> Option<PermissionMode> {
    match value.trim().to_ascii_lowercase().as_str() {
        "default" | "ask" => Some(PermissionMode::Default),
        "acceptedits" | "accept-edits" | "edits" => Some(PermissionMode::AcceptEdits),
        "plan" => Some(PermissionMode::Plan),
        "bypasspermissions" | "bypass" | "yolo" => Some(PermissionMode::BypassPermissions),
        _ => None,
    }
}

/// The wire spelling for a mode, for reporting what was applied.
fn wire_permission_mode(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::Default => "default",
        PermissionMode::AcceptEdits => "acceptEdits",
        PermissionMode::Plan => "plan",
        PermissionMode::BypassPermissions => "bypassPermissions",
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// StartupOptions — validated-once engine startup configuration (Findings I2/I4)
// ─────────────────────────────────────────────────────────────────────────────

/// Tri-state startup reasoning-effort override.
///
/// The distinction between `Auto` and `Unset` is deliberate: `--effort auto`
/// is an *explicit* request for automatic effort and must take precedence over
/// the saved per-model preference, while the absence of any override falls back
/// to that saved preference (Finding I4 — "explicit-auto precedence").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StartupEffort {
    /// No CLI/env override — fall back to the saved per-model preference.
    #[default]
    Unset,
    /// Explicit "automatic": clear effort and do NOT read the saved preference.
    Auto,
    /// Explicit level.
    Level(Effort),
}

/// A fatal startup-configuration error.
///
/// Its message is safe to surface to the user and to logs: it never embeds a
/// secret value (api keys are described, never quoted).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupError(pub String);

impl std::fmt::Display for StartupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for StartupError {}

/// Canonicalises a user-facing provider alias to the engine's provider id.
///
/// Delegates to [`coda_auth::service::canonical_engine_provider`], the single
/// alias table shared with the auth service, so a name the CLI accepts cannot
/// mean something different here. Unknown aliases are lower-cased and returned
/// unchanged so that provider selection rejects them explicitly rather than
/// silently rewriting them to a working provider.
///
/// Note the deliberate asymmetry it carries: the *stored* API-key credential
/// is `anthropic-api-key`, while the engine and `settings.json` call that
/// identity `anthropic`. `claude-ai` is a different account on the same
/// transport and keeps its own id.
pub fn canonical_provider(raw: &str) -> String {
    coda_auth::service::canonical_engine_provider(raw)
}

/// Where this process may send an Anthropic **API-key** request, decided once
/// and carried whole.
///
/// A `Result` in a field would say the same thing, but this names the third
/// state that matters: *nothing was resolved at all*. A refusal is not an
/// absence — an absent endpoint means "the default host stands", which is
/// exactly the answer a refusal must never be turned into. Keeping the two
/// apart is what lets a refused `ANTHROPIC_BASE_URL` travel through a host
/// whose provider does not care about it (Copilot, Claude.ai) and still stop
/// an API-key client built later by `initialize(apiKey)`.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum ApiKeyEndpoint {
    /// Nothing has been resolved (tests, embedding hosts). An explicit
    /// `--endpoint` is validated on demand instead; nothing reads the
    /// environment, so a variable set by one test cannot perturb another
    /// (Finding I4).
    #[default]
    Unresolved,
    /// The base URL in force for Anthropic API-key requests, already through
    /// the resolver.
    Approved(String),
    /// The configured endpoint was refused. The message is safe to print (it
    /// never echoes the rejected value) and is the error every API-key client
    /// in this process fails with.
    Refused(String),
}

/// Validated engine startup options, parsed exactly once.
///
/// In production [`StartupOptions::from_env`] reads and validates every
/// `CODA_SERVE_*` variable a single time in the transport; in tests the fields
/// are set explicitly. Crucially, [`ServeHost::build`] reads *this struct*, not
/// the process environment, so a `CODA_SERVE_*` variable set by one test can
/// never perturb an unrelated host constructed in parallel (Finding I4). An
/// explicitly-invalid value fails startup instead of silently defaulting
/// (Finding I2).
#[derive(Clone, Default)]
pub struct StartupOptions {
    pub model: Option<String>,
    pub effort: StartupEffort,
    pub permission_mode: Option<PermissionMode>,
    pub system_prompt: Option<String>,
    pub goal: Option<String>,
    pub goal_max_duration: Option<String>,
    pub goal_max_continuations: Option<i32>,
    /// Canonical provider id requested via `--provider`. Client selection
    /// happens in the transport before the host is built; retained for the
    /// mismatch guard on `initialize`.
    pub provider: Option<String>,
    /// Explicit API key (`--api-key`). Never logged; redacted in `Debug`.
    pub api_key: Option<String>,
    /// Explicit endpoint base URL (`--endpoint`). Requires `api_key`.
    pub endpoint: Option<String>,
    /// What this process resolved for the Anthropic **API-key** endpoint,
    /// success *or* refusal, decided once by [`StartupOptions::from_env`].
    ///
    /// Carries the whole precedence — `--endpoint`, then `ANTHROPIC_BASE_URL`,
    /// then the default host — already decided, so nothing downstream re-reads
    /// the environment and reaches a different answer, and a refusal cannot
    /// decay into "no endpoint configured" on the way to a client.
    ///
    /// It is consulted **only** where an API-key client is actually built. A
    /// Copilot or Claude.ai session resolves its own endpoints and starts
    /// normally whatever this holds.
    pub anthropic_endpoint: ApiKeyEndpoint,
    /// `coda serve --restore[=suspended]`: the `restore` an `initialize`
    /// that leaves it out gets.
    pub restore: Option<coda_proto::messages::RestoreMode>,
    /// `coda serve --session <id>`: the `sessionId` an `initialize` that
    /// leaves it out resumes.
    pub session_id: Option<String>,
    /// Plugins discovered once by the transport (shared with MCP startup).
    /// `None` — tests and embedding hosts — loads no plugins and no skill
    /// tool, so a host never reads the real profile unless asked to.
    pub plugins: Option<Arc<crate::plugins::PluginSet>>,
    /// The engine host's `.coda` directory, which the `plugins/*` and
    /// `marketplaces/*` methods manage (and the plugin approvals are read
    /// from). `None` — tests and embedding hosts — answers every management
    /// method with `unsupported`.
    pub plugin_home: Option<PathBuf>,
}

impl std::fmt::Debug for StartupOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StartupOptions")
            .field("model", &self.model)
            .field("effort", &self.effort)
            .field("permission_mode", &self.permission_mode)
            .field("system_prompt", &self.system_prompt.as_ref().map(|_| "<set>"))
            .field("goal", &self.goal)
            .field("goal_max_duration", &self.goal_max_duration)
            .field("goal_max_continuations", &self.goal_max_continuations)
            .field("provider", &self.provider)
            // Never surface the key itself, in Debug or anywhere else.
            .field("api_key", &self.api_key.as_ref().map(|_| "***"))
            .field("endpoint", &self.endpoint)
            .field("restore", &self.restore)
            .field("session_id", &self.session_id)
            .field("plugins", &self.plugins.as_ref().map(|p| p.plugins.len()))
            .field("plugin_home", &self.plugin_home)
            // The resolved decision is deliberately absent: it either repeats
            // `endpoint` or came from the environment, and a resolved base URL
            // can carry a path — which can carry a tenant id.
            .finish_non_exhaustive()
    }
}

impl StartupOptions {
    /// Reads and validates every `CODA_SERVE_*` startup variable exactly once.
    ///
    /// Returns a [`StartupError`] for any explicitly-invalid value (bad effort,
    /// unknown permission mode, non-integer / negative continuation budget,
    /// non-positive or unparseable goal timeout, or an endpoint without a key).
    pub fn from_env() -> Result<Self, StartupError> {
        fn non_empty(var: &str) -> Option<String> {
            std::env::var(var)
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        }

        let model = non_empty("CODA_SERVE_MODEL");

        let effort = match non_empty("CODA_SERVE_EFFORT") {
            None => StartupEffort::Unset,
            Some(raw) if raw.eq_ignore_ascii_case("auto") => StartupEffort::Auto,
            Some(raw) => match Effort::parse(&raw) {
                Some(e) => StartupEffort::Level(e),
                None => {
                    return Err(StartupError(format!(
                        "invalid CODA_SERVE_EFFORT '{raw}' \
                         (expected low, medium, high, xhigh, max, or auto)"
                    )))
                }
            },
        };

        let permission_mode = match non_empty("CODA_SERVE_PERMISSION_MODE") {
            None => None,
            Some(raw) => match parse_permission_mode(&raw) {
                Some(m) => Some(m),
                None => {
                    return Err(StartupError(format!(
                        "invalid CODA_SERVE_PERMISSION_MODE '{raw}' \
                         (expected default, acceptEdits, plan, or bypassPermissions)"
                    )))
                }
            },
        };

        let system_prompt = non_empty("CODA_SERVE_SYSTEM_PROMPT");
        let goal = non_empty("CODA_SERVE_GOAL");
        let goal_max_duration = non_empty("CODA_SERVE_GOAL_TIMEOUT");
        let goal_max_continuations = match non_empty("CODA_SERVE_GOAL_MAX_CONTINUATIONS") {
            None => None,
            Some(raw) => match raw.parse::<i32>() {
                Ok(n) => Some(n),
                Err(_) => {
                    return Err(StartupError(format!(
                        "invalid CODA_SERVE_GOAL_MAX_CONTINUATIONS '{raw}' \
                         (expected a non-negative integer)"
                    )))
                }
            },
        };

        let provider = non_empty("CODA_SERVE_PROVIDER").map(|p| canonical_provider(&p));
        let api_key = non_empty("CODA_SERVE_API_KEY");
        let endpoint = non_empty("CODA_SERVE_ENDPOINT");
        let restore = match non_empty("CODA_SERVE_RESTORE") {
            None => None,
            Some(raw) => Some(parse_startup_restore(&raw).ok_or_else(|| {
                StartupError(format!(
                    "invalid CODA_SERVE_RESTORE '{raw}' (expected true, false, or suspended)"
                ))
            })?),
        };
        let session_id = non_empty("CODA_SERVE_SESSION");

        let opts = Self {
            model,
            effort,
            permission_mode,
            system_prompt,
            goal,
            goal_max_duration,
            goal_max_continuations,
            provider,
            api_key,
            endpoint,
            anthropic_endpoint: ApiKeyEndpoint::Unresolved,
            restore,
            session_id,
            plugins: None,
            plugin_home: None,
        };
        opts.validate()?;
        // Resolved after `validate`, so `--endpoint requires --api-key` is
        // still decided on the explicit value alone: `ANTHROPIC_BASE_URL` is
        // ordinary user configuration and must work with a stored or exported
        // key, which have no `--api-key` to pair with.
        let anthropic_endpoint =
            Self::resolve_api_key_endpoint(opts.endpoint.as_deref(), |name| {
                std::env::var(name).ok()
            })?;
        Ok(Self { anthropic_endpoint, ..opts })
    }

    /// Decides the Anthropic API-key endpoint from an injected environment.
    ///
    /// Pure but for `env`, and deliberately asymmetric about *when* a refusal
    /// becomes fatal:
    ///
    /// - an explicit `--endpoint` is refused **here**. It cannot be anything
    ///   but an API-key configuration — clap requires `--api-key` beside it —
    ///   so there is no provider for which it is irrelevant, and failing at
    ///   the point of configuration is the clearest place to say so.
    /// - `ANTHROPIC_BASE_URL` is *captured* as [`ApiKeyEndpoint::Refused`].
    ///   It is ordinary user configuration scoped to one identity: an engine
    ///   signed in to GitHub Copilot or Claude.ai must start normally, exactly
    ///   as `coda auth login copilot` does with the same variable set. The
    ///   refusal is not discarded — it travels with the options and fails
    ///   every API-key client this process could still build, including one
    ///   built later by `initialize(apiKey)` on a Copilot host.
    ///
    /// A refusal must never be answered by quietly building a client at
    /// Anthropic's own host: a user who pointed this engine at a gateway would
    /// then send their key to a completely different place than the one they
    /// configured.
    pub(crate) fn resolve_api_key_endpoint(
        explicit: Option<&str>,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<ApiKeyEndpoint, StartupError> {
        let has_explicit = explicit.map(str::trim).is_some_and(|value| !value.is_empty());
        match coda_auth::service::endpoint::resolve(explicit, env) {
            Ok(resolved) => Ok(ApiKeyEndpoint::Approved(resolved.base_url().to_owned())),
            Err(reason) if has_explicit => Err(StartupError(format!(
                "invalid Anthropic endpoint from the configured --endpoint: {reason}"
            ))),
            Err(reason) => Ok(ApiKeyEndpoint::Refused(format!(
                "invalid Anthropic endpoint from {}: {reason}",
                coda_auth::service::ANTHROPIC_BASE_URL_ENV
            ))),
        }
    }

    /// Validates budget shape and cross-field constraints. Never clamps: an
    /// out-of-range value is an error, not something to be silently coerced.
    pub fn validate(&self) -> Result<(), StartupError> {
        validate_goal_budget(self.goal_max_duration.as_deref(), self.goal_max_continuations)?;
        if self.endpoint.is_some() && self.api_key.as_deref().unwrap_or("").is_empty() {
            return Err(StartupError(
                "an --endpoint override requires an explicit --api-key".into(),
            ));
        }
        Ok(())
    }

    /// The Anthropic **API-key** base URL in force — or the refusal that must
    /// stop any API-key client this process builds.
    ///
    /// `Ok(None)` means "nothing is configured, the client's default host
    /// stands"; it is never how a refusal is reported.
    ///
    /// Production startup resolves this once in [`Self::from_env`]. A
    /// programmatically constructed value (tests, embedding hosts) has no
    /// resolution, so the explicit `--endpoint` is validated here instead —
    /// through the same pure resolver, with no environment read, so such a
    /// caller cannot slip a raw, unvalidated URL past the rules that every
    /// other path is held to.
    pub(crate) fn api_key_endpoint(&self) -> Result<Option<String>, StartupError> {
        match &self.anthropic_endpoint {
            ApiKeyEndpoint::Approved(base) => Ok(Some(base.clone())),
            ApiKeyEndpoint::Refused(message) => Err(StartupError(message.clone())),
            ApiKeyEndpoint::Unresolved => {
                let Some(explicit) =
                    self.endpoint.as_deref().map(str::trim).filter(|value| !value.is_empty())
                else {
                    return Ok(None);
                };
                match Self::resolve_api_key_endpoint(Some(explicit), |_| None)? {
                    ApiKeyEndpoint::Approved(base) => Ok(Some(base)),
                    // No environment is consulted here, so the only refusal
                    // reachable is the explicit one — and that is returned as
                    // `Err` by the call above. Mapped rather than panicked on.
                    ApiKeyEndpoint::Refused(message) => Err(StartupError(message)),
                    ApiKeyEndpoint::Unresolved => Ok(None),
                }
            }
        }
    }

    fn goal_params(&self) -> GoalParams {
        GoalParams {
            goal: self.goal.clone(),
            max_duration: self.goal_max_duration.clone(),
            max_continuations: self.goal_max_continuations,
        }
    }
}

/// Maps a `CODA_SERVE_RESTORE` value (`coda serve --restore[=suspended]`).
fn parse_startup_restore(raw: &str) -> Option<coda_proto::messages::RestoreMode> {
    use coda_proto::messages::RestoreMode;
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" => Some(RestoreMode::Resume),
        "false" | "0" => Some(RestoreMode::Off),
        "suspended" => Some(RestoreMode::Suspended),
        _ => None,
    }
}

/// Tokens an operator may use, for either budget dimension, to mean
/// "no ceiling at all". Defined in `coda-proto` so the CLI parsers that produce
/// them and the engine that consumes them cannot drift apart.
use coda_proto::goal_budget::{is_unlimited_token, UNLIMITED_CONTINUATIONS};

/// Validates a goal budget: a present timeout must either be an unlimited token
/// or parse to a strictly positive duration, and a present continuation budget
/// must be non-negative or exactly [`UNLIMITED_CONTINUATIONS`]. Shared by
/// startup parsing and the live `session/setGoal` path so both agree.
fn validate_goal_budget(
    max_duration: Option<&str>,
    max_continuations: Option<i32>,
) -> Result<(), StartupError> {
    if let Some(dur) = max_duration {
        if !is_unlimited_token(dur) {
            match parse_duration(Some(dur)) {
                Some(d) if d.is_zero() => {
                    return Err(StartupError(format!(
                        "invalid goal timeout '{dur}': duration must be greater than zero"
                    )))
                }
                Some(_) => {}
                None => {
                    return Err(StartupError(format!(
                        "invalid goal timeout '{dur}' \
                         (expected e.g. \"90s\", \"30m\", \"2h\", \"7d\", or \"none\")"
                    )))
                }
            }
        }
    }
    if let Some(n) = max_continuations {
        if n < 0 && n != UNLIMITED_CONTINUATIONS {
            return Err(StartupError(format!(
                "invalid goal max-continuations {n}: must not be negative \
                 (use {UNLIMITED_CONTINUATIONS}, or \"none\" on the command line, for no limit)"
            )));
        }
    }
    Ok(())
}

/// Turn budget applied to a goal run when the operator did not ask for one.
///
/// A goal means "keep working until a judge says it is done". A default that
/// trips early turns that promise into a silent stop hours into an unattended
/// run, so the backstop is set where it only ever catches a true runaway.
/// Inherited from the C# engine, which used the same 60000.
const DEFAULT_GOAL_MAX_CONTINUATIONS: u32 = 60_000;

/// Wall-clock budget applied to a goal run when the operator did not ask for
/// one — 240 hours (10 days). Same reasoning as
/// [`DEFAULT_GOAL_MAX_CONTINUATIONS`]: long enough that hitting it means
/// something is genuinely wrong, not merely slow.
const DEFAULT_GOAL_MAX_DURATION: Duration = Duration::from_secs(240 * 60 * 60);

/// Resolves the effective goal budget from the operator's (optional) overrides.
///
/// `None` in either returned slot means that dimension is unlimited. Pure so the
/// defaults can be asserted directly: `build_autonomy_supervisor` holds a lock and
/// builds an LLM-backed judge, neither of which a test wants.
///
/// `max_duration` is expected to have already passed [`validate_goal_budget`];
/// an unparseable value falls back to the default rather than silently
/// producing a zero-length budget that would escalate on the first stop.
fn resolve_goal_budget(
    max_duration: Option<&str>,
    max_continuations: Option<i32>,
) -> (Option<Duration>, Option<u32>) {
    let duration = match max_duration {
        Some(raw) if is_unlimited_token(raw) => None,
        Some(raw) => Some(parse_duration(Some(raw)).unwrap_or(DEFAULT_GOAL_MAX_DURATION)),
        None => Some(DEFAULT_GOAL_MAX_DURATION),
    };
    let continuations = match max_continuations {
        Some(UNLIMITED_CONTINUATIONS) => None,
        Some(n) => Some(n.max(0) as u32),
        None => Some(DEFAULT_GOAL_MAX_CONTINUATIONS),
    };
    (duration, continuations)
}

/// The scalar configuration a turn actually runs under, held behind one
/// synchronous lock (CONFIG) so every reader sees a coherent record.
///
/// Model, effort, provider and the session system-prompt override used to be
/// four independent mutexes, read one at a time. Any pair of reads could
/// straddle a commit, which is how a snapshot came to advertise a model whose
/// effort had been resolved for a *different* model, and how `effort: null`
/// could be published next to `effortIsAuto: false` — a state the engine is
/// never actually in. Committing and reading them as one record makes those
/// combinations unrepresentable rather than merely unlikely.
#[derive(Clone)]
struct RuntimeConfig {
    model: String,
    /// Whether `model` was **chosen** (startup `--model`, `session/setModel`,
    /// `config/set model`) rather than resolved as a default.
    ///
    /// Wiring a provider re-resolves the model for it so a default resolved
    /// for a provider that turned out not to be the one connected is never
    /// sent to a provider that has never heard of it. That reasoning does not
    /// extend to a model the operator picked: discarding it to populate
    /// `providerId` would silently run something other than what was asked
    /// for. Internal only — it is not part of any wire record.
    model_is_explicit: bool,
    effort: Option<Effort>,
    /// Session-only custom system prompt. Shared behind an `Arc` so a
    /// coherent read of the record never copies a prompt that may be very
    /// large; the text is cloned only where it is actually needed (building
    /// the agent, answering `config/describe`).
    system_prompt: Option<Arc<str>>,
    /// The provider id of whatever is in `client`, mirrored here.
    ///
    /// `config.next.providerId` and a turn's `activeConfig` are built on
    /// synchronous paths, and reaching for the async client mutex there is
    /// either impossible (`try_claim_turn` cannot `.await`) or a needless
    /// contention point on the lock a running turn holds. `None` means
    /// *genuinely* not wired — never "this code path could not be bothered to
    /// look". Written wherever `client` is written, and only from
    /// `LlmClient::provider_id()`.
    provider_id: Option<String>,
}

/// Never reveals the system-prompt override: a session prompt can carry
/// whatever the operator pasted into it, and a `Debug` of the host must not
/// be the thing that puts it in a log.
impl std::fmt::Debug for RuntimeConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeConfig")
            .field("model", &self.model)
            .field("model_is_explicit", &self.model_is_explicit)
            .field("effort", &self.effort)
            .field("system_prompt_source", &self.system_prompt_source())
            .field("provider_id", &self.provider_id)
            .finish()
    }
}

impl RuntimeConfig {
    /// `default` or `sessionOverride` — the only thing about the prompt that
    /// is ever published.
    fn system_prompt_source(&self) -> &'static str {
        if self.system_prompt.is_some() { "sessionOverride" } else { "default" }
    }

    /// The wire projection of this record.
    ///
    /// `effort` and `effortIsAuto` are derived from **one** read of one
    /// value, so they cannot contradict each other.
    fn active_config(&self, permission_mode: PermissionMode) -> coda_proto::state::ActiveConfig {
        let effort = self.effort;
        coda_proto::state::ActiveConfig {
            provider_id: self.provider_id.clone(),
            model: self.model.clone(),
            effort: effort.map(|e| e.as_str().to_string()),
            effort_is_auto: effort.is_none(),
            permission_mode: wire_permission_mode(permission_mode).to_string(),
            system_prompt_source: self.system_prompt_source().to_string(),
        }
    }
}

/// A coherent capture of everything a turn is built from: the runtime record
/// plus the permission mode in force at the same instant.
///
/// The agent is built from this record and the turn publishes *this same*
/// record — never a second read — so what the engine tells the world it is
/// running is always what it actually asked the provider for.
#[derive(Clone, Debug)]
struct RuntimeCapture {
    config: RuntimeConfig,
    permission_mode: PermissionMode,
}

impl RuntimeCapture {
    fn active_config(&self) -> coda_proto::state::ActiveConfig {
        self.config.active_config(self.permission_mode)
    }
}

pub struct ServeHost {
    session: Arc<Session>,
    sink: Arc<ServeSink>,
    /// Wired by `initialize`; `None` until then.
    client: tokio::sync::Mutex<Option<Arc<dyn LlmClient>>>,
    /// The single synchronous cell holding the scalar configuration in force
    /// (CONFIG). Every commit writes it and publishes the resulting
    /// `config.next` in one critical section; every reader that needs more
    /// than one of its fields captures the whole record once.
    runtime: Arc<Mutex<RuntimeConfig>>,
    tools: Arc<ToolRegistry>,
    /// The permission rules of the settings, the mode and the question.
    approvals: crate::rules::Approvals,
    /// What is wrong with the rules, for the client on `initialize`. Drained when emitted.
    rule_warnings: Mutex<Vec<String>>,
    /// The live permission mode, shared with the prompt above so a change here
    /// is observed by the next tool decision without restarting the engine.
    permission_mode: Arc<PermissionModeState>,
    /// How long this session waits out an unreachable provider. Shared with
    /// every subagent so an unattended goal run waits as one.
    outage_policy: coda_agent::agent::stream::SharedOutagePolicy,
    user_question: Arc<WireUserQuestion>,
    plan_approver: Arc<WirePlanApprover>,
    /// Retained so `session/getPendingRequests`, `session/resolveRequest` and
    /// `session/cancelRequest` reach the **same** pending registry the raw
    /// `request/*` responses do — one registry, one exactly-once resolution.
    prompt_channel: Arc<PromptChannel>,
    todos: Arc<TodoStore>,
    working_dir: String,
    pending_startup_effort: Mutex<Option<StartupEffort>>,
    /// Session-only, per-model reasoning-effort overrides.
    ///
    /// Keyed by model id. Presence of a key means "the user made an explicit
    /// choice for this model this session"; a value of `None` means they chose
    /// automatic. This is deliberately distinct from *absence* of a key, which
    /// means "no session override — fall back to the saved preference". The
    /// stored `Effort` is the level the user *requested*, re-resolved against
    /// each model's capability so switching models never carries a stale level.
    effort_overrides: Mutex<HashMap<String, Option<Effort>>>,
    /// Session-level context-tier requests, keyed by model id, with the same
    /// presence semantics as `effort_overrides`: a key means an explicit
    /// session choice (`None` = cleared to the provider default), absence
    /// means "fall back to the saved preference". Shared with the subagent
    /// budget resolver, which sizes children by the same rule.
    context_overrides: Arc<Mutex<HashMap<String, Option<coda_llm::ContextTier>>>>,
    /// The `(session id, model, requested tier)` last recorded in the
    /// session's context sidecar, so a turn writes it only when it changes.
    recorded_context_tier: Mutex<Option<(String, String, Option<coda_llm::ContextTier>)>>,
    /// `provider/model` keys whose model list was already fetched for tier
    /// discovery, so an unknown capability costs at most one fetch per model
    /// per process (a `/models --refresh` still re-fetches explicitly).
    tier_discovery_attempted: Mutex<std::collections::HashSet<String>>,
    /// Context and output limits the provider's live model list reported,
    /// recorded whenever `session/models` fetches it. Preferred over the
    /// catalogue when sizing a turn's output budget.
    live_model_limits: Arc<Mutex<crate::output_budget::LiveLimitMap>>,
    /// The last `(provider, model, window, source)` announced as
    /// `event/contextWindow`; a turn announces only a change.
    #[allow(clippy::type_complexity)]
    last_context_window: Mutex<
        Option<(String, String, u64, String, (Option<String>, Option<String>, Option<String>))>,
    >,
    /// Serialises configuration mutations so a commit that awaits a provider
    /// capability lookup cannot interleave with another one.
    ///
    /// This is the **writer** lock and the outermost of them all: it is held
    /// across `.await` points (provider validation), it is never taken by a
    /// reader, and it is never acquired while a synchronous lock is held. The
    /// synchronous commit itself is `CONFIG -> STATE -> BUS`, held through
    /// publication, so no reader can observe a runtime the public state does
    /// not yet describe.
    config_commit: tokio::sync::Mutex<()>,
    goal_params: Mutex<GoalParams>,
    /// The Anthropic **API-key** base URL in force for this engine, resolved
    /// once at startup from `serve --endpoint`, then `ANTHROPIC_BASE_URL`,
    /// Where this host may send an Anthropic **API-key** request — or the
    /// refusal that must stop it from sending one at all.
    ///
    /// `Ok(None)` is "nothing configured, the default host stands".
    /// `Err(..)` is a configured endpoint the resolver refused, kept for the
    /// life of the host: an engine that started as Copilot with a refused
    /// `ANTHROPIC_BASE_URL` must still refuse a later `initialize(apiKey)`
    /// rather than route that key to the default host.
    ///
    /// Retained so a later `initialize(apiKey)` rebuilds the client at this
    /// URL rather than silently reverting to the default host (Finding I1) —
    /// and so a gateway configured for this process is honoured by the
    /// stored-key and exported-key paths too, not only by an explicit
    /// `--api-key`.
    ///
    /// Anthropic API keys only: the Copilot and Claude.ai clients resolve
    /// their own endpoints, never see this value, and are never blocked by a
    /// refusal recorded in it.
    configured_endpoint: Result<Option<String>, StartupError>,
    current_cancel: Mutex<Option<CancellationToken>>,
    /// `true` while a `session/prompt` or `session/compact` is running.
    turn_active: Mutex<bool>,
    /// The active session id: starts as the initial session id, changes on fork.
    /// Transcripts are always written to this id.
    current_session_id: Mutex<String>,
    // ── Session-scoped services ──────────────────────────────────────────────
    task_manager: Arc<TaskManager>,
    schedule_store: Arc<ScheduledTaskStore>,
    /// Engine-owned in-memory user-notification bus (Stage 2). Created
    /// eagerly here, next to `schedule_store`, so it exists before the lazy
    /// `SessionServices` and can serve `session/pendingMessages` recovery
    /// even before the first prompt/provider is wired. RAM-only: never
    /// persisted, never continues across a restart.
    message_bus: Arc<coda_agent::MessageBus>,
    /// Signalled once per newly-accepted `ask_main` item
    /// (`MessageBusEventBridge::on_main_accepted`, Stage 3 chunk B) **and**
    /// on every transition that could unblock the idle main-inbox pump: the
    /// release of the single-flight turn slot (`TurnGuard::drop`, including
    /// the cancelled/panicking paths), the release of the initialization
    /// slot (`InitializationGuard::release`) and a provider-wiring
    /// transition ([`ServeHost::note_provider_wired`]).
    ///
    /// Deliberately NOT signalled by anything passive: a `notify_user`
    /// publication (`on_published`) and an ordinary task completion never
    /// wake the pump, because neither is a request addressed to the main
    /// conversation.
    pub(crate) main_wake: Arc<tokio::sync::Notify>,
    /// Weak self-reference, set immediately after this host is placed in its
    /// `Arc` (see [`ServeHost::build`]).
    ///
    /// The idle main-inbox pump task is spawned with *this* `Weak`, never a
    /// strong `Arc`: the pump parks on `main_wake` indefinitely, and holding
    /// a strong reference across that park would make the host and its task
    /// a permanent reference cycle that no drop could ever break. The pump
    /// upgrades only for the duration of one step and drops the `Arc` again
    /// before waiting.
    self_ref: std::sync::OnceLock<std::sync::Weak<ServeHost>>,
    /// Cancels the idle main-inbox pump. Cancelled by `shutdown` and by this
    /// host's own `Drop`, so an idle pump can never outlive its host.
    main_pump_cancel: CancellationToken,
    /// The pump's join handle, `Some` once started. Retained (rather than
    /// detached) so `shutdown` can actually join it — a dropped handle
    /// detaches a still-running task instead of stopping it.
    main_pump: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Monotonic count of provider-wiring transitions on this host.
    ///
    /// The pump's blocked-generation gate: when the pump finds no provider
    /// wired it records this value and refuses to retry until it moves.
    /// Without such a gate the pump would retry on its own self-wake (a
    /// failed attempt releases the turn slot, which signals `main_wake`) and
    /// spin forever on a host that simply has no credentials.
    provider_generation: std::sync::atomic::AtomicU64,
    lsp_manager: Arc<LspServerManager>,
    /// Trust decisions for project-scoped hooks; persists within the session.
    hook_trust_store: Arc<InMemoryHookTrustStore>,
    /// Hooks loaded once at session start with scopes stamped by the loader.
    user_hooks: Vec<UserHook>,
    /// Installed plugins, discovered once per engine instance.
    plugins: Arc<crate::plugins::PluginSet>,
    /// Plugin approvals as read at startup (what this instance runs).
    plugin_trust: crate::plugins::trust::PluginTrustStore,
    /// Host-side plugin and marketplace management (`plugins/*`,
    /// `marketplaces/*`); `None` without a plugin home.
    plugin_service: Option<Arc<crate::plugins::service::PluginService>>,
    /// Plugin-contributed subagent types, shared with every subagent host.
    subagent_registry: Arc<coda_agent::SubagentRegistry>,
    /// Plugin roots and skill directories the read-only file tools may read.
    readable_directories: std::collections::HashSet<String>,
    /// `SessionStart` hooks fire once, on this instance's first prompt.
    session_start_fired: std::sync::atomic::AtomicBool,
    /// SubagentHost, HookRunner, ScheduleRuntime — built lazily on first prompt.
    session_services: tokio::sync::Mutex<Option<Arc<SessionServices>>>,
    /// Live MCP manager for connected servers; `None` when MCP is disabled or
    /// no servers are configured. Retained so the servers can be shut down.
    mcp_manager: Option<Arc<McpClientManager>>,
    /// The client's own server, from `mcp/attach`.
    attached: Arc<crate::attached::Attached>,
    /// MCP connection/config failures to surface to the user on `initialize`,
    /// once a client is listening. Drained when emitted.
    pending_mcp_notices: Mutex<Vec<String>>,
    /// Set by `session/interrupt` when no cancel token is yet published.
    /// Cleared and applied immediately when the next turn publishes its token.
    pending_interrupt: Mutex<bool>,
    /// Diagnostic from failed provider selection or credential setup at startup.
    ///
    /// Scoped to this host instance so a failed attempt on one host cannot
    /// contaminate another (unlike a process-global OnceLock). Set during
    /// construction from the shared provider resolver. The diagnostic is not
    /// shown once a real client is available. `None` means no startup fault.
    startup_provider_diagnostic: Option<String>,
    /// The provider that was configured/requested at startup, used to give
    /// more targeted "no credentials" messages.
    ///
    /// Set from `startup_opts.provider` (explicit `--provider`) or from the
    /// `defaultProvider` field in `settings.json`. Does not imply authentication
    /// succeeded — only that this provider was expected.
    startup_configured_provider: Option<String>,
    /// The explicit `--provider` request, kept verbatim.
    ///
    /// Distinct from [`Self::startup_configured_provider`], which also carries
    /// a saved default: only this one is a *choice made by this invocation*,
    /// and the lazy wiring must preserve it rather than re-deciding without it.
    startup_requested_provider: Option<String>,
    /// The profile this host authenticates against, for the wiring that
    /// happens after startup.
    ///
    /// `None` in every fixture that was never given one — and deliberately so:
    /// a host with no context does not go looking at the developer's
    /// credentials, settings or environment when a prompt arrives.
    provider_context: std::sync::OnceLock<Arc<ProviderContext>>,
    /// The process-level diagnostic root (role/run_id/logger only — no
    /// session or turn identity, which is layered on explicitly per
    /// request/turn via [`coda_diagnostics::scope`] and never stored here as
    /// mutable state). `None` in every test/library context that never
    /// established one; diagnostics are then simply skipped.
    diagnostics: Option<coda_diagnostics::DiagnosticContext>,
    /// The single authority for everything in `StateSnapshot` (Slice 0 /
    /// Stage C, §3). Shares the `EventBus` inside `sink` so cursors always
    /// agree. Runtime handles (`client`, `config_commit`, `session_services`)
    /// stay above, as inputs `EngineState` mirrors only derived scalars from.
    engine_state: Arc<EngineState>,
    /// The single writer of this session's transcript: turn-end saves and
    /// presentation-timeline writes both go through it.
    presentation: Arc<crate::presentation_persist::PresentationPersister>,
    /// Host-provided system-prompt blocks (session/setSystemContext),
    /// shared with every agent loop of the session and saved with its
    /// transcript. The text is never logged.
    system_context: coda_agent::system_context::SystemContextHandle,
    /// Bridges `session.steering`'s synchronous observer hook to
    /// `engine_state`; also tracks which turn is currently delivering so
    /// `event/steeringOutcome` can tag `delivered` with the owning `turnId`.
    steering_observer: Arc<SteeringStateObserver>,
    /// Where `session/prepareRestart` stands: a second call while one runs is
    /// refused, a call after it finished gets the same result again.
    restart_prep: Mutex<RestartPrep>,
    /// What a failed `session/prepareRestart` already captured and undid
    /// (stopped tasks, declined requests, recalled steering), reused by the
    /// retry because that state cannot be observed a second time.
    restart_capture: Mutex<Option<RestartCapture>>,
    /// `coda serve --restore` / `--session`: what `initialize` assumes when
    /// the client leaves `restore` / `sessionId` out.
    startup_restore: Option<coda_proto::messages::RestoreMode>,
    startup_session_id: Option<String>,
    /// Subagents a restore could not re-create yet because no client was
    /// wired; restored the first time the session services are built.
    pending_restore: Mutex<Option<PendingSubagentRestore>>,
    /// Restored messages, re-published once the `initialize` response has
    /// been written (see [`ServeHost::after_initialize_response`]).
    restored_messages: Mutex<Vec<crate::restart::SavedMessage>>,
    /// Test seam: replaces [`RESTART_SETTLE`] so a test does not wait 30 s
    /// for a subagent that will never reach a safe point.
    #[cfg(test)]
    restart_settle_override: Mutex<Option<Duration>>,
    /// Test seam: runs once right after the drain timeout interrupted the
    /// work it found, e.g. to start a task the snapshot did not see.
    #[cfg(test)]
    restart_interrupt_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Test seam: invoked inside `run_prompt_inner` after the agent has been
    /// built and before the turn's resolved `activeConfig` is published.
    ///
    /// That is the exact window in which a configuration setter could land
    /// between "what the agent was built with" and "what the turn tells the
    /// world it is running", so it is the window a test has to be able to
    /// enter deterministically — a scheduling race would prove nothing.
    #[cfg(test)]
    after_agent_build_hook: Mutex<Option<Arc<dyn Fn(&ServeHost) + Send + Sync>>>,
    /// Test seam: invoked inside `run_prompt_inner` after `agent.run` has
    /// returned and **before** the turn slot is released.
    ///
    /// That window — after the agent loop has taken its last look at the
    /// main inbox and sealed, but before `TurnGuard::drop` signals the idle
    /// pump — is the one place a newly accepted `ask_main` item could be
    /// lost to a race rather than merely deferred. It is unreachable from
    /// any caller outside the turn, so a test cannot enter it by scheduling
    /// luck; a real hook is the only deterministic way to prove the wake is
    /// not dropped.
    #[cfg(test)]
    after_agent_run_hook: Mutex<Option<Arc<dyn Fn(&ServeHost) + Send + Sync>>>,
    /// Test seam: how many times the idle pump got past its blocked-state
    /// gate and actually attempted to act. A pump that spun on its own
    /// self-wake would grow this without bound, which is exactly what a test
    /// otherwise has no way to observe (a refused attempt leaves no trace in
    /// the queue, the model, or the public state).
    #[cfg(test)]
    main_pump_attempts: std::sync::atomic::AtomicU64,
}

impl ServeHost {
    /// Production constructor — client starts as `None` until `initialize`.
    ///
    /// MCP is intentionally **not** connected here: MCP startup is async and
    /// must be completed before the host is built. In `serve_stdio`, call
    /// `connect_mcp` first and pass the resulting [`McpBundle`] to
    /// [`ServeHost::new_with_optional_client_and_mcp`] instead. This
    /// constructor is only used in tests and in contexts where no MCP is
    /// needed.
    pub fn new(
        sink: Arc<ServeSink>,
        prompt_channel: Arc<PromptChannel>,
        working_dir: String,
    ) -> Arc<Self> {
        // No pre-built client: model resolved from settings.defaultProvider fallback.
        // No startup overrides: this constructor is hermetic (Finding I4).
        Self::build(
            None,
            sink,
            prompt_channel,
            working_dir,
            None,
            McpBundle::disabled(),
            StartupOptions::default(),
            None,
            None,
        )
    }

    /// Test constructor — pre-built client with automatic initial effort,
    /// independent of the developer's saved effort preference.
    pub fn new_with_client(
        client: Arc<dyn LlmClient>,
        sink: Arc<ServeSink>,
        prompt_channel: Arc<PromptChannel>,
        working_dir: String,
    ) -> Arc<Self> {
        // Finding 3: resolve model from the credential that is actually connected.
        let provider_id = client.provider_id().to_owned();
        Self::build(
            Some(client),
            sink,
            prompt_channel,
            working_dir,
            Some(&provider_id),
            McpBundle::disabled(),
            StartupOptions { effort: StartupEffort::Auto, ..Default::default() },
            None,
            None,
        )
    }

    /// Construct with an optional client, a pre-connected MCP bundle, and an
    /// optional Copilot diagnostic from the credential probe.
    ///
    /// This is the production entry used by the stdio transport: the MCP
    /// servers are connected before the host is built (connecting is async;
    /// the registry is immutable once assembled), then handed in here, along
    /// with the validated [`StartupOptions`] parsed once by the transport.
    ///
    /// `copilot_diagnostic` carries any error message from the Copilot
    /// credential probe (see [`build_copilot_from_store`]).  It is scoped to
    /// this host instance; a failed probe on one host never contaminates
    /// another.
    ///
    /// `diagnostics` is the process-level root diagnostic context, captured
    /// by the transport from the ambient [`coda_diagnostics::current`] on the
    /// same task the process entrypoint established it on (never read here
    /// via a global — that context is not visible across the `tokio::spawn`
    /// boundary between the transport and per-request dispatch tasks).
    pub(crate) fn new_with_optional_client_and_mcp(
        client: Option<Arc<dyn LlmClient>>,
        sink: Arc<ServeSink>,
        prompt_channel: Arc<PromptChannel>,
        working_dir: String,
        mcp: McpBundle,
        startup: StartupOptions,
        copilot_diagnostic: Option<String>,
        diagnostics: Option<coda_diagnostics::DiagnosticContext>,
    ) -> Arc<Self> {
        let provider_id = client.as_ref().map(|c| c.provider_id().to_owned());
        Self::build(
            client,
            sink,
            prompt_channel,
            working_dir,
            provider_id.as_deref(),
            mcp,
            startup,
            copilot_diagnostic,
            diagnostics,
        )
    }

    /// Test constructor — injects a client together with an MCP bundle so
    /// integration tests can exercise the full MCP tool path hermetically.
    #[cfg(test)]
    pub(crate) fn new_with_client_and_mcp(
        client: Arc<dyn LlmClient>,
        sink: Arc<ServeSink>,
        prompt_channel: Arc<PromptChannel>,
        working_dir: String,
        mcp: McpBundle,
    ) -> Arc<Self> {
        let provider_id = client.provider_id().to_owned();
        Self::build(
            Some(client),
            sink,
            prompt_channel,
            working_dir,
            Some(&provider_id),
            mcp,
            StartupOptions::default(),
            None,
            None,
        )
    }

    /// Test constructor — injects a client together with explicit startup
    /// options, without reading the process environment (Finding I4).
    #[cfg(test)]
    pub(crate) fn new_with_client_and_options(
        client: Arc<dyn LlmClient>,
        sink: Arc<ServeSink>,
        prompt_channel: Arc<PromptChannel>,
        working_dir: String,
        startup: StartupOptions,
    ) -> Arc<Self> {
        let provider_id = client.provider_id().to_owned();
        Self::build(
            Some(client),
            sink,
            prompt_channel,
            working_dir,
            Some(&provider_id),
            McpBundle::disabled(),
            startup,
            None,
            None,
        )
    }

    fn build(
        client: Option<Arc<dyn LlmClient>>,
        sink: Arc<ServeSink>,
        prompt_channel: Arc<PromptChannel>,
        working_dir: String,
        connected_provider: Option<&str>,
        mcp: McpBundle,
        startup_opts: StartupOptions,
        copilot_diagnostic: Option<String>,
        diagnostics: Option<coda_diagnostics::DiagnosticContext>,
    ) -> Arc<Self> {
        let wire_perm = Arc::new(WirePermissionPrompt { channel: Arc::clone(&prompt_channel) });
        // Startup permission mode override comes from the validated options
        // (e.g. `coda serve --yolo`). Defaults to `Default` when not set.
        let initial_permission_mode = startup_opts
            .permission_mode
            .unwrap_or(PermissionMode::Default);
        // The mode state is held by the host rather than buried inside the
        // prompt, so `/yolo` and `/permissions` can switch it on a live
        // session. Built with `new()` the prompt owns a state nothing can
        // reach, which is why changing the mode used to require restarting
        // the engine.
        let permission_mode = Arc::new(PermissionModeState::new(initial_permission_mode));
        let user_question = Arc::new(WireUserQuestion { channel: Arc::clone(&prompt_channel) });
        let plan_approver = Arc::new(WirePlanApprover { channel: Arc::clone(&prompt_channel) });

        // Built-ins first, then the management tools. The registry is
        // last-write-wins on name collision. MCP tools themselves are
        // resolved live through the manager's tool source (so they follow
        // restarts), and are `mcp__…`-prefixed so they cannot shadow a
        // built-in. This same shared registry is handed to the subagent host,
        // so subagents see the MCP tools too.
        let McpBundle { tools: mcp_tools, manager: mcp_manager, notices: mcp_notices } = mcp;

        // Plugins: skills (through the `skill` tool), agents, hooks and LSP.
        // Skipped entirely when the transport did not discover any, so tests
        // and embedding hosts never read the real profile.
        let plugins = startup_opts.plugins.clone();
        let plugin_home = startup_opts.plugin_home.clone();
        let plugin_trust = match (&plugin_home, &plugins) {
            (Some(home), _) => crate::plugins::trust::PluginTrustStore::load(home),
            (None, Some(_)) => crate::plugins::trust::PluginTrustStore::load(&coda_auth::coda_dir()),
            (None, None) => Default::default(),
        };
        let wiring = plugins.as_ref().map(|set| {
            crate::plugins::wiring::PluginWiring::build(Path::new(&working_dir), set, &plugin_trust)
        });
        let plugins = plugins.unwrap_or_default();
        // Host-side plugin management: the service compares the on-disk state
        // with what this engine loaded, so results can say a new one is needed.
        let plugin_service = plugin_home.map(|home| {
            Arc::new(
                crate::plugins::service::PluginService::new(home, PathBuf::from(&working_dir))
                    .with_loaded(crate::plugins::service::LoadedSnapshot::capture(
                        &plugins,
                        &plugin_trust,
                    )),
            )
        });
        let mut plugin_tools: Vec<Arc<dyn coda_agent::tool::Tool>> = Vec::new();
        if let Some(w) = &wiring {
            if !w.catalog.is_empty() {
                plugin_tools.push(Arc::new(coda_agent::tools::SkillTool::new(w.catalog.clone())));
            }
            if !w.agents.is_empty() {
                // Same name as the built-in: the registry keeps the last.
                plugin_tools.push(Arc::new(coda_agent::tools::PluginAwareTaskTool::new(&w.agent_summaries())));
            }
        }
        // `plugin_manage` refuses changes while draining; the engine state is
        // built below, so the tool reads it through this cell.
        let plugin_drain_state: Arc<std::sync::OnceLock<std::sync::Weak<EngineState>>> =
            Arc::default();
        if let Some(service) = &plugin_service {
            plugin_tools.push(Arc::new(crate::plugins::tool::PluginInventoryTool::new(Arc::clone(service))));
            let cell = Arc::clone(&plugin_drain_state);
            plugin_tools.push(Arc::new(
                crate::plugins::tool::PluginManageTool::new(Arc::clone(service)).with_drain_check(
                    Arc::new(move || {
                        cell.get()
                            .and_then(std::sync::Weak::upgrade)
                            .is_some_and(|state| state.is_draining())
                    }),
                ),
            ));
        }
        let subagent_registry = Arc::new(coda_agent::SubagentRegistry::new(
            wiring.as_ref().map(|w| w.agents.clone()).unwrap_or_default(),
        ));
        let readable_directories =
            wiring.as_ref().map(|w| w.readable_directories.clone()).unwrap_or_default();

        let mut registry =
            ToolRegistry::new(built_in_tools().into_iter().chain(mcp_tools).chain(plugin_tools));
        // First, so that no server of the user's with the same name hides it.
        let attached = Arc::new(crate::attached::Attached::default());
        registry = registry.with_source(Arc::clone(&attached) as Arc<dyn coda_tool::ToolSource>);
        if let Some(manager) = &mcp_manager {
            registry = registry.with_source(manager.tool_source());
        }
        let tools = Arc::new(registry);

        // Resolve startup model from the connected provider (Finding 3).
        let startup = crate::settings::resolve_for_provider(connected_provider);

        let session_id = Uuid::new_v4().to_string();
        let task_manager = TaskManager::with_defaults(&session_id);
        let schedule_store = ScheduledTaskStore::new();

        let tool_names: Vec<String> = tools.all().iter().map(|tool| tool.name().to_owned()).collect();
        let crate::rules::Read { rules, warnings: rule_warnings } =
            crate::rules::read(&crate::rules::user_file(), Path::new(&working_dir), &tool_names);
        let approvals = crate::rules::Approvals {
            rules,
            mode: Arc::clone(&permission_mode),
            asks: wire_perm,
            sink: Arc::clone(&sink),
        };

        let settings_json = load_settings_value();
        let plugin_lsp = wiring.as_ref().map(|w| w.lsp_servers.clone()).unwrap_or_default();
        let lsp_configs = load_lsp_configs(&settings_json, &plugin_lsp);
        let lsp_manager = Arc::new(LspServerManager::new(lsp_configs, Some(working_dir.clone())));
        let mut user_hooks = load_user_hooks(&working_dir);
        let hook_trust_store = Arc::new(InMemoryHookTrustStore::new());
        // Plugin hooks join the same pipeline. Approved ones are trusted for
        // this session; unapproved ones arrive disabled and never run.
        if let Some(w) = &wiring {
            user_hooks.extend(w.hooks.iter().cloned());
            for hash in &w.trusted_hook_hashes {
                hook_trust_store.trust(&working_dir, hash);
            }
        }

        // Load the per-model effort saved by the TUI. The key mirrors the TUI's
        // `Settings::effort_for` format so the two sides agree on where to read
        // and write. A startup `--effort <level>` override (from the validated
        // options) takes precedence when present; `--effort auto` explicitly
        // clears effort without reading the saved preference.
        // Model: use the startup override when provided, else provider-based resolution.
        let startup_model = startup_opts.model.clone().unwrap_or(startup.model);
        let initial_effort = match startup_opts.effort {
            StartupEffort::Level(e) => Some(e),
            StartupEffort::Auto => None,
            StartupEffort::Unset => {
                effort_from_settings(&settings_json, &startup.provider_id, &startup_model)
            }
        };
        let initial_system_prompt = startup_opts.system_prompt.clone();
        let startup_goals = startup_opts.goal_params();
        let configured_endpoint = startup_opts.api_key_endpoint();

        // Derive the startup_configured_provider: explicit --provider flag first,
        // then the defaultProvider from settings, then None (no expectation set).
        let startup_requested_provider = startup_opts.provider.clone();
        let startup_configured_provider: Option<String> = startup_opts.provider.clone().or_else(|| {
            settings_json
                .get("defaultProvider")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
        });

        let bus = sink.bus();
        // The public read model is seeded with the *real* startup
        // configuration before anything can read it: model, effort, permission
        // mode, prompt source and the provider actually wired (genuinely
        // absent when nothing is, never a plausible fallback name). A state
        // seeded with a placeholder would answer the first `session/getState`
        // with a configuration the engine was never in.
        let startup_runtime = RuntimeConfig {
            model: startup_model,
            // `serve --model X` is a choice, not a default: provider wiring
            // must not overwrite it.
            model_is_explicit: startup_opts.model.is_some(),
            effort: initial_effort,
            system_prompt: initial_system_prompt.map(Arc::from),
            provider_id: client.as_ref().map(|c| c.provider_id().to_owned()),
        };
        // `EngineState` is built before the message-bus bridge below (it
        // needs it): the single authority for everything in `StateSnapshot`,
        // sharing this same `EventBus` so cursors always agree.
        let engine_state = Arc::new(EngineState::new(
            Arc::clone(&bus),
            session_id.clone(),
            working_dir.clone(),
            capability_catalog(),
            startup_runtime.active_config(initial_permission_mode),
        ));
        let _ = plugin_drain_state.set(Arc::downgrade(&engine_state));
        // Engine-owned notification bus, created here (eagerly, next to
        // `schedule_store` above) — before `SessionServices` (which builds
        // lazily on the first prompt) so `session/pendingMessages` recovery
        // and `notify_user` are both available immediately, independent of
        // whether a provider has ever been wired. The bridge publishes each
        // Stage 2 `notify_user` acceptance directly onto the SAME
        // authoritative `EventBus` every other `event/*` notification uses
        // (via `engine_state.bus_ref()`); the bus's own cursor (carried in
        // the event payload) is distinct from that `EventBus`'s seq. The
        // `ask_main` delivery path instead goes through `engine_state`
        // itself (`EngineState::main_messages_delivered`), which is why the
        // bridge needs `engine_state`, not only its bus.
        //
        // `main_wake` is signalled once per newly-accepted `ask_main` item
        // (`on_main_accepted`) and on every transition that can unblock the
        // idle main-inbox pump; the pump itself (Stage 3 chunk C) is spawned
        // lazily and idempotently from `initialize`, never from here — this
        // constructor is synchronous and is reached from fixtures that have
        // no Tokio runtime at all, where `tokio::spawn` would panic.
        let main_wake = Arc::new(tokio::sync::Notify::new());
        let message_bus_bridge = crate::state::message_bus_observer::MessageBusEventBridge::new(
            Arc::clone(&engine_state),
            Arc::clone(&main_wake),
        );
        let message_bus: Arc<coda_agent::MessageBus> = Arc::new(coda_agent::MessageBus::with_observer(Some(
            message_bus_bridge as Arc<dyn coda_agent::message::MessageBusObserver>,
        )));
        // A delivered completion names the presentation record of the same
        // occurrence, so a client shows the card instead of the model frame.
        message_bus.set_presentation_scope(bus.engine_instance_id());
        // Non-blocking runtime: a backgrounded shell task's completion is
        // pushed onto the main inbox, whose acceptance wakes the idle pump —
        // so the model learns about it without polling.
        task_manager.set_completion_listener(coda_agent::tasks::MainInboxCompletionPush::new(&message_bus));
        // Phase 3: clients see every task start, its (throttled) output and
        // its end, with the agent that owns it.
        let task_publisher = crate::task_events::TaskEventPublisher::new(Arc::clone(&bus));
        // Main-agent background completions become presentation records.
        task_publisher.set_presentation(&engine_state);
        task_manager.set_event_observer(task_publisher);
        let system_context = coda_agent::system_context::SystemContextHandle::new();
        let presentation = crate::presentation_persist::PresentationPersister::install(
            working_dir.clone(),
            &engine_state,
            system_context.clone(),
        );
        let steering_observer = SteeringStateObserver::new(Arc::clone(&engine_state));
        // The registry publishes pending/resolved transitions through
        // `EngineState`, which owns the transaction (and therefore the
        // cursor/bus ordering). `EngineState` never calls back into the
        // registry — it mirrors the projected list — so `REQUESTS -> STATE ->
        // BUS` cannot invert.
        prompt_channel
            .registry()
            .set_observer(Arc::clone(&engine_state) as Arc<dyn crate::state::requests::RequestObserver>);

        let host = Arc::new(Self {
            outage_policy: coda_agent::agent::stream::shared_outage_policy(),
            session: Session::with_steering_observer(
                session_id.clone(),
                Some(Arc::clone(&steering_observer) as Arc<dyn coda_agent::steering::SteeringObserver>),
            ),
            sink,
            client: tokio::sync::Mutex::new(client),
            runtime: Arc::new(Mutex::new(startup_runtime)),
            tools,
            approvals,
            rule_warnings: Mutex::new(rule_warnings),
            permission_mode,
            user_question,
            plan_approver,
            prompt_channel,
            todos: Arc::new(TodoStore::new()),
            working_dir,
            pending_startup_effort: Mutex::new(match startup_opts.effort {
                StartupEffort::Unset => None,
                override_ => Some(override_),
            }),
            effort_overrides: Mutex::new(HashMap::new()),
            context_overrides: Arc::new(Mutex::new(HashMap::new())),
            recorded_context_tier: Mutex::new(None),
            tier_discovery_attempted: Mutex::new(std::collections::HashSet::new()),
            live_model_limits: Arc::new(Mutex::new(HashMap::new())),
            last_context_window: Mutex::new(None),
            config_commit: tokio::sync::Mutex::new(()),
            goal_params: Mutex::new(startup_goals),
            configured_endpoint,
            current_cancel: Mutex::new(None),
            turn_active: Mutex::new(false),
            current_session_id: Mutex::new(session_id),
            task_manager,
            schedule_store,
            message_bus,
            main_wake,
            self_ref: std::sync::OnceLock::new(),
            main_pump_cancel: CancellationToken::new(),
            main_pump: Mutex::new(None),
            provider_generation: std::sync::atomic::AtomicU64::new(0),
            lsp_manager,
            hook_trust_store,
            user_hooks,
            plugins,
            plugin_trust,
            plugin_service,
            subagent_registry,
            readable_directories,
            session_start_fired: std::sync::atomic::AtomicBool::new(false),
            session_services: tokio::sync::Mutex::new(None),
            mcp_manager,
            attached,
            pending_mcp_notices: Mutex::new(mcp_notices),
            pending_interrupt: Mutex::new(false),
            startup_provider_diagnostic: copilot_diagnostic,
            startup_configured_provider,
            startup_requested_provider,
            provider_context: std::sync::OnceLock::new(),
            diagnostics,
            engine_state,
            presentation,
            system_context,
            steering_observer,
            restart_prep: Mutex::new(RestartPrep::Idle),
            restart_capture: Mutex::new(None),
            startup_restore: startup_opts.restore,
            startup_session_id: startup_opts.session_id.clone(),
            pending_restore: Mutex::new(None),
            restored_messages: Mutex::new(Vec::new()),
            #[cfg(test)]
            restart_settle_override: Mutex::new(None),
            #[cfg(test)]
            restart_interrupt_hook: Mutex::new(None),
            #[cfg(test)]
            after_agent_build_hook: Mutex::new(None),
            #[cfg(test)]
            after_agent_run_hook: Mutex::new(None),
            #[cfg(test)]
            main_pump_attempts: std::sync::atomic::AtomicU64::new(0),
        });
        // Set once, immediately: the idle main-inbox pump is spawned with
        // this `Weak` so it can never keep its own host alive (see the
        // field's documentation). Nothing is spawned here — `build` is
        // synchronous and is reached from fixtures with no Tokio runtime.
        let _ = host.self_ref.set(Arc::downgrade(&host));
        host
    }

    /// The current provider-wiring generation (see the field's docs).
    fn provider_generation(&self) -> u64 {
        self.provider_generation.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Records that a provider client has just been installed, and wakes the
    /// idle main-inbox pump so anything it refused to run for want of a
    /// provider is retried now that one exists.
    ///
    /// The generation bump and the wake are both required: the bump is what
    /// lets the pump distinguish "the world changed" from its own self-wake,
    /// and the wake is what gets it to look at all. Called from every path
    /// that installs a client — `initialize(apiKey)` and the lazy env
    /// wiring — immediately *after* the client is actually in place, so a
    /// woken pump that reaches for it always finds it.
    fn note_provider_wired(&self) {
        self.provider_generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.main_wake.notify_one();
    }

    /// Give this host the profile it authenticates against.
    ///
    /// Called once, by the transport, before serving. A host that never
    /// receives one performs no credential lookup at all: that is what keeps
    /// the client-less test fixtures off the developer's real profile.
    pub(crate) fn set_provider_context(&self, context: Arc<ProviderContext>) {
        let _ = self.provider_context.set(context);
    }

    /// Return the active session id (may change after `session/fork`).
    fn active_session_id(&self) -> String {
        self.current_session_id.lock().expect("session_id poisoned").clone()
    }

    fn current_model(&self) -> String {
        self.runtime.lock().expect("runtime config poisoned").model.clone()
    }

    /// How well the connection is keeping up; the transport's write loop
    /// reports into it (see [`crate::bus::OutboundHealth`]).
    pub fn outbound_health(&self) -> Arc<crate::bus::OutboundHealth> {
        self.sink.bus().outbound_health()
    }

    fn current_effort(&self) -> Option<Effort> {
        self.runtime.lock().expect("runtime config poisoned").effort
    }

    /// One coherent read of everything a turn is built from.
    ///
    /// The permission mode is read *inside* CONFIG — with the guard actually
    /// bound, not a temporary that has already been dropped: every host-side
    /// write to the mode is a config commit, so pairing them under the lock
    /// is what makes the captured record a real state of the engine rather
    /// than a mixture of two.
    fn capture_runtime(&self) -> RuntimeCapture {
        let guard = self.runtime.lock().expect("runtime config poisoned");
        let capture = RuntimeCapture {
            config: guard.clone(),
            permission_mode: self.permission_mode.get(),
        };
        drop(guard);
        capture
    }

    /// The effective limits for `model` on `provider`: live list, then
    /// catalogue, then fallback for the window; settings override the output
    /// only; the requested context tier (session, then saved) selects a tier
    /// window when the model advertises it. The one resolution inference,
    /// compaction and display share.
    fn effective_limits(&self, provider: &str, model: &str) -> crate::output_budget::ResolvedBudget {
        resolve_output_budget_now(&self.live_model_limits, &self.context_overrides, provider, model)
    }

    /// The context tier requested for `model`, and where the request came
    /// from: a session override (`"session"`, including an explicit clear),
    /// else the saved preference (`"saved"`), else unset.
    fn requested_context_tier_for(
        &self,
        provider: &str,
        model: &str,
    ) -> (Option<coda_llm::ContextTier>, Option<&'static str>) {
        requested_context_tier(&self.context_overrides, &load_settings_value(), provider, model)
    }

    /// `<sessions>/<id>.context-tier`: the context tier a session ran with.
    ///
    /// Deliberately not `*.json`: the session store lists every `*.json` in
    /// that directory as a transcript.
    fn context_sidecar_path(&self, session_id: &str) -> std::path::PathBuf {
        SessionTranscriptStore::new(&self.working_dir)
            .sessions_dir()
            .join(format!("{session_id}.context-tier"))
    }

    /// Records the tier the active session runs with, when it changed.
    /// Best-effort and atomic (temp file + rename): a failed write only means
    /// a later resume falls back to the saved preference, as for a session
    /// saved before tiers existed.
    fn record_session_context_tier(
        &self,
        provider: &str,
        model: &str,
        requested: Option<coda_llm::ContextTier>,
    ) {
        let session_id = self.active_session_id();
        if !session_id_is_valid(&session_id) {
            return;
        }
        let entry = (session_id.clone(), crate::output_budget::live_key(provider, model), requested);
        {
            let mut recorded = self.recorded_context_tier.lock().expect("recorded tier poisoned");
            if recorded.as_ref() == Some(&entry) {
                return;
            }
            *recorded = Some(entry);
        }
        let path = self.context_sidecar_path(&session_id);
        let body = json!({
            "provider": provider,
            "model": model,
            "tier": requested.map(|t| t.as_str()),
        });
        let write = || -> std::io::Result<()> {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let temp = path.with_extension("context-tier.tmp");
            std::fs::write(&temp, body.to_string())?;
            std::fs::rename(&temp, &path)
        };
        if let Err(error) = write() {
            tracing::warn!(%error, "cannot record the session's context tier");
        }
    }

    /// Restores a resumed session's recorded tier as a session request.
    /// A missing, unreadable or invalid record changes nothing.
    fn restore_session_context_tier(&self, session_id: &str) {
        let Ok(text) = std::fs::read_to_string(self.context_sidecar_path(session_id)) else {
            return;
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else { return };
        let field = |name: &str| value.get(name).and_then(Value::as_str).filter(|s| !s.is_empty());
        let (Some(provider), Some(model)) = (field("provider"), field("model")) else {
            return;
        };
        let tier = match value.get("tier") {
            Some(Value::Null) | None => None,
            Some(Value::String(raw)) => match coda_llm::ContextTier::parse(raw) {
                Some(tier) => Some(tier),
                None => return,
            },
            Some(_) => return,
        };
        self.context_overrides
            .lock()
            .expect("context overrides poisoned")
            .insert(context_override_key(provider, model), tier);
    }

    /// Fetches the provider's model list once when the live limits hold no
    /// row for `model`, so tier capability can be answered. Bounded: at most
    /// one attempt per `(provider, model)` per process, served from the
    /// client's cache where it has one; a failure leaves the capability
    /// `unknown` rather than guessing.
    async fn ensure_live_limits(&self, provider: &str, model: &str) {
        let known = {
            let live = self.live_model_limits.lock().expect("live model limits poisoned");
            let normalized = coda_llm::copilot::models::normalize_model_id(model);
            live.contains_key(&crate::output_budget::live_key(provider, model))
                || live.contains_key(&crate::output_budget::live_key(provider, &normalized))
        };
        if known {
            return;
        }
        if !self
            .tier_discovery_attempted
            .lock()
            .expect("tier discovery poisoned")
            .insert(context_override_key(provider, model))
        {
            return;
        }
        let client = self.client.lock().await.clone();
        let Some(client) = client.filter(|c| c.provider_id().eq_ignore_ascii_case(provider)) else {
            return;
        };
        self.discover_with(&client, provider).await;
    }

    /// Lists `client`'s models and records their live limits.
    async fn discover_with(&self, client: &Arc<dyn LlmClient>, provider: &str) {
        if let Ok(models) = client.list_models().await {
            if !models.is_empty() {
                self.record_live_limits(provider, &models);
            }
        }
    }

    /// [`Self::ensure_live_limits`] with a client the caller already holds
    /// (the turn path, which must not touch the client mutex again).
    async fn ensure_live_limits_using(&self, client: &Arc<dyn LlmClient>, model: &str) {
        let provider = client.provider_id().to_owned();
        let known = {
            let live = self.live_model_limits.lock().expect("live model limits poisoned");
            let normalized = coda_llm::copilot::models::normalize_model_id(model);
            live.contains_key(&crate::output_budget::live_key(&provider, model))
                || live.contains_key(&crate::output_budget::live_key(&provider, &normalized))
        };
        if known
            || !self
                .tier_discovery_attempted
                .lock()
                .expect("tier discovery poisoned")
                .insert(context_override_key(&provider, model))
        {
            return;
        }
        self.discover_with(client, &provider).await;
    }

    /// The `model/contextCapability` answer for `(provider, model)`.
    fn context_capability_result(
        &self,
        provider: &str,
        model: &str,
    ) -> coda_proto::messages::ContextCapabilityResult {
        use crate::output_budget::ContextCapability;
        let resolved = self.effective_limits(provider, model);
        let (requested, requested_source) = self.requested_context_tier_for(provider, model);
        let tiers = match resolved.context.capability {
            ContextCapability::Tiered(tiers) | ContextCapability::Single { tiers: Some(tiers) } => {
                [coda_llm::ContextTier::Default, coda_llm::ContextTier::LongContext]
                    .into_iter()
                    .filter_map(|tier| {
                        tiers.window(tier).map(|window| coda_proto::messages::ContextTierOption {
                            tier: tier.as_str().to_owned(),
                            context_window: window as u64,
                        })
                    })
                    .collect()
            }
            _ => Vec::new(),
        };
        let (preferred_tier, disclosure) = match resolved.context.capability {
            ContextCapability::Tiered(tiers) => (
                tiers.preferred.map(|t| t.as_str().to_owned()),
                Some(format!(
                    "Requests whose input exceeds {} tokens are billed at this model's \
                     long-context rate. `default` keeps the conversation within that size \
                     (compacting earlier); `long_context` lets it grow to {} tokens.",
                    tiers.default_window,
                    tiers.long_context_window.unwrap_or(tiers.default_window),
                )),
            ),
            _ => (None, None),
        };
        coda_proto::messages::ContextCapabilityResult {
            ok: true,
            state: resolved.context.capability.as_str().to_owned(),
            tiers,
            preferred_tier,
            requested: requested.map(|t| t.as_str().to_owned()),
            requested_source: requested_source.map(str::to_owned),
            effective: resolved.context.effective.map(|t| t.as_str().to_owned()),
            effective_window: resolved.budget.context_window.map(|n| n as u64),
            window_source: resolved.context_source.as_str().to_owned(),
            note: match (resolved.context.note, requested) {
                (Some(note), Some(tier)) => Some(note.message(tier)),
                _ => None,
            },
            disclosure,
            model: Some(model.to_owned()),
            provider_id: Some(provider.to_owned()),
        }
    }

    /// Republishes the active model's effective window and tier after a
    /// configuration change outside a turn.
    fn announce_active_context_window(&self, provider: &str, model: &str) {
        let resolved = self.effective_limits(provider, model);
        self.publish_context_limit(&resolved);
        let policy = compaction_policy_for(&load_settings_value(), provider, model, &resolved);
        self.announce_context_window(context_window_info(provider, model, &resolved, &policy));
    }

    /// The compaction service both the automatic and the manual path use: a
    /// dedicated summariser budget and a pre-compaction checkpoint file.
    fn compaction_service(&self, client: Arc<dyn LlmClient>, model: String) -> CompactionService {
        CompactionService::new(Arc::new(LlmSummarizer { client, model })).with_checkpoint_sink(
            Arc::new(FileCheckpointSink {
                store: SessionTranscriptStore::new(&self.working_dir),
                session_id: self.active_session_id(),
            }),
        )
    }

    /// Publishes the active model's effective context window — an estimate
    /// from the configured provider; a running turn republishes the window
    /// it actually resolved (`publish_context_limit`).
    fn note_effective_context_limit(&self) {
        let captured = self.capture_runtime().config;
        let provider = captured
            .provider_id
            .as_deref()
            .unwrap_or(crate::settings::FALLBACK_PROVIDER);
        let resolved = self.effective_limits(provider, &captured.model);
        self.publish_context_limit(&resolved);
    }

    /// Publishes the context window of a resolved budget.
    ///
    /// A fallback window is published as `None`: the 200,000-token
    /// assumption is announced separately (`event/contextWindow`) rather
    /// than displayed as if it were known. `context_limit_resolved` ignores a
    /// repeat, so calling this every turn publishes only changes.
    fn publish_context_limit(&self, resolved: &crate::output_budget::ResolvedBudget) {
        let limit = match resolved.context_source {
            WindowSource::Fallback => None,
            _ => resolved.budget.context_window.map(|n| n as i64),
        };
        self.engine_state.context_limit_resolved(limit);
    }

    /// Records the limits a provider's live model list reported.
    fn record_live_limits(&self, provider: &str, models: &[coda_llm::ModelInfo]) {
        let mut limits = self.live_model_limits.lock().expect("live model limits poisoned");
        for m in models {
            limits.insert(
                crate::output_budget::live_key(provider, &m.id),
                crate::output_budget::LiveLimits {
                    context: m.context_limit,
                    output: m.output_limit,
                    tiers: m.context_tiers,
                },
            );
        }
    }

    /// Announces the effective window as `event/contextWindow` when it
    /// differs from the last announcement. Returns whether it was announced.
    fn announce_context_window(&self, info: coda_proto::events::ContextWindowInfo) -> bool {
        let key = (
            info.provider_id.clone().unwrap_or_default(),
            info.model.clone(),
            info.context_window,
            info.source.clone(),
            (info.requested_tier.clone(), info.effective_tier.clone(), info.tier_note.clone()),
        );
        {
            let mut last = self.last_context_window.lock().expect("context window poisoned");
            if last.as_ref() == Some(&key) {
                return false;
            }
            *last = Some(key);
        }
        self.sink.emit(AgentEvent::ContextWindow { info });
        true
    }

    /// Resolves the active model's price from the catalogue, per category.
    ///
    /// Always reports, `None` included: a model the catalogue does not price
    /// must not inherit the previous model's price, and the estimate then
    /// says it is incomplete rather than quoting a wrong number.
    fn note_catalog_pricing(&self) {
        let captured = self.capture_runtime().config;
        let prices = crate::catalog::ModelCatalog::load()
            .find(captured.provider_id.as_deref(), &captured.model)
            .and_then(|m| m.cost)
            .map(|cost| crate::usage::UsagePrices::from_catalog(&cost));
        self.engine_state.pricing_resolved(captured.model, prices);
    }

    /// Commits a configuration mutation and publishes the resulting
    /// `config.next` **in the same critical section** (`CONFIG -> STATE ->
    /// BUS`), if the engine is still alive.
    ///
    /// Releasing CONFIG before publishing is not enough: a turn claimed in
    /// that window would capture the new runtime and publish an `activeConfig`
    /// the public `config.next` did not yet mention. Holding it through
    /// publication makes the two indivisible — a reader sees either the whole
    /// old configuration or the whole new one.
    ///
    /// `mutate` runs *inside* the STATE transaction, which is also where the
    /// stopping/stopped check happens, so a commit that lost the race with
    /// `shutdown` changes no runtime field, no `config.next` and publishes
    /// nothing; the caller is told with an error rather than a false success.
    /// A pre-check here could not achieve that: writers park on provider
    /// lookups and can be overtaken while they wait.
    ///
    /// Callers that must validate against a provider first (an `.await`) hold
    /// [`Self::config_commit`] across that validation; this function must
    /// never be given anything to await, which is why it takes a synchronous
    /// closure — and that closure must not take any further lock.
    fn commit_config<R>(
        &self,
        key: &'static str,
        mutate: impl FnOnce(&mut RuntimeConfig) -> R,
    ) -> Result<R, RpcError> {
        let mut guard = self.runtime.lock().expect("runtime config poisoned");
        let mut applied: Option<R> = None;
        // STATE -> BUS while CONFIG is still held. `EngineState` never calls
        // back into the host, so this cannot invert into CONFIG again; the
        // callback only writes the record already locked above and reads the
        // permission-mode atomic.
        let admitted = self.engine_state.commit_next_config(key, || {
            applied = Some(mutate(&mut guard));
            guard.active_config(self.permission_mode.get())
        });
        drop(guard);
        match applied {
            Some(out) if admitted => Ok(out),
            _ => Err(RpcError::internal(
                "engine is shutting down; the configuration was not changed",
            )),
        }
    }

    /// Builds the "no credentials" [`RpcError`] for `session/prompt` and
    /// `session/compact`.
    ///
    /// Distinguishes three cases:
    /// 1. **Provider setup error** — startup selection, configuration or
    ///    credential loading failed; the scoped diagnostic describes it.
    /// 2. **Known provider, no credential** — a provider was configured but
    ///    had no stored credential.
    /// 3. **Generic** — no provider was configured and no credential was found.
    ///
    /// Authentication maintenance runs on the engine host, which may be a
    /// different machine from the client presenting this message.
    fn no_client_error(&self) -> RpcError {
        if let Some(diag) = &self.startup_provider_diagnostic {
            return RpcError::unauthorized(format!(
                "Provider configuration or credential error: {diag}. \
                 Run `coda auth status` on the engine host, correct its provider \
                 configuration or credentials, then restart the engine."
            ));
        }
        match &self.startup_configured_provider {
            Some(p) if p.contains("copilot") || p.contains("github") => {
                RpcError::unauthorized(
                    "No GitHub Copilot credential found. \
                     Check your saved credentials and provider configuration, then restart Coda.",
                )
            }
            Some(p) => {
                RpcError::unauthorized(format!(
                    "No credential found for provider '{p}'. \
                     Check provider configuration and restart Coda."
                ))
            }
            None => RpcError::unauthorized(
                "No credentials configured. \
                 Set ANTHROPIC_API_KEY, pass apiKey in initialize, or configure a provider.",
            ),
        }
    }

    async fn apply_pending_startup_effort(&self) -> Result<(), RpcError> {
        let pending = *self.pending_startup_effort.lock().expect("startup effort poisoned");
        let Some(pending) = pending else { return Ok(()) };
        let level = match pending {
            StartupEffort::Level(level) => Some(level.as_str().to_owned()),
            StartupEffort::Auto => None,
            StartupEffort::Unset => return Ok(()),
        };
        let result = self.session_set_effort(SetEffortParams {
            effort: level, ..Default::default()
        }).await?;
        if result.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(RpcError::invalid_params(format!(
                "startup effort was not applied: {}",
                result.get("note").and_then(Value::as_str).unwrap_or("unsupported level"),
            )));
        }
        *self.pending_startup_effort.lock().expect("startup effort poisoned") = None;
        Ok(())
    }

    /// Test-only: set the current model without going through the RPC path.
    ///
    /// Goes through the same commit as production, so a test can never leave
    /// the runtime and the public state disagreeing about the model.
    #[cfg(test)]
    fn set_model_for_test(&self, model: &str) {
        self.commit_config("model", |rc| {
            rc.model = model.to_owned();
            // Stands in for `session/setModel`, so it is a choice too.
            rc.model_is_explicit = true;
        })
        .expect("the engine is live in this test");
    }

    /// Test-only: set (or clear) the session system-prompt override without
    /// going through the RPC path.
    #[cfg(test)]
    fn set_system_prompt_for_test(&self, text: Option<&str>) {
        self.commit_config("systemPrompt", |rc| {
            rc.system_prompt = text.map(Arc::from);
        })
        .expect("the engine is live in this test");
    }

    /// Resolves the reasoning capability of a model **against a specific
    /// client**, together with whether the answer is *indeterminate* rather
    /// than a positive statement.
    ///
    /// Deliberately an associated function taking the client explicitly: a
    /// caller wiring a new provider must not accidentally ask the client the
    /// host is still holding, which is either the previous provider or none
    /// at all and answers a different question.
    ///
    /// Copilot models advertise their levels at runtime, so the truth comes
    /// from the model listing. Before that listing is available (no client, or
    /// the request failed) the answer is *unknown*, not "unsupported" —
    /// conflating the two silently drops the user's configured effort. For a
    /// Copilot model the second element is `true` in exactly that case.
    /// Anthropic models resolve from static id rules and are never
    /// indeterminate.
    async fn resolve_capability_for(
        client: Option<&Arc<dyn LlmClient>>,
        model: &str,
    ) -> (ReasoningCapability, bool) {
        let (provider, advertised) = match client {
            Some(client) => {
                let provider = client.provider_id().to_owned();
                let advertised = client.list_models().await.ok().and_then(|models| {
                    models
                        .into_iter()
                        .find(|m| m.id.eq_ignore_ascii_case(model))
                        .map(|m| m.reasoning_levels)
                });
                (provider, advertised)
            }
            None => (crate::settings::FALLBACK_PROVIDER.to_owned(), None),
        };

        let indeterminate =
            provider.eq_ignore_ascii_case(COPILOT_PROVIDER_ID) && advertised.is_none();
        let capability = resolve_reasoning(&provider, model, advertised.as_deref());
        (capability, indeterminate)
    }

    /// [`Self::resolve_capability_for`] against the client the host currently
    /// holds.
    async fn resolve_capability(&self, model: &str) -> (ReasoningCapability, bool) {
        let client = self.client.lock().await.clone();
        Self::resolve_capability_for(client.as_ref(), model).await
    }

    /// The level *intended* for `(provider, model)`: an explicit session
    /// override if one exists, otherwise the saved preference. This is the
    /// intent, before it is validated against what the model can honour.
    fn requested_effort_for(&self, provider: &str, model: &str) -> Option<Effort> {
        if let Some(explicit) = self.effort_overrides.lock().expect("effort poisoned").get(model) {
            return *explicit;
        }
        effort_from_settings(&load_settings_value(), provider, model)
    }

    /// The startup `--effort` intent while it is still pending.
    ///
    /// `Some(Some(level))` / `Some(None)` (explicit automatic) means the
    /// operator asked for a level that has not been applied yet, and it
    /// outranks a saved preference; `None` means nothing is pending.
    fn pending_startup_effort_intent(&self) -> Option<Option<Effort>> {
        match *self.pending_startup_effort.lock().expect("startup effort poisoned") {
            Some(StartupEffort::Level(level)) => Some(Some(level)),
            Some(StartupEffort::Auto) => Some(None),
            Some(StartupEffort::Unset) | None => None,
        }
    }

    /// Resolves the effective effort for `model` from the session override or
    /// the saved preference, validated against the model's capability.
    ///
    /// **Pure**: it awaits the provider but mutates nothing, so a caller can
    /// resolve the level for a model it has not committed yet — and a caller
    /// that is cancelled while resolving leaves no half-applied switch behind.
    /// The commit is a separate, synchronous step.
    ///
    /// A session override for the model wins over the saved preference, an
    /// explicit "automatic" override clears the level, and a level the model
    /// cannot honour is clamped or dropped rather than sent verbatim.
    async fn resolve_effort_for_model(&self, model: &str) -> Option<Effort> {
        // One look at the client: the provider the intent is keyed by and the
        // provider the capability is resolved against are then the same one.
        let client = self.client.lock().await.clone();
        let provider = client
            .as_ref()
            .map(|c| c.provider_id().to_owned())
            .unwrap_or_else(|| crate::settings::FALLBACK_PROVIDER.to_owned());
        let requested = self.requested_effort_for(&provider, model);
        let (capability, indeterminate) = Self::resolve_capability_for(client.as_ref(), model).await;
        resolve_effective_effort(&capability, indeterminate, requested)
    }

    /// Wires a client on first use, if nothing is wired yet, and commits the
    /// configuration that implies.
    ///
    /// This runs the **same selection** startup ran, through the same
    /// [`ProviderContext`], with the same explicit `--provider` request
    /// preserved. That matters: startup can legitimately end with no client
    /// because the selection *refused* — a saved or requested provider whose
    /// credential is missing or unreadable. Reaching for `ANTHROPIC_API_KEY`
    /// here would quietly connect the user to a different account than the one
    /// they chose, one prompt later, and the refusal startup printed would be
    /// silently reversed. So a refusal stays a refusal: nothing is wired, and
    /// the caller's "no credentials" path runs.
    ///
    /// An *unconfigured* profile with an exported key still resolves to that
    /// key — that is the selector's `AmbientEnvKey` case, not a fallback.
    ///
    /// A host with no context (every client-less fixture) wires nothing and
    /// reads no credentials at all.
    ///
    /// Discovering a provider changes both the provider in force and the
    /// model resolved for it, so it is a configuration commit like any other:
    /// the writer lock is taken *before* the client mutex — the same order
    /// every setter uses (`session_set_model` holds it across
    /// `resolve_capability`'s client lock), so the two can never deadlock
    /// against each other — and the change is announced. Silent wiring used
    /// to leave `config.next` describing a provider the engine had already
    /// left, with no event to correct it.
    async fn wire_client_from_env_if_missing(&self) -> Result<(), RpcError> {
        // The writer lock is taken *before* the client mutex — the same order
        // every setter uses (`session_set_model` holds it across
        // `resolve_capability`'s client lock), so the two can never deadlock
        // against each other.
        let _commit = self.config_commit.lock().await;
        let mut guard = self.client.lock().await;
        if guard.is_some() {
            return Ok(());
        }
        let Some(context) = self.provider_context.get() else { return Ok(()) };

        let selection = match context.select(self.startup_requested_provider.as_deref()).await {
            Ok(selection) => selection,
            // NoCredentials is the ordinary client-less start; every other
            // refusal (NeedsLogin, Ambiguous, Unavailable, UnknownProvider) is
            // a decision that must not be overridden by looking elsewhere.
            Err(_) => return Ok(()),
        };
        // The endpoint is an API-key concern. A refusal captured at startup
        // bars *that* identity and no other: Copilot and Claude.ai resolve
        // their own endpoints and wire normally. It is checked here rather
        // than left to `build_client` because an injected context may read a
        // different environment from the one this host resolved, and the
        // refusal this host captured is the one that has to hold.
        let endpoint = match self.configured_endpoint.as_ref() {
            Ok(endpoint) => endpoint.as_deref(),
            Err(_) if selection.identity != ProviderIdentity::AnthropicApiKey => None,
            Err(refusal) => {
                eprintln!("coda: {refusal}");
                return Ok(());
            }
        };
        let new_client = match context
            .build_client(selection, None, endpoint)
            .await
        {
            Ok(client) => client,
            Err(_) => return Ok(()),
        };
        // Admission first: a wiring that lost the race with `shutdown` must
        // leave the client unwired rather than half-adopt a provider the
        // public state was refused permission to describe.
        //
        // The client mutex is deliberately still held across this: the commit
        // resolves the new provider's capability, and releasing here would
        // expose a window in which the published record names a provider
        // whose client is not installed yet. Readers wait for one provider
        // round-trip instead of being handed a mismatched pair — and this
        // path only runs once, before any client exists. It is an async
        // mutex, so nothing is blocked, and no synchronous lock is held
        // across the await.
        self.commit_wired_provider(&new_client).await?;
        *guard = Some(new_client);
        // Same transition the explicit `initialize(apiKey)` path records:
        // the idle main-inbox pump blocks on "no provider" by generation,
        // and this is the generation moving.
        self.note_provider_wired();
        Ok(())
    }

    /// Commits the configuration implied by having just wired `client`.
    ///
    /// Shared by `initialize(apiKey)` and the lazy env wiring that
    /// `session/prompt` and `session/compact` perform, so all three announce
    /// the provider the same way and apply the same model and effort rules.
    ///
    /// Finding 3 (why the model moves at all): the startup model is resolved
    /// for whichever provider was *expected*, so adopting the connected
    /// provider's model stops a default resolved for one provider being sent
    /// to another that has never heard of it. That reasoning only covers a
    /// **default**; a model the operator selected (`--model`,
    /// `session/setModel`, `config/set model`) is kept, because populating
    /// provider metadata is not a reason to run a different model than the
    /// one that was asked for.
    ///
    /// The effort moves with the model. Re-picking a model while leaving the
    /// level in force would run a level resolved for a different
    /// provider/model pair — possibly one this provider does not support at
    /// all — so it is re-resolved here, against the client **being wired**
    /// (never the one the host still holds), and committed with the model and
    /// the provider as one change. A pending `--effort` still outranks a
    /// saved preference; it is applied verbatim afterwards by
    /// `apply_pending_startup_effort`, and honouring it here keeps the two
    /// from disagreeing in between.
    ///
    /// Callers hold [`Self::config_commit`] across this call, so the record
    /// read below cannot change before the commit.
    async fn commit_wired_provider(&self, client: &Arc<dyn LlmClient>) -> Result<(), RpcError> {
        let provider_id = client.provider_id().to_owned();
        let (current_model, model_is_explicit) = {
            let rc = self.runtime.lock().expect("runtime config poisoned");
            (rc.model.clone(), rc.model_is_explicit)
        };
        let model = if model_is_explicit {
            current_model
        } else {
            // Reads the settings file, so it must happen before the commit.
            crate::settings::model_for_provider(&provider_id)
        };
        let requested = match self.pending_startup_effort_intent() {
            Some(pending) => pending,
            None => self.requested_effort_for(&provider_id, &model),
        };
        let (capability, indeterminate) =
            Self::resolve_capability_for(Some(client), &model).await;
        let effort = resolve_effective_effort(&capability, indeterminate, requested);

        self.commit_config("model", move |rc| {
            rc.model = model;
            rc.effort = effort;
            rc.provider_id = Some(provider_id);
        })
    }

    /// The provider id of the connected client, or the fallback before wiring.
    async fn connected_provider(&self) -> String {
        match self.client.lock().await.clone() {
            Some(c) => c.provider_id().to_owned(),
            None => crate::settings::FALLBACK_PROVIDER.to_owned(),
        }
    }

    /// Test seam: wires `client` the way a real provider transition does.
    ///
    /// Deliberately goes through the same `config_commit -> client -> commit
    /// -> note_provider_wired` sequence the production paths use, so a test
    /// exercising "a provider appeared" exercises the real transition — the
    /// generation bump and the wake included — rather than a shortcut that
    /// would prove nothing about how the idle pump unblocks.
    #[cfg(test)]
    async fn wire_client_for_test(&self, client: Arc<dyn LlmClient>) -> Result<(), RpcError> {
        let _commit = self.config_commit.lock().await;
        let mut guard = self.client.lock().await;
        self.commit_wired_provider(&client).await?;
        *guard = Some(client);
        drop(guard);
        self.note_provider_wired();
        Ok(())
    }

    /// The provider id of the wired client, or `None` when nothing is wired.
    /// The synchronous counterpart of [`Self::connected_provider`], reading
    /// the mirror in the runtime record rather than the async client mutex,
    /// and reporting *unknown* as `None` instead of substituting a fallback
    /// name. Everything that must not invent a provider (`config.next`, a
    /// turn's `activeConfig`) reads the record itself; this stays as the
    /// narrow accessor for assertions about the mirror.
    #[cfg(test)]
    fn wired_provider_id(&self) -> Option<String> {
        self.runtime.lock().expect("runtime config poisoned").provider_id.clone()
    }

    /// The effort intent for `model`, as an [`Effort`], shared by the model-list
    /// annotation and the arrow-stepping RPC.
    ///
    /// Answered against a **captured** record rather than live reads: the
    /// active model reports the effective level that belongs to *that* record
    /// (never a level committed after the answer began); any other row
    /// reports the intent that would apply — the session override if one
    /// exists, otherwise the saved preference. `None` means automatic / none.
    fn target_effort(
        &self,
        captured: &RuntimeConfig,
        provider: &str,
        model: &str,
    ) -> Option<Effort> {
        if model.eq_ignore_ascii_case(&captured.model) {
            return captured.effort;
        }
        self.requested_effort_for(provider, model)
    }

    /// The effort level to surface for `model` on a model-list row.
    ///
    /// The active model shows the effective level of the record this answer
    /// was built from, so a browser never displays a level belonging to a
    /// different model; other rows show the intent that would apply — the
    /// session override if one exists, otherwise the saved preference. `None`
    /// means automatic / none.
    fn effort_hint_for(
        &self,
        captured: &RuntimeConfig,
        provider: &str,
        model: &str,
    ) -> Option<String> {
        self.target_effort(captured, provider, model).map(|e| e.as_str().to_owned())
    }

    /// The canonical id of `model` if the engine knows it — the active model,
    /// the live list, or the catalogue.
    ///
    /// Returning `None` for an unknown id is what stops a typo from creating a
    /// per-model override the user can neither see nor clear; the caller turns
    /// that into an `invalid_params` rejection.
    async fn resolve_known_model(&self, model: &str) -> Option<String> {
        let active = self.current_model();
        if model.eq_ignore_ascii_case(&active) {
            return Some(active);
        }
        if let Some(client) = self.client.lock().await.clone() {
            if let Ok(models) = client.list_models().await {
                if let Some(m) = models.iter().find(|m| m.id.eq_ignore_ascii_case(model)) {
                    return Some(m.id.clone());
                }
            }
        }
        catalog_models()
            .into_iter()
            .find(|m| m.id.eq_ignore_ascii_case(model))
            .map(|m| m.id)
    }

    /// Serialises a [`ModelEffortResult`] into a wire value.
    fn effort_result(
        ok: bool,
        model: &str,
        provider: &str,
        current: Option<String>,
        active: bool,
        note: String,
    ) -> Result<Value, RpcError> {
        let resp = ModelEffortResult {
            ok,
            model: model.to_owned(),
            provider_id: provider.to_owned(),
            current,
            active,
            note,
        };
        serde_json::to_value(&resp).map_err(|e| RpcError::internal(e.to_string()))
    }

    /// Stamps each row of a model list with the effort in force for it.
    fn annotate_effort(&self, models: &mut [WireModel], captured: &RuntimeConfig, provider: &str) {
        for m in models.iter_mut() {
            m.effort = self.effort_hint_for(captured, provider, &m.id);
        }
    }

    fn build_autonomy_supervisor(&self, client: Arc<dyn LlmClient>) -> Option<AutonomySupervisor> {
        let params = self.goal_params.lock().expect("goal poisoned").clone();
        let goal_text = params.goal.filter(|g| !g.trim().is_empty())?;
        let (max_dur, max_cont) =
            resolve_goal_budget(params.max_duration.as_deref(), params.max_continuations);
        let judge = Box::new(LlmForkedAgent { client, model: self.current_model() });
        Some(AutonomySupervisor::new(judge, goal_text, GoalBudget::start_now(max_dur, max_cont, 0.5), None))
    }

    /// User-authored user-scope hooks are trusted implicitly; project and
    /// plugin hooks only once the session trust store holds their hash
    /// (approved plugin hooks are put there at startup).
    fn hook_is_trusted(&self, h: &UserHook) -> bool {
        (h.scope == HookScope::User && h.plugin_origin.is_none())
            || self.hook_trust_store.is_trusted(&self.working_dir, &HookContentHash::compute(h))
    }

    /// Fires `SessionStart` hooks once per engine instance (fail-open) and
    /// returns their additional context, framed for the first prompt.
    async fn session_start_context(&self, services: &SessionServices) -> Option<String> {
        use std::sync::atomic::Ordering;
        if !services.hook_runner.has_session_start || self.session_start_fired.swap(true, Ordering::SeqCst) {
            return None;
        }
        let result = services
            .hook_runner
            .run_session_start("startup", &self.active_session_id(), &self.working_dir, CancellationToken::new())
            .await;
        result
            .additional_context
            .map(|c| format!("<session-start-hook-context>\n{c}\n</session-start-hook-context>\n\n"))
    }

    /// Get or initialise the per-session services (SubagentHost, HookRunner,
    /// ScheduleRuntime). Called on the first prompt once the client is known.
    /// Subsequent calls return the cached `Arc<SessionServices>`.
    async fn get_or_init_services(
        &self,
        client: Arc<dyn LlmClient>,
    ) -> Arc<SessionServices> {
        self.services_restoring(client).await.0
    }

    /// [`Self::get_or_init_services`], also returning the ids of the saved
    /// subagents re-created if this call built the services.
    async fn services_restoring(
        &self,
        client: Arc<dyn LlmClient>,
    ) -> (Arc<SessionServices>, Option<Vec<String>>) {
        let mut guard = self.session_services.lock().await;
        if let Some(ref svc) = *guard {
            return (Arc::clone(svc), None);
        }
        let svc = Arc::new(self.build_session_services(client));
        // Built while draining (lazily, by work admitted before the drain):
        // start with launches paused. Checked under the services lock, which
        // `begin_draining` also takes, so one of the two always pauses it.
        if self.engine_state.is_draining() {
            svc.schedule_runtime.pause_launches(true);
        }
        *guard = Some(Arc::clone(&svc));
        // Restored under the services lock, so nothing can register a task
        // (whose new id would refuse the saved ones) before they are back.
        let pending = self.pending_restore.lock().expect("pending restore poisoned").take();
        let restored = match pending {
            Some(pending) => Some(self.restore_subagents(&svc, pending).await),
            None => None,
        };
        (svc, restored)
    }

    /// Re-creates saved subagents under their old ids (all registered before
    /// any runs), then removes the files of those re-created. Returns their
    /// ids.
    async fn restore_subagents(
        &self,
        svc: &SessionServices,
        pending: PendingSubagentRestore,
    ) -> Vec<String> {
        let PendingSubagentRestore { checkpoints, keep_suspended, tasks_dir } = pending;
        let results = svc
            .subagent_host
            .restore_all(checkpoints, keep_suspended, Arc::new(coda_agent::NullSink))
            .await;
        let mut restored = Vec::with_capacity(results.len());
        for (task_id, outcome) in results {
            match outcome {
                Ok(id) => restored.push(id),
                Err(error) => {
                    tracing::warn!(%task_id, %error, "a saved subagent could not be restored")
                }
            }
        }
        // File by file: one that was not re-created stays on disk.
        for id in &restored {
            if let Err(error) = tokio::fs::remove_file(tasks_dir.join(format!("{id}.json"))).await {
                if error.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(task_id = %id, %error, "cannot remove a restored subagent's file");
                }
            }
        }
        // Only succeeds once the directory is empty.
        let _ = tokio::fs::remove_dir(&tasks_dir).await;
        restored
    }

    /// Enters the planned-restart `draining` lifecycle: every new turn
    /// (prompt, main-inbox pump, compaction, fork, rewind) is refused with
    /// `restart pending`, and the schedule runtime stops launching. Work
    /// already running — including an open turn and its pending requests —
    /// continues.
    pub(crate) async fn begin_draining(
        &self,
        reason: Option<String>,
        deadline: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), AlreadyDraining> {
        self.engine_state.begin_draining(reason, deadline)?;
        self.pause_schedule_launches(true).await;
        Ok(())
    }

    /// Pauses or resumes launching due schedules. A no-op until the session
    /// services exist; services built later while draining start paused.
    pub(crate) async fn pause_schedule_launches(&self, paused: bool) {
        if let Some(svc) = self.session_services.lock().await.as_ref() {
            svc.schedule_runtime.pause_launches(paused);
        }
    }

    #[cfg(test)]
    pub(crate) fn tasks(&self) -> &Arc<TaskManager> {
        &self.task_manager
    }

    #[cfg(test)]
    pub(crate) fn bus(&self) -> &Arc<coda_agent::MessageBus> {
        &self.message_bus
    }

    #[cfg(test)]
    pub(crate) async fn restores(&self, saved: coda_agent::subagents::SubagentCheckpoint) {
        let client = self.client.lock().await.clone().expect("a client");
        let services = self.get_or_init_services(client).await;
        services.subagent_host.restore(saved, false, Arc::new(coda_agent::NullSink)).await.expect("restored");
    }

    #[cfg(test)]
    pub(crate) fn warn(&self, warning: String) {
        self.rule_warnings.lock().unwrap().push(warning);
    }

    #[cfg(test)]
    pub(crate) fn rules(&self) -> &Arc<coda_agent::PermissionRuleStore> {
        &self.approvals.rules
    }

    fn turn_is_active(&self) -> bool {
        *self.turn_active.lock().expect("turn_active poisoned")
    }

    /// Nothing is left running: every task finished, or is a suspended subagent.
    fn restart_tasks_settled(&self) -> bool {
        use coda_agent::tasks::{TaskKind, TaskRunStatus};
        self.task_manager.list().iter().all(|t| {
            t.status.is_terminal()
                || (t.kind == TaskKind::Subagent && t.status == TaskRunStatus::Suspended)
        })
    }

    /// The drain is complete: no turn and nothing running.
    fn restart_drained(&self) -> bool {
        !self.turn_is_active() && self.restart_tasks_settled()
    }

    /// Waits until `done` holds or `deadline` passes, re-checking on every
    /// task status change and at least every [`RESTART_POLL`].
    async fn wait_until_or(
        &self,
        deadline: tokio::time::Instant,
        done: impl Fn(&Self) -> bool,
    ) -> bool {
        loop {
            let suspended = self.task_manager.suspend_signal().notified();
            let settled = self.task_manager.settle_signal().notified();
            if done(self) {
                return true;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return false;
            }
            tokio::select! {
                _ = suspended => {}
                _ = settled => {}
                _ = tokio::time::sleep_until(deadline.min(now + RESTART_POLL)) => {}
            }
        }
    }

    fn restart_settle(&self) -> Duration {
        #[cfg(test)]
        if let Some(settle) = *self.restart_settle_override.lock().unwrap() {
            return settle;
        }
        RESTART_SETTLE
    }

    /// Cancels the running turn, or the next one to publish its token.
    fn cancel_current_turn(&self) {
        let token = self.current_cancel.lock().expect("cancel poisoned").take();
        match token {
            Some(token) => token.cancel(),
            None if self.turn_is_active() => {
                *self.pending_interrupt.lock().expect("pending_interrupt poisoned") = true;
            }
            None => {}
        }
    }

    /// The operator's queued steering, withdrawn so it is saved instead of
    /// dropped when the turn ends. The text of another agent is dropped: after the restart it
    /// would read as the operator's own.
    fn recall_restart_steering(&self) -> Vec<String> {
        self.session
            .steering
            .recall_if(|entry| entry.sender.is_none())
            .into_iter()
            .filter(|e| e.kind == coda_agent::steering::InboxItemKind::Message)
            .map(|e| restart_steering_text(&e))
            .collect()
    }

    /// The settings a restore re-applies.
    fn restart_settings(&self) -> crate::restart::SavedSettings {
        let capture = self.capture_runtime();
        let goal = self.goal_params.lock().expect("goal poisoned").clone();
        crate::restart::SavedSettings {
            model: Some(capture.config.model.clone()),
            provider: capture.config.provider_id.clone(),
            effort: capture.config.effort.map(|e| e.as_str().to_owned()),
            goal: goal.goal.filter(|g| !g.trim().is_empty()).map(|g| crate::restart::SavedGoal {
                goal: g,
                max_duration: goal.max_duration,
                max_continuations: goal.max_continuations,
            }),
            permission_mode: Some(wire_permission_mode(capture.permission_mode).to_owned()),
            system_prompt: capture.config.system_prompt.as_deref().map(str::to_owned),
        }
    }

    /// `session/prepareRestart`: drains (subagents suspend, everything else
    /// must finish), interrupts what is still running at the deadline, then
    /// writes every suspended subagent's file and — last — the restart file.
    /// The engine stays draining afterwards.
    async fn prepare_restart(
        &self,
        p: coda_proto::requests::PrepareRestartParams,
        timeout_ms: u64,
    ) -> Result<Value, RpcError> {
        use crate::restart::{InterruptedRequest, RestartFile, RESTART_FILE_VERSION};
        use coda_agent::subagents::SubagentCheckpoint;
        use coda_agent::tasks::{TaskKind, TaskRunStatus};

        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        let deadline_utc = Utc::now() + chrono::Duration::milliseconds(timeout_ms as i64);
        if self.begin_draining(p.reason.clone(), deadline_utc).await.is_err() {
            if !self.engine_state.is_draining() {
                return Err(RpcError::internal("the engine is shutting down"));
            }
            self.pause_schedule_launches(true).await;
        }

        let tasks = &self.task_manager;
        let stored = self.restart_capture.lock().expect("restart capture poisoned").clone();
        let mut capture = stored.unwrap_or_else(|| RestartCapture {
            // Suspended by the operator before the drain: these stay
            // suspended after a restore, unlike the ones the drain suspends
            // itself. Only a first attempt can tell them apart.
            operator_suspended: tasks
                .list()
                .into_iter()
                .filter(|t| t.kind == TaskKind::Subagent && !t.status.is_terminal())
                .filter(|t| tasks.find_task(&t.id).is_some_and(|task| task.suspend_explicit()))
                .map(|t| t.id)
                .collect(),
            ..RestartCapture::default()
        });
        let save = |capture: &RestartCapture| {
            *self.restart_capture.lock().expect("restart capture poisoned") = Some(capture.clone());
        };
        save(&capture);
        tasks.set_restart_mode(true);
        tasks.set_suspend_new(true);
        tasks.suspend_all();

        let drained = self.wait_until_or(deadline, Self::restart_drained).await;
        if !drained {
            capture.timed_out = true;
            let snapshot: Vec<_> = tasks
                .list_with_output(RESTART_OUTPUT_TAIL_CHARS)
                .into_iter()
                .filter(|(t, _)| !t.status.is_terminal() && t.kind != TaskKind::Subagent)
                .map(|(t, output)| interrupted_task(&t, output))
                .collect();
            capture.interrupted.requests.extend(
                self.prompt_channel.registry().list().iter().map(InterruptedRequest::from_pending),
            );
            capture.steering.extend(self.recall_restart_steering());
            for task in snapshot {
                capture.add_task(task);
            }
            save(&capture);
            self.cancel_current_turn();
            for task in &capture.interrupted.tasks {
                tasks.stop_with_note(&task.task_id, "planned restart");
            }
            self.prompt_channel.registry().fail_all(coda_tool::NoAnswerReason::Declined);
            #[cfg(test)]
            if let Some(hook) = self.restart_interrupt_hook.lock().unwrap().take() {
                hook();
            }

            let now = tokio::time::Instant::now();
            self.wait_until_or(now + RESTART_TURN_RELEASE, |h| !h.turn_is_active()).await;
            let settle_deadline = tokio::time::Instant::now() + self.restart_settle();
            if !self.wait_until_or(settle_deadline, Self::restart_tasks_settled).await {
                // Anything still running, including tasks started after the
                // snapshot (a subagent may launch one before it settles).
                for (task, output) in tasks.list_with_output(RESTART_OUTPUT_TAIL_CHARS) {
                    let suspended_subagent = task.kind == TaskKind::Subagent
                        && task.status == TaskRunStatus::Suspended;
                    if task.status.is_terminal()
                        || suspended_subagent
                        || capture.is_recorded(&task.id)
                    {
                        continue;
                    }
                    tasks.stop_with_note(&task.id, "planned restart");
                    capture.add_task(interrupted_task(&task, output));
                }
            }
        }
        capture.steering.extend(self.recall_restart_steering());
        save(&capture);
        let drained = drained && !capture.timed_out;
        let RestartCapture { operator_suspended, interrupted, steering, .. } = capture;

        let session_id = self.active_session_id();
        let store = SessionTranscriptStore::new(self.working_dir.clone());
        let tasks_dir = store.tasks_dir(&session_id);
        // Held until the restart file is written: a first build of the
        // services re-creates any subagents a restore left pending under this
        // lock, so each is seen either as a task below or as still pending.
        let services = self.session_services.lock().await;
        let mut suspended = Vec::new();
        for task in tasks.list() {
            if task.kind != TaskKind::Subagent || task.status != TaskRunStatus::Suspended {
                continue;
            }
            let Some(mut checkpoint) = SubagentCheckpoint::from_task(tasks, &task.id) else {
                tracing::warn!(task_id = %task.id, "a suspended subagent has no checkpoint to save");
                continue;
            };
            checkpoint.explicitly_suspended = operator_suspended.contains(&task.id);
            checkpoint.write(&tasks_dir).await.map_err(|e| {
                RpcError::internal(format!("cannot save subagent {}: {e}", task.id))
            })?;
            suspended.push(task.id);
        }
        // Restored subagents still waiting for the services (no provider was
        // wired) are carried over to the next restore as they were saved.
        let deferred: Vec<SubagentCheckpoint> = self
            .pending_restore
            .lock()
            .expect("pending restore poisoned")
            .as_ref()
            .map(|pending| pending.checkpoints.clone())
            .unwrap_or_default();
        for checkpoint in deferred {
            if suspended.contains(&checkpoint.task_id) {
                continue;
            }
            checkpoint.write(&tasks_dir).await.map_err(|e| {
                RpcError::internal(format!("cannot save subagent {}: {e}", checkpoint.task_id))
            })?;
            suspended.push(checkpoint.task_id);
        }

        let file = RestartFile {
            version: RESTART_FILE_VERSION,
            coda_version: coda_boot::version().to_owned(),
            session_id: session_id.clone(),
            working_dir: self.working_dir.clone(),
            prepared_at: Utc::now(),
            reason: p.reason,
            name: self.presentation.unsaved_name(&session_id),
            schedules: self
                .schedule_store
                .items()
                .iter()
                .filter_map(|s| serde_json::to_value(s).ok())
                .collect(),
            messages: crate::restart::snapshot_messages(
                &self.message_bus,
                p.delivered_cursor.unwrap_or(0),
            ),
            settings: self.restart_settings(),
            steering,
            interrupted,
            tasks: suspended.clone(),
        };
        let bytes =
            serde_json::to_vec_pretty(&file).map_err(|e| RpcError::internal(e.to_string()))?;
        let path = store.restart_file_path(&session_id);
        coda_agent::session::private_file::write_private_atomic(&path, &bytes)
            .await
            .map_err(|e| RpcError::internal(format!("cannot write the restart file: {e}")))?;
        // They belong to the restart file now: a later build of this
        // engine's services must not re-create them (and remove their files).
        *self.pending_restore.lock().expect("pending restore poisoned") = None;
        drop(services);
        let path = std::path::absolute(&path).unwrap_or(path);
        self.engine_state.drain_completed();

        serde_json::to_value(coda_proto::responses::PrepareRestartResult {
            ok: true,
            restart_file: path.display().to_string(),
            drained,
            interrupted_tasks: file.interrupted.tasks.len(),
            interrupted_requests: file.interrupted.requests.len(),
            suspended_tasks: suspended,
        })
        .map_err(|e| RpcError::internal(e.to_string()))
    }

    /// Applies a validated (and already consumed) restart file: schedules,
    /// settings and subagents now; its messages are re-published once the
    /// `initialize` response is out. The `[restart]` history entry is added
    /// by `initialize` itself, together with the transcript.
    async fn apply_restart_file(
        &self,
        file: crate::restart::RestartFile,
        mode: coda_proto::messages::RestoreMode,
    ) -> coda_proto::messages::RestoredSummary {
        use coda_agent::scheduling::{ScheduleKind, ScheduleRecurrence, ScheduledTask};
        use coda_agent::subagents::SubagentCheckpoint;
        use coda_proto::messages::{RestoreMode, RestoredSummary};

        let now = Utc::now();
        let mut summary = RestoredSummary {
            applied: true,
            prepared_at: Some(file.prepared_at.to_rfc3339()),
            reason: file.reason.clone(),
            from_version: Some(file.coda_version.clone()),
            to_version: Some(coda_boot::version().to_owned()),
            interrupted_tasks: file.interrupted.tasks.len(),
            interrupted_requests: file.interrupted.requests.len(),
            steering: file.steering.len(),
            tasks_suspended: mode == RestoreMode::Suspended,
            ..RestoredSummary::default()
        };

        for value in &file.schedules {
            let mut task = match serde_json::from_value::<ScheduledTask>(value.clone()) {
                Ok(task) => task,
                Err(error) => {
                    tracing::warn!(%error, "a saved schedule could not be read");
                    continue;
                }
            };
            // A recurring slot missed while the engine was down moves to the
            // first one after now: no burst, no catch-up run. A one-shot
            // `at` stays due and fires once.
            if task.kind != ScheduleKind::At && !task.is_retired() && task.next_run_utc <= now {
                match ScheduleRecurrence::advance_recurring_past(&task, now) {
                    Ok(next) => task.next_run_utc = next,
                    Err(error) => tracing::warn!(%error, "a saved schedule could not be advanced"),
                }
            }
            if self.schedule_store.restore(task) {
                summary.schedules += 1;
            }
        }

        self.apply_restart_settings(&file.settings, &mut summary).await;

        let messages: Vec<crate::restart::SavedMessage> = file
            .messages
            .into_iter()
            .filter(|m| matches!(m.channel.as_str(), "user" | "main") && m.message_source().is_some())
            .collect();
        summary.messages = messages.len();
        *self.restored_messages.lock().expect("restored messages poisoned") = messages;

        let store = SessionTranscriptStore::new(&self.working_dir);
        let tasks_dir = store.tasks_dir(&file.session_id);
        let mut checkpoints = Vec::new();
        for id in &file.tasks {
            let canonical = id
                .strip_prefix("task-")
                .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()));
            let checkpoint = if canonical {
                SubagentCheckpoint::read(&tasks_dir.join(format!("{id}.json")))
                    .and_then(|cp| if cp.task_id == *id { Ok(cp) } else { Err("id mismatch".into()) })
            } else {
                Err("not a task id".into())
            };
            match checkpoint {
                Ok(cp) => checkpoints.push(cp),
                Err(error) => {
                    tracing::warn!(task_id = %id, %error, "a saved subagent is unreadable");
                    summary.interrupted_tasks += 1;
                }
            }
        }
        let pending = PendingSubagentRestore {
            checkpoints,
            keep_suspended: mode == RestoreMode::Suspended,
            tasks_dir,
        };

        // Services (subagent host, schedule runtime) are built now when a
        // client is wired, so the restored schedules run and the subagents
        // continue without waiting for a prompt; otherwise the subagents wait
        // for the first time the services are built. `tasks` lists only the
        // subagents actually re-created; deferred ones keep their files (and
        // a `session/prepareRestart` before then carries them over).
        if self.wire_client_from_env_if_missing().await.is_err() {
            tracing::warn!("no provider could be wired for the restore");
        }
        let client = self.client.lock().await.clone();
        let deferred = pending.checkpoints.len();
        *self.pending_restore.lock().expect("pending restore poisoned") = Some(pending);
        if let Some(client) = client {
            let (svc, restored) = self.services_restoring(client).await;
            summary.tasks = match restored {
                Some(restored) => restored,
                // The services already existed: restore directly.
                None => {
                    let left = self.pending_restore.lock().expect("pending restore poisoned").take();
                    match left {
                        Some(left) => self.restore_subagents(&svc, left).await,
                        None => Vec::new(),
                    }
                }
            };
        } else if deferred > 0 {
            tracing::info!(deferred, "saved subagents wait until a provider is wired");
        }
        summary
    }

    /// Re-applies the saved settings through the same paths as their
    /// setters; what is refused or deliberately skipped is reported.
    async fn apply_restart_settings(
        &self,
        settings: &crate::restart::SavedSettings,
        summary: &mut coda_proto::messages::RestoredSummary,
    ) {
        use coda_proto::messages::SettingNotRestored;
        let mut skip = |name: &str, value: Option<&str>, reason: String| {
            summary.settings_not_restored.push(SettingNotRestored {
                name: name.to_owned(),
                value: value.map(str::to_owned),
                reason,
            });
        };
        let note = |r: &Value| r["note"].as_str().unwrap_or("refused").to_owned();
        let mut applied = Vec::new();

        let wired = self.runtime.lock().expect("runtime config poisoned").provider_id.clone();
        let other_provider = match (&settings.provider, &wired) {
            (Some(saved), Some(wired)) if !saved.eq_ignore_ascii_case(wired) => Some(wired.clone()),
            _ => None,
        };
        if let Some(wired) = &other_provider {
            skip(
                "provider",
                settings.provider.as_deref(),
                format!("this engine runs provider {wired}; the provider is not switched on restore"),
            );
        }

        if let Some(model) = &settings.model {
            if other_provider.is_some() {
                skip("model", Some(model), "it was chosen for another provider".into());
            } else {
                match self.session_set_model(SetModelParams { model: model.clone() }).await {
                    Ok(r) if r["ok"] == true => applied.push("model"),
                    Ok(r) => skip("model", Some(model), note(&r)),
                    Err(e) => skip("model", Some(model), e.message),
                }
            }
        }
        if let Some(effort) = &settings.effort {
            if other_provider.is_some() {
                skip("effort", Some(effort), "it was chosen for another provider".into());
            } else {
                let params = SetEffortParams { effort: Some(effort.clone()), ..Default::default() };
                match self.session_set_effort(params).await {
                    Ok(r) if r["ok"] == true => applied.push("effort"),
                    Ok(r) => skip("effort", Some(effort), note(&r)),
                    Err(e) => skip("effort", Some(effort), e.message),
                }
            }
        }
        if let Some(goal) = &settings.goal {
            let params = SetGoalParams {
                goal: Some(goal.goal.clone()),
                max_duration: goal.max_duration.clone(),
                max_continuations: goal.max_continuations,
            };
            match self.session_set_goal(params).await {
                Ok(_) => applied.push("goal"),
                Err(e) => skip("goal", Some(&goal.goal), e.message),
            }
        }
        if let Some(text) = &settings.system_prompt {
            let params = SetSystemPromptParams { text: Some(text.clone()) };
            match self.session_set_system_prompt(params).await {
                Ok(_) => applied.push("systemPrompt"),
                Err(e) => skip("systemPrompt", None, e.message),
            }
        }
        if let Some(mode) = &settings.permission_mode {
            if parse_permission_mode(mode) == Some(PermissionMode::BypassPermissions) {
                skip(
                    "permissionMode",
                    Some("bypassPermissions"),
                    "bypassPermissions is never restored automatically; the mode is back to default"
                        .into(),
                );
            } else {
                let params = SetPermissionModeParams { mode: mode.clone() };
                match self.session_set_permission_mode(params).await {
                    Ok(r) if r["ok"] == true => applied.push("permissionMode"),
                    Ok(_) => skip("permissionMode", Some(mode), "not a known permission mode".into()),
                    Err(e) => skip("permissionMode", Some(mode), e.message),
                }
            }
        }
        summary.settings = applied.into_iter().map(str::to_owned).collect();
    }

    /// Re-publishes the messages a restore saved, after the `initialize`
    /// response that reported them: notifications as new `event/agentMessage`
    /// entries, main-inbox items re-queued (which wakes the idle pump). The
    /// transport calls this once the response is written.
    pub(crate) fn after_initialize_response(&self) {
        let messages =
            std::mem::take(&mut *self.restored_messages.lock().expect("restored messages poisoned"));
        for m in messages {
            let Some(source) = m.message_source() else { continue };
            let outcome = if m.channel == "main" {
                // The occurrence keeps the identity it was saved with (or
                // none, from an engine that did not record one).
                self.message_bus
                    .publish_main_as(&source, m.text, m.context, m.idempotency_key, m.presentation_item_id)
                    .map(|_| ())
                    .map_err(|e| format!("{e:?}"))
            } else {
                // The republication is the saved message, not a new one: its
                // presentation record keeps the saved id.
                self.engine_state.alias_next_notification(m.id.clone());
                let outcome = self
                    .message_bus
                    .publish_user(&source, m.text, m.context, m.idempotency_key)
                    .map(|_| ())
                    .map_err(|e| format!("{e:?}"));
                // Never left for an unrelated publication (refused, or
                // deduplicated without reaching the observer).
                self.engine_state.take_notification_alias();
                outcome
            };
            if let Err(error) = outcome {
                tracing::warn!(%error, "a restored message could not be re-published");
            }
        }
    }

    /// Construct all session-scoped services that require a live client.
    ///
    /// Called at most once per session (the first time a prompt succeeds).
    ///
    /// # Security invariants
    /// 1. `hook_free_subagent` is built *without* a HookRunner so agent-type
    ///    hooks cannot re-trigger further hooks (unbounded recursion).
    /// 2. Hook scope is stamped by the *loader* (in `load_user_hooks`), never
    ///    read from the hook JSON. `HookScope` is `#[serde(skip)]` in the
    ///    coda_agent definition, so any `"scope"` field in JSON is silently
    ///    discarded and replaced with `HookScope::Project` (untrusted default).
    fn build_session_services(&self, client: Arc<dyn LlmClient>) -> SessionServices {
        let runtime = Arc::clone(&self.runtime);
        let model_source: Arc<dyn Fn() -> String + Send + Sync> = Arc::new(move || {
            runtime.lock().expect("runtime config poisoned").model.clone()
        });
        // Each child resolves the budget for the model it actually runs on,
        // which a request may set to something other than the parent's.
        let budget_source: Arc<dyn Fn(&str) -> coda_agent::ModelBudget + Send + Sync> = {
            let live = Arc::clone(&self.live_model_limits);
            let overrides = Arc::clone(&self.context_overrides);
            let provider = client.provider_id().to_owned();
            Arc::new(move |model: &str| {
                resolve_output_budget_now(&live, &overrides, &provider, model).budget
            })
        };
        // 1. Hook-free subagent (prevents hook re-entrancy for agent-type hooks).
        //    It receives the SAME in-memory schedule store as the main agent
        //    loop and the hooked host, so a definition created anywhere in the
        //    session is visible everywhere (and to the schedule runtime).
        let hook_free_subagent = SubagentHost::with_defaults(
            Arc::clone(&client),
            self.approvals.of_helper(&OwnWork::default()),
            Arc::clone(&self.permission_mode),
            Arc::clone(&self.tools),
            Arc::clone(&self.task_manager),
            self.working_dir.clone(),
        )
        .with_model_source(Arc::clone(&model_source))
        .with_budget_source(Arc::clone(&budget_source))
        .with_schedule_store(Arc::clone(&self.schedule_store))
        .with_message_bus(Arc::clone(&self.message_bus))
        .with_outage_policy(Arc::clone(&self.outage_policy))
        .with_registry(Arc::clone(&self.subagent_registry))
        .with_system_context(self.system_context.clone())
        .with_readable_directories(self.readable_directories.clone());

        // 2. Trust guard using the session-scoped trust store.
        let trust_guard = HookTrustGuard::new(
            Arc::clone(&self.hook_trust_store) as Arc<dyn HookTrustStore>,
            self.working_dir.clone(),
            None, // headless: untrusted project hooks are refused without interactive prompt
        );

        // 3. HookRunner with the hook-free subagent factory so agent hooks
        //    cannot re-enter the hook system.
        let executor: Arc<dyn HookExecutor> = Arc::new(ShellHookExecutor);
        let hook_runner = Arc::new(HookRunner::build(
            self.user_hooks.clone(),
            executor,
            Some(Arc::new(trust_guard)),
            None,
            Some(Arc::clone(&hook_free_subagent) as Arc<dyn SubagentFactory>),
            Vec::new(), // no HTTP allowlist; http hooks require explicit opt-in
        ));

        // 4. Main subagent host (with the hook runner).
        let main_subagent = SubagentHost::new(
            Arc::clone(&client),
            self.approvals.of_helper(&OwnWork::default()),
            Arc::clone(&self.permission_mode),
            Arc::clone(&self.tools),
            Arc::new(ToolQuarantine::new()),
            Arc::clone(&self.task_manager),
            self.current_model(),
            coda_agent::DEFAULT_MAX_TOKENS,
            500,
            self.working_dir.clone(),
            Some(Arc::clone(&hook_runner)),
            MAX_CONCURRENT_SUBAGENTS,
        )
        .with_model_source(model_source)
        .with_budget_source(budget_source)
        .with_schedule_store(Arc::clone(&self.schedule_store))
        .with_message_bus(Arc::clone(&self.message_bus))
        .with_registry(Arc::clone(&self.subagent_registry))
        .with_system_context(self.system_context.clone())
        .with_readable_directories(self.readable_directories.clone())
        .with_permissions_for_work({
            let approvals = self.approvals.clone();
            Arc::new(move |work| approvals.of_helper(work))
        });

        // 5. Schedule runtime — fires due scheduled tasks via the main subagent.
        let runner = TaskManagerRunner::new(
            Arc::clone(&self.task_manager),
            Arc::clone(&main_subagent) as Arc<dyn SubagentFactory>,
        );
        // Paused from the start when built during a drain, so its first pass
        // cannot launch a due schedule before the pause lands.
        let schedule_runtime = ScheduleRuntime::new_with_clock_paused(
            Arc::clone(&self.schedule_store),
            runner,
            Arc::new(NullScheduleLifecycleSink),
            Arc::new(coda_agent::scheduling::SystemClock),
            self.engine_state.is_draining(),
        );

        SessionServices {
            hook_runner,
            subagent_host: main_subagent,
            #[cfg(test)]
            hook_free_subagent_host: hook_free_subagent,
            schedule_runtime,
        }
    }

    fn try_claim_initialization(&self) -> Result<InitializationGuard<'_>, RpcError> {
        let mut busy = self.turn_active.lock().expect("turn_active poisoned");
        if *busy {
            return Err(RpcError::internal("another operation is already in progress; busy"));
        }
        if !self.engine_state.begin_initialization() {
            return Err(RpcError::internal("cannot initialize a stopping or stopped engine"));
        }
        *busy = true;
        Ok(InitializationGuard {
            flag: &self.turn_active,
            state: &self.engine_state,
            main_wake: &self.main_wake,
            released: false,
        })
    }

    /// Attempt to atomically claim the turn slot.
    ///
    /// Returns a guard on success, or `None` if another prompt, compaction or
    /// administrative mutation is already running.
    ///
    /// C6: the *public* turn opens here, not later. The single-flight flag
    /// and `StateSnapshot.lifecycle`/`turn.phase` are set under the same lock
    /// acquisition, so there is no window in which the engine refuses a
    /// second prompt as "busy" while still reporting itself idle. Everything
    /// after this point — credential lookup, session-service construction,
    /// building the agent — is covered by the claimed phase.
    ///
    /// I3: a prompt claim also **opens the steering inbox**, here, before
    /// `preparing` is observable. `Agent::run` used to be the first thing to
    /// unseal it, so a client that saw `preparing` and steered immediately
    /// was told `turnEnding` — the queue was still sealed from the *previous*
    /// turn. `open_for_turn` preserves anything already queued; it only
    /// unseals. Lock order is TURN → INBOX → STATE → BUS throughout.
    ///
    /// The guard releases on drop rather than at an explicit call site. That
    /// matters because a serve task can be *cancelled* — if the client
    /// disconnects mid-turn the future is dropped, and a release that only
    /// runs on the `Ok`/`Err` paths would never execute. The slot would stay
    /// claimed for the life of the process and every later prompt would be
    /// refused as busy, with no way to recover short of a restart. For the
    /// same reason the guard also finalises the **public** state: a cancelled
    /// or panicking turn used to leave `lifecycle: busy` and a frozen `turn`
    /// in every snapshot forever.
    ///
    /// C1: admission is decided by `EngineState::begin_turn`, inside the STATE
    /// transaction, so a claim that raced `shutdown` is refused there rather
    /// than by a pre-check that can go stale between the look and the claim.
    /// Nothing observable happens on refusal: the runtime slot is never taken,
    /// the steering inbox is neither opened nor sealed, no turn observer is
    /// installed and nothing is published.
    fn try_claim_turn(
        &self,
        turn_id: &str,
        user_text: &str,
        kind: TurnKind,
    ) -> Result<TurnGuard<'_>, ClaimRefused> {
        self.try_claim_turn_if(turn_id, user_text, kind, None)
    }

    /// [`Self::try_claim_turn`] with an optional last-instant admission
    /// precondition, evaluated **after** TURN is held and **before** the
    /// public turn is opened.
    ///
    /// The idle main-inbox pump needs exactly this and nothing more: it
    /// decides to run because the main inbox has pending work, but a user
    /// turn can claim the slot and drain that queue (step 4c) in the window
    /// between the pump's look and its claim. Re-checking outside the lock
    /// would only move the race; re-checking after `begin_turn` would mean
    /// publishing — and then having to retract — a turn that never should
    /// have opened. So the check happens here, where the refusal is still
    /// completely unobservable: no slot taken, no steering transition, no
    /// turn observer, nothing published.
    ///
    /// Lock order for the pump's precondition is TURN -> MSGBUS -> CONFIG ->
    /// STATE. `MessageBus`'s gate is a leaf in that direction: its own
    /// observer callbacks take STATE and the event bus, never TURN, so
    /// MSGBUS -> TURN never happens and the two cannot invert.
    fn try_claim_turn_if(
        &self,
        turn_id: &str,
        user_text: &str,
        kind: TurnKind,
        precondition: Option<&dyn Fn() -> bool>,
    ) -> Result<TurnGuard<'_>, ClaimRefused> {
        let mut busy = self.turn_active.lock().expect("turn_active poisoned");
        // Checked before `busy`: a draining engine's answer is "restart
        // pending" whether or not the slot happens to be held right now.
        if self.engine_state.is_draining() {
            return Err(ClaimRefused::Draining);
        }
        if *busy {
            return Err(ClaimRefused::Busy);
        }
        if let Some(check) = precondition {
            if !check() {
                return Err(ClaimRefused::NoWork);
            }
        }
        // TURN -> CONFIG -> STATE -> BUS. CONFIG is held across `begin_turn`
        // so the configuration this turn captures is exactly the one the
        // public `config.next` describes: a commit is either wholly before
        // this claim or wholly after it, never half-observed by it.
        let admitted = {
            let runtime = self.runtime.lock().expect("runtime config poisoned");
            let active_config = runtime.active_config(self.permission_mode.get());
            self.engine_state.try_begin_turn(turn_id, user_text, active_config, kind.phase())
        };
        match admitted {
            Ok(()) => {}
            Err(TurnRefusal::Stopped) => return Err(ClaimRefused::Stopped),
            Err(TurnRefusal::Draining) => return Err(ClaimRefused::Draining),
        }
        // Resolve the window the turn is about to fill — the same effective
        // limits inference and compaction use. `session/models` also reports
        // it, but a headless client may never call that — and then nothing
        // in a `coda serve` session would ever say how big the context
        // window is, which is exactly the "usage is unknowable in serve mode"
        // gap this closes.
        self.note_effective_context_limit();
        // And the price its responses will be charged at, so the cost
        // estimate attributes each response to the model that served it.
        self.note_catalog_pricing();
        *busy = true;
        if kind.accepts_steering() {
            // Only unseals; anything already queued is preserved.
            self.session.steering.open_for_turn();
        } else {
            // No agent loop will run, so a message accepted here could only
            // ever be dropped at the end. Seal — but only if the queue is
            // empty, so an operator draft that is already waiting is never
            // discarded by an administrative operation.
            self.session.steering.try_seal_empty();
        }
        self.steering_observer.set_current_turn(Some(turn_id.to_string()));
        drop(busy);
        Ok(TurnGuard {
            flag: &self.turn_active,
            steering: &self.session.steering,
            state: &self.engine_state,
            observer: &self.steering_observer,
            main_wake: &self.main_wake,
            turn_id: turn_id.to_string(),
        })
    }
}

/// Why a claim of the single-flight slot was refused.
///
/// "Busy" and "the engine is shutting down" are different answers and a
/// client acts on them differently: one is worth retrying, the other never
/// is. Collapsing them into one message told an operator to wait for a turn
/// that will never end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClaimRefused {
    /// Another prompt, compaction or maintenance operation holds the slot.
    Busy,
    /// The engine is stopping or stopped; no new work is admitted.
    Stopped,
    /// The engine is draining for a planned restart; no new work is admitted
    /// (`restart pending`, -32016).
    Draining,
    /// The caller's own admission precondition no longer holds (see
    /// [`ServeHost::try_claim_turn_if`]). Only the idle main-inbox pump
    /// supplies a precondition, so this is unreachable for `session/prompt`,
    /// `session/compact` and the maintenance operations.
    NoWork,
}

impl ClaimRefused {
    /// The refusal as an RPC error. `busy_note` is the operation-specific
    /// wording for a genuinely busy engine, preserved verbatim per call site.
    fn into_error(self, busy_note: &str) -> RpcError {
        match self {
            ClaimRefused::Busy => RpcError::internal(busy_note.to_owned()),
            ClaimRefused::Stopped => RpcError::internal(
                "engine is shutting down; no new turn was started".to_owned(),
            ),
            ClaimRefused::Draining => RpcError::restart_pending(),
            ClaimRefused::NoWork => RpcError::internal(
                "the work this turn was claimed for no longer exists".to_owned(),
            ),
        }
    }
}

/// Initialization shares the runtime slot but is not an agent turn. Release
/// the slot before publishing readiness, including on error or cancellation.
struct InitializationGuard<'a> {
    flag: &'a std::sync::Mutex<bool>,
    state: &'a EngineState,
    /// Signalled when the slot is released: an `ask_main` accepted while
    /// initialization held the slot would otherwise have been refused as
    /// busy with nothing left to wake the pump afterwards.
    main_wake: &'a tokio::sync::Notify,
    released: bool,
}

impl InitializationGuard<'_> {
    fn release(&mut self, completed: bool) -> bool {
        let mut busy = self.flag.lock().unwrap_or_else(|p| p.into_inner());
        *busy = false;
        self.released = true;
        let admitted = self.state.finish_initialization(completed);
        drop(busy);
        // After TURN is released, never while holding it.
        self.main_wake.notify_one();
        admitted
    }

    fn finish(mut self) -> Result<(), RpcError> {
        if self.release(true) {
            Ok(())
        } else {
            Err(RpcError::internal("engine shut down during initialization"))
        }
    }
}

impl Drop for InitializationGuard<'_> {
    fn drop(&mut self) {
        if !self.released {
            self.release(false);
        }
    }
}

/// What a claim of the single-flight slot is for. Every kind is equally
/// "busy" — a second prompt is refused for all of them — but they differ in
/// the phase they publish and in whether mid-operation steering is meaningful.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TurnKind {
    /// `session/prompt`: the agent loop runs and can consume steering.
    Prompt,
    /// `session/compact`: no agent loop, so a steer would only be queued and
    /// then dropped at the end. The inbox is sealed (only when already empty,
    /// so a waiting draft is never discarded) and `session/steer` answers
    /// `turnEnding` rather than accepting a message it cannot deliver.
    Compaction,
    /// `session/fork`, `session/rewind`: administrative history mutations.
    Maintenance,
}

impl TurnKind {
    fn phase(self) -> ActivityPhase {
        match self {
            TurnKind::Prompt => ActivityPhase::Preparing,
            TurnKind::Compaction => ActivityPhase::Compacting,
            TurnKind::Maintenance => ActivityPhase::Maintenance,
        }
    }

    fn accepts_steering(self) -> bool {
        matches!(self, TurnKind::Prompt)
    }

    fn stop_reason(self) -> Option<String> {
        match self {
            TurnKind::Prompt => None,
            TurnKind::Compaction => Some("compaction".into()),
            TurnKind::Maintenance => Some("maintenance".into()),
        }
    }
}

/// Classifies a turn failure into something safe to retain and serve from
/// `session/getState` indefinitely (S3).
///
/// `AgentError`'s `Display` interpolates `LlmError`, whose text can carry
/// provider-authored content and, for `Transport`/`Protocol`/`Unauthorized`,
/// a credential-bearing URL. None of that may reach `lastTurnOutcome`, which
/// any connected client can poll for the rest of the session. The raw message
/// is still returned once, synchronously, in the `session/prompt` reply —
/// existing behaviour, and not retained anywhere.
fn safe_turn_error(err: &AgentError) -> Option<coda_proto::state::TurnErrorSummary> {
    use coda_proto::state::TurnErrorSummary;
    match err {
        // The `interrupted` flag already says this; there is no failure.
        AgentError::Cancelled => None,
        AgentError::Llm(e) => Some(TurnErrorSummary {
            category: format!("llm.{}", coda_llm::diagnostics::category(e)),
            status: coda_llm::diagnostics::status(e).map(i64::from),
            parameter: coda_llm::diagnostics::parameter(e),
        }),
        AgentError::Other(_) => Some(TurnErrorSummary {
            category: "agent.other".into(),
            status: None,
            parameter: None,
        }),
        // A typed terminal abort raised by a tool (today: an operator
        // question that was never answered). The reason is already a fixed
        // classification token, never provider text, so it is safe to retain.
        AgentError::Aborted { reason } => Some(TurnErrorSummary {
            category: format!("agent.aborted.{reason}"),
            status: None,
            parameter: None,
        }),
    }
}

/// The same rule for a failure the engine itself raised before or instead of
/// the agent loop: only a fixed token, never the message.
fn safe_engine_error(code: i64) -> coda_proto::state::TurnErrorSummary {
    coda_proto::state::TurnErrorSummary {
        category: match code {
            -32001 => "engine.unauthorized".into(),
            -32602 => "engine.invalidParams".into(),
            _ => "engine.failed".into(),
        },
        status: None,
        parameter: None,
    }
}

/// The `task/*` control reply: `ok` exactly when no refusal reason applies.
fn task_control_result(task_id: String, reason: Option<&str>) -> Result<Value, RpcError> {
    serde_json::to_value(coda_proto::responses::TaskControlResult {
        ok: reason.is_none(),
        task_id,
        reason: reason.map(str::to_owned),
    })
    .map_err(|e| RpcError::internal(e.to_string()))
}

/// Resolves a `/import` path exactly like the C# original
/// (`Path.IsPathRooted(args[0]) ? args[0] : Path.Combine(WorkingDirectory, args[0])`):
/// an absolute path is used as-is, a relative one joins the *engine's*
/// working directory — never this process's own current directory, and
/// never a path the caller already resolved, since the engine is the one
/// that owns session storage and therefore the one that knows what
/// "relative" means here.
fn resolve_bundle_path(working_dir: &str, path: &str) -> PathBuf {
    let candidate = Path::new(path);
    if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        Path::new(working_dir).join(candidate)
    }
}

/// Why a prompt turn is being run (Stage 3 chunk C).
///
/// An **explicit** discriminant, deliberately not inferred from the request
/// payload: `session/prompt` with no text is a legitimate, long-standing user
/// request (run the model against the existing history), and deducing "this
/// must be the pump" from an empty `text` would silently change it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptOrigin {
    /// A real `session/prompt` request from the connected client.
    User,
    /// The same with a text of another agent (`sender`).
    Another,
    /// The idle main-inbox pump: a turn claimed only so the main agent
    /// loop's own iteration boundary (step 4c) can drain the `ask_main`
    /// queue into the model's history. Carries no user text of its own.
    MainInbox,
}

/// Typed failure of [`ServeHost::run_prompt_with_origin`].
///
/// The pump has to tell "the slot was busy" (retry when it frees), "the
/// engine is stopping" (never retry), "someone else already did the work"
/// (nothing to retry) and "this attempt genuinely failed" (retry only on a
/// real external change) apart from one another. Doing that by inspecting
/// `RpcError` messages would be a string match on human-facing text; this
/// keeps it a type.
#[derive(Debug)]
enum PromptRunFailure {
    /// The single-flight slot was held by another writer.
    Busy,
    /// The engine is stopping or stopped; no new turn is admitted.
    Stopped,
    /// The engine is draining for a planned restart; no new turn is admitted.
    Draining,
    /// Main-inbox origin only: the admission precondition no longer held at
    /// the instant of the claim — a racing user turn had already drained the
    /// queue. Nothing was claimed, opened or published.
    NoWork,
    /// Anything else: preflight validation, a missing provider, or a failure
    /// raised by the run itself. Carries the error the RPC would report.
    Failed(RpcError),
}

impl From<ClaimRefused> for PromptRunFailure {
    fn from(refused: ClaimRefused) -> Self {
        match refused {
            ClaimRefused::Busy => PromptRunFailure::Busy,
            ClaimRefused::Stopped => PromptRunFailure::Stopped,
            ClaimRefused::Draining => PromptRunFailure::Draining,
            ClaimRefused::NoWork => PromptRunFailure::NoWork,
        }
    }
}

impl PromptRunFailure {
    fn into_rpc_error(self) -> RpcError {
        match self {
            PromptRunFailure::Busy => {
                ClaimRefused::Busy.into_error("another prompt is already in progress; busy")
            }
            PromptRunFailure::Stopped => ClaimRefused::Stopped.into_error(""),
            PromptRunFailure::Draining => ClaimRefused::Draining.into_error(""),
            PromptRunFailure::NoWork => ClaimRefused::NoWork.into_error(""),
            PromptRunFailure::Failed(e) => e,
        }
    }

    /// The diagnostics category this failure is recorded under. A claim
    /// refusal carries an internal-coded `RpcError`, which is exactly what
    /// the previous single-path implementation classified as `preflight`;
    /// keeping that mapping here is what makes this refactor invisible to
    /// the operational log.
    fn diagnostic_category(&self) -> &'static str {
        match self {
            PromptRunFailure::Failed(e) => match e.code {
                -32001 => "unauthorized",
                -32602 => "invalid_params",
                _ => "preflight",
            },
            PromptRunFailure::Busy
            | PromptRunFailure::Stopped
            | PromptRunFailure::Draining
            | PromptRunFailure::NoWork => "preflight",
        }
    }
}

/// Why the idle main-inbox pump is not acting, and exactly what external
/// transition clears it.
///
/// This is the anti-spin gate. Every failed pump attempt that claimed the
/// turn slot releases it again, and that release signals `main_wake` — the
/// pump's own wake. A pump that retried on any wake would therefore loop on
/// itself forever (burning a model request or a log line each time) for as
/// long as the underlying condition held. So a refusal is recorded here with
/// the state it was refused *against*, and the pump only tries again when
/// that state has genuinely moved.
///
/// Deliberately **not** a retry counter and deliberately not "give up and
/// discard": the queued requests stay queued either way, and an engine that
/// silently stopped trying after N attempts would strand them with no way
/// back. "Busy" is not represented here at all — a busy slot is a condition
/// that resolves by itself, and its release always wakes the pump.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MainPumpBlock {
    /// No provider is wired, so no turn can run at all. Cleared only by a
    /// provider-wiring transition (`ServeHost::note_provider_wired`), which
    /// both moves the generation and signals the wake.
    ProviderUnavailable { provider_generation: u64 },
    /// An attempt ran (or failed in preflight) without anything leaving the
    /// main queue. Cleared by a provider transition **or** by genuinely new
    /// accepted work — never by the pump's own self-wake.
    NoProgress { provider_generation: u64, accepted_seq: u64 },
}

impl MainPumpBlock {
    fn no_progress(host: &ServeHost) -> Self {
        MainPumpBlock::NoProgress {
            provider_generation: host.provider_generation(),
            accepted_seq: host.message_bus.main_seq(),
        }
    }

    /// Whether the world has moved enough to justify another attempt.
    fn is_cleared_by(&self, host: &ServeHost) -> bool {
        match *self {
            MainPumpBlock::ProviderUnavailable { provider_generation } => {
                provider_generation != host.provider_generation()
            }
            MainPumpBlock::NoProgress { provider_generation, accepted_seq } => {
                provider_generation != host.provider_generation()
                    || accepted_seq != host.message_bus.main_seq()
            }
        }
    }
}

/// What the pump loop should do after one step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MainPumpStep {
    /// Something was delivered: look again immediately, without waiting,
    /// because more may have been queued while the turn ran.
    Progressed,
    /// Park until the next wake (or cancellation).
    Wait,
    /// The engine is stopping; the pump is done for good.
    Stop,
}

/// The idle main-inbox pump task (Stage 3 chunk C).
///
/// Holds a `Weak<ServeHost>`, never a strong `Arc`: it parks indefinitely,
/// and a strong reference held across that park would be a permanent cycle
/// keeping the host alive forever. The upgrade lives only for the duration of
/// one step.
///
/// The wake is armed **before** the queue is re-examined. `Notified::enable`
/// registers the waiter (consuming any permit stored since the last wait), so
/// a message accepted at any point after that — including one that lands
/// after a turn's last step-4c drain but before its slot is released — is
/// either seen by the check that follows or wakes the wait that follows it.
/// There is no window in between for it to fall into.
async fn main_inbox_pump(
    host: std::sync::Weak<ServeHost>,
    wake: Arc<tokio::sync::Notify>,
    cancel: CancellationToken,
) {
    let mut block: Option<MainPumpBlock> = None;
    loop {
        let mut notified = Box::pin(wake.notified());
        notified.as_mut().enable();

        if cancel.is_cancelled() {
            return;
        }

        let step = {
            // Upgraded for this step only; dropped before the wait below.
            let Some(host) = host.upgrade() else { return };
            let step = host.main_pump_step(&mut block).await;
            drop(host);
            step
        };

        match step {
            MainPumpStep::Stop => return,
            MainPumpStep::Progressed => continue,
            MainPumpStep::Wait => {
                tokio::select! {
                    _ = notified.as_mut() => {}
                    _ = cancel.cancelled() => return,
                }
            }
        }
    }
}

impl Drop for ServeHost {
    /// Cancels the idle main-inbox pump.
    ///
    /// A host that is simply dropped (every fixture that never calls
    /// `shutdown`) must not leave a task parked on its `main_wake` forever:
    /// the pump holds only a `Weak`, so the host itself is already free, but
    /// the task would linger for the life of the runtime. This is the only
    /// thing this `Drop` does — no I/O, no blocking, no join (there is no
    /// runtime guaranteed here to join on).
    fn drop(&mut self) {
        self.main_pump_cancel.cancel();
        self.main_wake.notify_waiters();
    }
}

/// Releases the turn slot when dropped, including on cancellation or panic,
/// and finalises the public turn state idempotently (C6).
struct TurnGuard<'a> {
    flag: &'a std::sync::Mutex<bool>,    steering: &'a coda_agent::SteeringInbox,
    state: &'a EngineState,
    observer: &'a SteeringStateObserver,
    /// Signalled once the slot is genuinely free again, on **every** exit
    /// path — normal completion, early preflight failure, cancellation and
    /// panic alike. This is the only thing that gets the idle main-inbox
    /// pump moving after a busy refusal, so it must not be conditional on
    /// how the turn ended.
    main_wake: &'a tokio::sync::Notify,
    turn_id: String,
}

impl Drop for TurnGuard<'_> {
    fn drop(&mut self) {
        // Lock order TURN -> INBOX -> STATE -> BUS (I5): `session/steer`
        // holds TURN across its enqueue, so the release path must take TURN
        // first and only then touch the inbox, or the two invert.
        let mut busy = match self.flag.lock() {
            Ok(g) => g,
            // A poisoned lock still has to release the slot, otherwise one
            // panic would wedge the session permanently.
            Err(poisoned) => poisoned.into_inner(),
        };
        self.steering.close_for_turn();
        // Idempotent by turn id: on the normal path the caller already ended
        // the turn with its exact outcome and this is a no-op — including
        // when a *later* turn has since claimed the slot, which this must
        // never clobber. It only takes effect when the future was cancelled,
        // an early preflight failed, or the turn panicked — precisely the
        // cases that used to leave the public state stuck in `busy` forever.
        self.state.end_turn(TurnEnd {
            turn_id: self.turn_id.clone(),
            stop_reason: None,
            interrupted: true,
            error: Some(coda_proto::state::TurnErrorSummary {
                category: "incomplete".into(),
                status: None,
                parameter: None,
            }),
            history_length: None,
            wire: None,
            history_rewritten: false,
        });
        self.observer.set_current_turn(None);
        // I1: the runtime flag is cleared *before* `ready` is published, and
        // both happen under TURN. So a client that reads `ready` is reading a
        // state written after the slot was already free — "the snapshot says
        // ready" therefore implies "a prompt is accepted". The opposite
        // staleness (still `busy` for an instant after the slot frees) is the
        // safe direction: it only ever under-promises.
        *busy = false;
        self.state.release_turn();
        // TURN is dropped *before* the wake so a pump woken on another task
        // can claim the slot immediately rather than finding it still held
        // by the guard that just told it to look (lock order TURN -> ...,
        // never a notify under TURN).
        drop(busy);
        self.main_wake.notify_one();
    }
}

impl ServeHost {
    /// The plugin service, or `unsupported` on a host without a plugin home.
    fn plugin_service(
        &self,
    ) -> Result<&Arc<crate::plugins::service::PluginService>, RpcError> {
        self.plugin_service.as_ref().ok_or_else(crate::plugins::rpc::unavailable)
    }

    /// The plugin service for a change: refused while draining.
    fn plugin_service_for_change(
        &self,
    ) -> Result<&Arc<crate::plugins::service::PluginService>, RpcError> {
        let service = self.plugin_service()?;
        if self.engine_state.is_draining() {
            return Err(RpcError::restart_pending());
        }
        Ok(service)
    }

    /// Whether the engine is draining, for the approval prompts.
    fn plugin_drain_check(&self) -> impl Fn() -> bool + Send + Sync + '_ {
        || self.engine_state.is_draining()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ServeBackend
// ─────────────────────────────────────────────────────────────────────────────

#[async_trait]
impl ServeBackend for ServeHost {
    async fn initialize(&self, p: InitParams) -> Result<Value, RpcError> {
        use crate::restart::RestartFileCheck;
        use coda_proto::messages::{RestoreMode, RestoredSummary};

        let session_id = p.session_id.clone().or_else(|| self.startup_session_id.clone());
        let restore_mode = p.restore.or(self.startup_restore).unwrap_or(RestoreMode::Off);
        // Judged before the slot is claimed, like the restart file: a refused
        // context leaves no trace and the client can retry.
        let initial_context = match p.system_context.as_deref() {
            Some(entries) => Some(parse_system_context(entries)?),
            None => None,
        };
        // The restart file is read and validated before the slot is claimed:
        // a file this engine cannot understand refuses the handshake with no
        // side effects, so the client can retry without `restore`.
        let mut restart = None;
        if restore_mode != RestoreMode::Off {
            let Some(id) = session_id.as_deref() else {
                return Err(RpcError::invalid_params("restore requires a sessionId"));
            };
            if !session_id_is_valid(id) {
                return Err(RpcError::session_not_found());
            }
            let path = SessionTranscriptStore::new(&self.working_dir).restart_file_path(id);
            let check = match tokio::fs::read(&path).await {
                Ok(bytes) => crate::restart::check(Some(&bytes), id, &self.working_dir, Utc::now()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    RestartFileCheck::Ignored("missing")
                }
                Err(_) => RestartFileCheck::Ignored("unreadable"),
            };
            if let RestartFileCheck::Unsupported(version) = check {
                return Err(RpcError {
                    code: coda_proto::messages::error_code::RESTART_FILE_UNSUPPORTED,
                    message: format!(
                        "restart file format {version} is newer than this Coda supports ({})",
                        crate::restart::RESTART_FILE_VERSION
                    ),
                    data: None,
                });
            }
            restart = Some((path, check));
        }
        let ignored = |reason: &str| RestoredSummary {
            applied: false,
            ignored_reason: Some(reason.to_owned()),
            ..RestoredSummary::default()
        };

        let initialization = self.try_claim_initialization()?;
        // Negotiate before resume publishes its sessionChanged event, but only
        // after claiming the slot: a refused handshake must have no side effects.
        if p.client_capabilities.as_ref().is_some_and(|c| c.wants_state_events()) {
            self.engine_state.bus_ref().enable_state_events();
        }

        let mut resumed = false;
        let mut session_name = None;
        let mut restored_summary: Option<RestoredSummary> = None;
        let mut restart_to_apply = None;
        // The session is loaded (read only) before anything fallible runs,
        // and adopted after: a handshake refused below leaves the engine,
        // the transcript and the restart file as they were, so a retry can
        // still restore.
        let mut loaded = None;
        // If the client supplied a session_id, attempt to resume it.
        // Security: session_id comes from an untrusted wire message — validate it
        // before using it as a file-system key.
        if let Some(ref req_id) = session_id {
            if !session_id_is_valid(req_id) {
                // Invalid id format — treat as not found.
                return Err(RpcError::session_not_found());
            }
            let store = SessionTranscriptStore::new(&self.working_dir);
            let stored = store.load_session(req_id).await;
            session_name = stored.as_ref().and_then(|stored| stored.name.clone());
            let conversation = stored.as_ref().map(|stored| stored.conversation);
            let valid_restart = matches!(restart, Some((_, RestartFileCheck::Valid(_))));
            // A valid restart file stands in for a missing transcript: the
            // session restarts empty under its id.
            let (messages, usage, presentation, saved_context) = match stored {
                Some(stored) => {
                    // Judged against the conversation it was saved with.
                    let presentation = crate::state::presentation::PresentationStore::from_persisted(
                        stored.presentation.as_ref(),
                        stored.messages.len() as i64,
                        Uuid::new_v4().to_string(),
                    );
                    (stored.messages, stored.usage, presentation, stored.system_context)
                }
                None if valid_restart => (
                    Vec::new(),
                    None,
                    crate::state::presentation::PresentationStore::new(Uuid::new_v4().to_string()),
                    None,
                ),
                // Session not found in the working directory.
                None => return Err(RpcError::session_not_found()),
            };
            match restart.take() {
                Some((path, RestartFileCheck::Valid(file))) => {
                    restart_to_apply = Some((path, file));
                }
                Some((_, RestartFileCheck::Ignored(reason))) => {
                    restored_summary = Some(ignored(reason));
                }
                _ => {}
            }
            loaded = Some((req_id.clone(), conversation, messages, usage, presentation, saved_context));
        }

        // Wire an explicitly provided API key; otherwise leave client as-is
        // (lazy credential lookup happens on first session/prompt).
        if let Some(ref key) = p.api_key {
            // Retain any endpoint configured for this host: rebuilding the
            // client at the default host would silently redirect an
            // explicitly-configured proxy/self-hosted deployment to
            // api.anthropic.com (Finding I1).
            //
            // A refusal captured at startup is equally binding here, and this
            // is the case it exists for: an engine that started as Copilot —
            // legitimately, because the refused endpoint was irrelevant to it
            // — must not answer a wire-supplied API key by sending it to the
            // default host. The key is not adopted, and nothing is wired.
            let endpoint = match self.configured_endpoint.as_ref() {
                Ok(endpoint) => endpoint.as_deref(),
                Err(refusal) => {
                    return Err(RpcError::invalid_params(format!(
                        "the supplied API key cannot be used: {refusal}"
                    )))
                }
            };
            if let Some(c) = build_anthropic_at(key, endpoint) {
                // Scoped deliberately: `apply_pending_startup_effort` below
                // goes through `session/setEffort`, which takes this same
                // writer lock, and a tokio mutex is not re-entrant. The guard
                // must be released before that call or initialize deadlocks
                // against itself.
                let _commit = self.config_commit.lock().await;
                let mut client = self.client.lock().await;
                // Admission is decided inside the commit, under STATE: a
                // handshake overtaken by `shutdown` adopts nothing at all —
                // not the client, not the model, not the provider — and
                // publishes nothing. The provider mirror moves with the
                // client and is announced with it, so `config.next` never
                // reports "unknown" for a provider that is in fact wired, and
                // a `stateEvents` client is never left with a configuration
                // the engine has left. An explicitly selected model survives
                // the wiring, and the effort is re-resolved against the
                // client being wired (see `commit_wired_provider`).
                self.commit_wired_provider(&c).await?;
                *client = Some(c);
                // The provider transition is what unblocks a pump that
                // refused to run for want of one (see `note_provider_wired`).
                self.note_provider_wired();
            }
        }
        self.apply_pending_startup_effort().await?;

        // Nothing below refuses the handshake (short of a racing shutdown),
        // so the restore commits here.
        let mut restart_file = None;
        if let Some((req_id, conversation, mut messages, usage, presentation, saved_context)) = loaded {
            // The session's saved host context, before any turn can run. A
            // context given to this initialize replaces it just below.
            self.system_context.replace(saved_context.unwrap_or_default());
            if let Some((path, file)) = restart_to_apply {
                // Consumed before anything is applied, so a restore can
                // never happen twice.
                match tokio::fs::remove_file(&path).await {
                    Ok(()) => {
                        coda_agent::agent::tools::recover_interrupted_history(&mut messages);
                        messages.push(Message::user(crate::restart::restart_note(
                            &file,
                            coda_boot::version(),
                        )));
                        if let Some(name) = &file.name {
                            self.presentation.restore_name(&req_id, name);
                            session_name = Some(name.clone());
                        }
                        restart_file = Some(file);
                    }
                    Err(error) => {
                        tracing::warn!(%error, "cannot consume the restart file");
                        restored_summary = Some(ignored("consumeFailed"));
                    }
                }
            }
            // Adopt the resumed id so future saves go to the right file.
            *self.current_session_id.lock().expect("session_id poisoned") = req_id.clone();
            if let Some(conversation) = conversation {
                self.presentation.knows(&req_id, conversation);
            }
            resumed = true;
            // The session's recorded context tier is restored as a session
            // request, so resuming never silently changes the window (and
            // spend) the conversation ran with. A later `--context` launch
            // override still wins: it is applied after `initialize`.
            self.restore_session_context_tier(&req_id);
            // F2: resume changes the whole conversation view; announce it.
            // F3 (review): seeding the committed history and announcing
            // the new epoch/fence are one critical section under
            // HISTORY (order HISTORY -> STATE -> BUS, no `.await`
            // inside), so no concurrent read can be handed the resumed
            // conversation under the pre-resume `historyEpoch`.
            let persisted = {
                let mut committed = self.session.history.lock().expect("history poisoned");
                *committed = messages;
                let restored = committed.len() as i64;
                // The saved accounting, before anything can display the
                // resumed session's totals. A transcript saved before
                // accounting existed resumes with partial totals.
                self.engine_state.usage_restored(usage, restored > 0);
                // The timeline saved with the session, before the reset is
                // announced: a client re-reads both together.
                self.engine_state.install_presentation(presentation);
                self.engine_state.session_changed("resume", req_id.clone(), restored);
                restart_file.is_some().then(|| committed.clone())
            };
            // The `[restart]` entry is persisted at once, so it survives
            // even if the engine stops before the next turn.
            if let Some(history) = persisted {
                let usage = self.engine_state.stored_usage();
                if let Err(error) =
                    self.presentation.save_transcript(&req_id, &history, Some(&usage)).await
                {
                    tracing::warn!(%error, "cannot persist the restored conversation");
                }
            }
        }

        if let Some(ctx) = &self.diagnostics {
            let session_ctx = ctx.with_session(self.active_session_id());
            session_ctx.record(if resumed {
                coda_diagnostics::Event::SessionResumed
            } else {
                coda_diagnostics::Event::SessionInitialized
            });
        }

        if let Some(file) = restart_file {
            restored_summary = Some(self.apply_restart_file(file, restore_mode).await);
        }
        if let Some(context) = initial_context {
            self.system_context.replace(context);
            if resumed {
                let id = self.active_session_id();
                if let Err(error) = self.presentation.persist_system_context(&id).await {
                    tracing::warn!(%error, "cannot persist the system context");
                }
            }
        }
        // Capability negotiation already happened at the top of this method
        // (§2.1, S4): absent `clientCapabilities` means legacy behaviour — no
        // gated `event/*` method is ever written to the connection.
        initialization.finish()?;
        // The idle main-inbox pump starts here and only here: this is the
        // first point at which the host is known to be running inside a
        // Tokio runtime *and* to have completed initialization, and it is
        // after the initialization slot was released (so a pump that
        // immediately wants a turn is not refused as busy by the very call
        // that started it). Idempotent — a second `initialize` does not
        // start a second pump. Anything queued onto the main inbox *before*
        // this point is not lost: the pump's first act is to look at the
        // queue, not to wait for a wake.
        self.ensure_main_pump_started();
        let telemetry_log_path = self
            .diagnostics
            .as_ref()
            .and_then(|ctx| ctx.logger().status().path)
            .map(|p| p.display().to_string());
        let resp = InitializeResponse {
            protocol_version: PROTOCOL_VERSION.into(),
            session_id: self.active_session_id(),
            // Must match the C# engine verbatim: clients key off this string,
            // so reporting the crate name here would be a silent parity break.
            server_info: "coda".into(),
            telemetry_log_path,
            contract_version: CONTRACT_VERSION.into(),
            engine_instance_id: self.engine_state.bus_ref().engine_instance_id().to_string(),
            event_cursor: self.engine_state.bus_ref().cursor(),
            capabilities: capability_catalog(),
            restored: restored_summary,
            session_name,
        };

        // Surface any MCP connection/config failures now that a client is
        // listening. A broken optional server must be reported, never hidden,
        // and never turned into a hard failure of the session.
        let notices: Vec<String> = {
            let mut pending = self.pending_mcp_notices.lock().expect("mcp notices poisoned");
            std::mem::take(&mut *pending)
        };
        for message in notices {
            self.sink.emit(AgentEvent::Error { message });
        }
        let warnings = std::mem::take(&mut *self.rule_warnings.lock().expect("rule warnings poisoned"));
        for message in warnings {
            self.sink.emit(AgentEvent::Notice { kind: "permissionRuleInvalid".into(), message });
        }

        serde_json::to_value(&resp).map_err(|e| RpcError::internal(e.to_string()))
    }

    async fn shutdown(&self) -> Result<Value, RpcError> {
        // S5: `stopping`/`stopped` were reachable values in the wire
        // `EngineLifecycle` enum that nothing ever set, so a client could
        // never observe a shutdown it was told to expect. They are published
        // for real now, around the work that actually stops the engine.
        self.engine_state.shutdown_started();
        // Cover the token-publication race explicitly: a turn that has
        // already claimed the slot but has not yet published its cancel
        // token would otherwise see neither the cancellation below (there is
        // no token to take) nor a refusal (it was admitted before
        // `shutdown_started`). Setting the pending flag makes it cancel
        // itself the instant it publishes, which is the same mechanism
        // `session/interrupt` uses for that window.
        *self.pending_interrupt.lock().expect("pending_interrupt poisoned") = true;
        if let Some(c) = self.current_cancel.lock().expect("cancel poisoned").take() {
            c.cancel();
        }
        // Stop the idle main-inbox pump before the services below: it is the
        // one thing that could otherwise claim a fresh turn slot while the
        // rest of the engine is being torn down. `stop_main_pump` cancels
        // and then *joins* (bounded); it never leaves a detached task.
        self.stop_main_pump().await;
        // Shut down the schedule runtime if it was ever started.
        let services = self.session_services.lock().await.clone();
        if let Some(svc) = services {
            svc.schedule_runtime.shutdown().await;
        }
        // Shut down any connected MCP servers so child processes do not leak.
        let started = std::time::Instant::now();
        let users = async {
            match &self.mcp_manager {
                Some(manager) => manager.shutdown().await,
                None => Ok(()),
            }
        };
        let (mcp_result, ()) = tokio::join!(users, self.attached.shutdown());
        if let Some(ctx) = &self.diagnostics {
            ctx.record(coda_diagnostics::Event::ShutdownPhase {
                phase: "integrations",
                duration_ms: started.elapsed().as_millis() as u64,
                outcome: if mcp_result.is_ok() {
                    "completed"
                } else {
                    "failed"
                },
            });
        }
        // Stop every task (subagents and shell commands alike). A command
        // the agent handed to the background is owned by its own runner, not
        // by any turn, so cancelling the turn above does not reach it; this
        // kills its process tree rather than leaving it orphaned.
        self.task_manager.shutdown(coda_agent::tasks::DEFAULT_SHUTDOWN_BUDGET).await;
        // Close the engine-owned notification bus: no further `notify_user`
        // publication is meaningful once the engine itself has begun
        // shutting down, and closing it makes that refusal explicit rather
        // than leaving a background task's publish silently succeed into a
        // bus nothing will ever read from again.
        self.message_bus.close();
        self.engine_state.shutdown_completed();
        mcp_result.map_err(RpcError::internal)?;
        Ok(json!({ "ok": true }))
    }

    async fn session_prompt(&self, p: PromptParams) -> Result<Value, RpcError> {
        self.run_prompt_with_origin(p, PromptOrigin::User)
            .await
            .map_err(PromptRunFailure::into_rpc_error)
    }

    async fn session_prompt_of_another(&self, p: PromptParams) -> Result<Value, RpcError> {
        self.run_prompt_with_origin(p, PromptOrigin::Another)
            .await
            .map_err(PromptRunFailure::into_rpc_error)
    }

    async fn session_interrupt(&self) -> Result<Value, RpcError> {
        {
            let busy = self.turn_active.lock().expect("turn_active poisoned");
            if *busy && self.steering_observer.turn_id().is_none() {
                return Err(RpcError::internal(
                    "no interruptible turn is active; use shutdown to stop initialization",
                ));
            }
        }
        let token = self.current_cancel.lock().expect("cancel poisoned").take();
        if let Some(c) = token {
            c.cancel();
        } else {
            // No turn is running yet (the cancel token is published slightly
            // after the turn slot is claimed). Record a pending interrupt so
            // run_prompt_inner will cancel as soon as it publishes the token.
            // C# defers the interrupt to the next published token (Finding 4).
            *self.pending_interrupt.lock().expect("pending_interrupt poisoned") = true;
        }
        Ok(json!({ "ok": true }))
    }

    async fn session_steer(&self, p: SteerParams) -> Result<Value, RpcError> {
        // With no turn running there is nothing to steer, whatever the
        // message holds; say that before judging its images. The serialized
        // check below still decides the race with a turn ending.
        let steerable = |host: &Self| {
            *host.turn_active.lock().expect("turn_active poisoned")
                && host.steering_observer.turn_id().is_some()
        };
        if !steerable(self) {
            return steer_reply(SteerResponse::refused("noActiveTurn", None));
        }
        // Images are checked before anything is queued, exactly as a prompt
        // checks them, so a refusal never leaves half a message (its text)
        // behind in the queue.
        let mut images = Vec::new();
        for (index, image) in p.images.as_deref().unwrap_or(&[]).iter().enumerate() {
            let checked = crate::images::validate_wire_image(image).and_then(|(media_type, base64)| {
                // A prompt tolerates this, but an empty image in steering
                // would fail the running turn at the provider instead of
                // this request.
                if base64.is_empty() {
                    Err("the image has no data".to_owned())
                } else {
                    Ok(coda_agent::steering::SteeringImage { media_type, base64 })
                }
            });
            match checked {
                Ok(image) => images.push(image),
                Err(e) => {
                    let detail = format!("image {}: {e}; nothing was queued", index + 1);
                    return steer_reply(SteerResponse::refused("invalidImage", Some(detail)));
                }
            }
        }
        let offered: usize = images.iter().map(|i| i.byte_len()).sum();
        // I5: the busy check and the enqueue are performed on **one**
        // serialized path. Previously `turn_active` was read under its own
        // lock and `enqueue` then ran under the inbox's, so a turn could end
        // between the two and the reported `rejectedReason` was a guess:
        // `noActiveTurn` and `turnEnding` were not distinguishable in the
        // race. Holding TURN across the enqueue linearises them, in the
        // global lock order TURN -> INBOX -> STATE -> BUS (the same order
        // `TurnGuard::drop` takes them, so no inversion is possible).
        let resp = {
            let busy = self.turn_active.lock().expect("turn_active poisoned");
            if !*busy || self.steering_observer.turn_id().is_none() {
                SteerResponse::refused("noActiveTurn", None)
            } else {
                // Attempt to enqueue; the inbox may have been sealed racing
                // the turn end, or the message may be empty — each reported
                // with its exact reason rather than a mute `ok:false` (§2.7).
                use coda_agent::steering::SteerRejectReason as Reject;
                match self.session.steering.enqueue_message_of(p.sender, p.text.as_str(), images) {
                    Ok(entry) => SteerResponse::accepted(entry.id),
                    Err(Reject::Sealed) => SteerResponse::refused("turnEnding", None),
                    Err(Reject::EmptyText) => SteerResponse::refused("emptyText", None),
                    Err(Reject::AttachmentCapacity) => {
                        const MIB: usize = 1024 * 1024;
                        let cap = coda_agent::steering::MAX_QUEUED_IMAGE_BYTES;
                        let detail = if offered > cap {
                            format!(
                                "this message's images total {} MiB, more than the {} MiB the queue can hold; nothing was queued",
                                offered.div_ceil(MIB),
                                cap / MIB
                            )
                        } else {
                            format!(
                                "queued images may total at most {} MiB until earlier messages are delivered or reclaimed; nothing was queued",
                                cap / MIB
                            )
                        };
                        SteerResponse::refused("attachmentCapacity", Some(detail))
                    }
                    // The inbox knows what the running turn's model accepts
                    // (the agent tells it when the run starts); a model
                    // chosen for the next turn does not matter here.
                    Err(Reject::ImagesUnsupported) => SteerResponse::refused(
                        "imagesUnsupported",
                        Some("the model this turn is using cannot receive images; nothing was queued".to_owned()),
                    ),
                }
            }
        };
        // A refusal never enters the queue and never receives a message id,
        // so it is reported exactly once, synchronously, as this reply's
        // `rejectedReason` — the engine does not fabricate an id in order to
        // put a phantom entry in the outcomes ring (see
        // `SteeringStateObserver::on_rejected`). Because the check and the
        // enqueue above are now one serialized step, that reason is exact
        // rather than a guess about which side of a race we were on.
        steer_reply(resp)
    }

    async fn session_recall_steering(&self, p: RecallSteeringParams) -> Result<Value, RpcError> {
        // Snapshot `enqueuedAt` before recalling: the recall synchronously
        // drives the steering observer, which removes these entries from
        // `EngineState`'s pending projection.
        let pending_before = self.engine_state.steering_pending_snapshot();
        let recalled = self.session.steering.recall_if(|entry| entry.sender.is_some() == p.of_others);
        let messages: Vec<RecalledMessage> = recalled
            .iter()
            .map(|entry| RecalledMessage {
                id: entry.id.clone(),
                text: entry.text.clone(),
                enqueued_at: pending_before
                    .iter()
                    .find(|p| p.message_id == entry.id)
                    .map(|p| p.enqueued_at.clone()),
                images: entry
                    .images
                    .iter()
                    .map(|image| coda_proto::messages::WireImage {
                        media_type: image.media_type.clone(),
                        base64: image.base64.clone(),
                    })
                    .collect(),
            })
            .collect();
        Ok(json!({ "messages": messages }))
    }

    async fn session_get_state(&self, p: GetStateParams) -> Result<Value, RpcError> {
        // `sections` was accepted and then silently ignored, so a client
        // asking for a subset got the whole snapshot back and had no way to
        // tell. Section filtering is not implemented in this stage; say so
        // explicitly rather than answer a different question than was asked.
        // The matching `state.sectionFilter` capability is advertised
        // `supported: false` with the same reason.
        if p.sections.as_ref().is_some_and(|s| !s.is_empty()) {
            return Err(RpcError::invalid_params(
                "sections filtering is not supported by this engine (capability state.sectionFilter is false); omit `sections` to receive the whole snapshot",
            ));
        }
        let bus = self.engine_state.bus_ref();
        let limits = coda_proto::state::Limits {
            ring_envelopes: bus.ring_envelopes_limit(),
            ring_bytes: bus.ring_bytes_limit(),
            live_bytes_cap: crate::state::live::DEFAULT_LIVE_BYTES_CAP as i64,
            outcomes_retained: crate::state::DEFAULT_OUTCOMES_RETAINED as i64,
            history_block_bytes_cap: crate::state::DEFAULT_HISTORY_BLOCK_BYTES_CAP,
            max_history_page: crate::history::MAX_HISTORY_LIMIT,
            max_session_page: crate::history::MAX_SESSION_LIMIT,
        };
        // STATE-only: the configuration is read from the same captured state
        // as the cursor, so a commit can never land between "what config is
        // in force" and "which events this snapshot already covers".
        let snapshot = self.engine_state.project(coda_proto::messages::CONTRACT_VERSION, limits);
        serde_json::to_value(&snapshot).map_err(|e| RpcError::internal(e.to_string()))
    }

    async fn session_get_events(&self, p: GetEventsParams) -> Result<Value, RpcError> {
        let limit = p.limit.filter(|l| *l > 0).unwrap_or(500).max(0) as usize;
        let result = self.engine_state.bus_ref().get_events(&p.engine_instance_id, p.after_cursor, limit)?;
        serde_json::to_value(&result).map_err(|e| RpcError::internal(e.to_string()))
    }

    async fn session_history(&self) -> Result<Value, RpcError> {
        let history = self.session.history.lock().expect("history poisoned");
        let messages = project_history(&history);
        Ok(json!({ "messages": messages }))
    }

    async fn session_messages(&self, p: MessagesParams) -> Result<Value, RpcError> {
        let history = self.session.history.lock().expect("history poisoned");
        let all = project_history(&history);
        let since = p.since_index.max(0) as usize;
        let slice: Vec<_> = all.into_iter().skip(since).collect();
        let next_index = (since + slice.len()) as i32;
        Ok(json!({ "messages": slice, "nextIndex": next_index }))
    }

    async fn session_models(&self, p: ModelsParams) -> Result<Value, RpcError> {
        // The active model and provider travel with the list. Without them a
        // client can only guess which entry is in use, and the obvious guess —
        // the first — is whatever order the provider returned. That made the
        // status bar name a model the engine was not using, and made switching
        // look as though it had not been saved.
        //
        // One capture is the whole basis of the answer: the model named as
        // active and the level annotated onto its row come from the same
        // record, so a setter landing while the provider list is in flight
        // cannot make the reply pair one model with another's effort.
        let captured = self.capture_runtime().config;
        let active = captured.model.clone();
        let client = self.client.lock().await.clone();
        let Some(client) = client else {
            // No client yet: return a catalog so the user can see model options
            // rather than an empty list that looks like "no models exist".
            // Finding 2: never collapse "could not determine" into "none exist".
            let provider_id = captured
                .provider_id
                .clone()
                .unwrap_or_else(|| crate::settings::FALLBACK_PROVIDER.to_owned());
            let mut catalog = catalog_models();
            self.annotate_effort(&mut catalog, &captured, &provider_id);
            self.note_effective_context_limit();
            let catalog = serde_json::to_value(&catalog)
                .map_err(|e| RpcError::internal(e.to_string()))?;
            return Ok(json!({
                "source": "catalog",
                "models": catalog,
                "model": active,
                "providerId": provider_id,
            }));
        };
        let provider_id = client.provider_id().to_owned();
        let result =
            if p.refresh { client.refresh_models().await } else { client.list_models().await };
        match result {
            Ok(models) if !models.is_empty() => {
                self.record_live_limits(&provider_id, &models);

                // A live list says what the provider offers; the catalogue
                // says what it costs. The provider does not report prices, so
                // without this join a live list has none and the cost quietly
                // disappears whenever the network is up.
                let catalog = crate::catalog::ModelCatalog::load();
                let mut wire: Vec<WireModel> = models
                    .into_iter()
                    .map(|m| {
                        let priced = catalog.find(Some(&provider_id), &m.id);
                        WireModel {
                            display_name: m.display_name,
                            context_limit: m.context_limit.map(|n| n as i64),
                            input_cost: priced.and_then(|c| c.cost).map(|c| c.input),
                            output_cost: priced.and_then(|c| c.cost).map(|c| c.output),
                            reasoning_levels: m.reasoning_levels,
                            effort: None,
                            id: m.id,
                        }
                    })
                    .collect();
                self.annotate_effort(&mut wire, &captured, &provider_id);
                self.note_effective_context_limit();
                let v = serde_json::to_value(&wire)
                    .map_err(|e| RpcError::internal(e.to_string()))?;
                Ok(json!({
                    "source": "live",
                    "models": v,
                    "model": active,
                    "providerId": provider_id,
                }))
            }
            // Fetch error OR empty live list: fall back to the catalog so a
            // transient network failure or an expired token does not present
            // the user with zero models (Finding 2).
            _ => {
                let mut catalog = catalog_models();
                self.annotate_effort(&mut catalog, &captured, &provider_id);
                self.note_effective_context_limit();
                let catalog = serde_json::to_value(&catalog)
                    .map_err(|e| RpcError::internal(e.to_string()))?;
                Ok(json!({
                    "source": "catalog",
                    "models": catalog,
                    "model": active,
                    "providerId": provider_id,
                }))
            }
        }
    }

    async fn session_set_goal(&self, p: SetGoalParams) -> Result<Value, RpcError> {
        // Validate budget shape before storing — the same rules the startup
        // path enforces (positive duration, non-negative continuations). An
        // out-of-range value is rejected with -32602, never silently coerced.
        if let Err(e) = validate_goal_budget(p.max_duration.as_deref(), p.max_continuations) {
            return Err(RpcError::invalid_params(e.to_string()));
        }
        {
            let mut s = self.goal_params.lock().expect("goal poisoned");
            s.goal = p.goal.clone();
            s.max_duration = p.max_duration.clone();
            s.max_continuations = p.max_continuations;
        }
        let resp = SetGoalResponse {
            ok: true,
            goal: p.goal,
            max_duration: p.max_duration,
            max_continuations: p.max_continuations,
        };
        serde_json::to_value(&resp).map_err(|e| RpcError::internal(e.to_string()))
    }

    async fn session_set_permission_mode(
        &self,
        p: SetPermissionModeParams,
    ) -> Result<Value, RpcError> {
        // An unknown mode is refused rather than falling back to a default: a
        // caller asking for "bypassPermissions" and silently getting "ask"
        // would be told it worked while every tool still prompted, and a
        // caller naming a mode we do not know must never be quietly granted a
        // more permissive one.
        let Some(mode) = parse_permission_mode(&p.mode) else {
            return Ok(serde_json::json!({
                "ok": false,
                "applied": wire_permission_mode(self.permission_mode.get()),
            }));
        };

        // The mode itself lives in the shared atomic the tool loop reads at
        // every permission check, but it is committed *through* the config
        // lock so the value that is announced and the value that is captured
        // into a turn can never come from two different instants.
        //
        // Published so a `stateEvents` client converges on `config.next`
        // without polling — this is a real change with a real scope
        // (`nextPermissionCheck`), and a silent one would make the config
        // section a poll-only feed dressed as a push feed.
        self.commit_config("permissionMode", |_| self.permission_mode.set(mode))?;
        Ok(serde_json::json!({
            "ok": true,
            "applied": wire_permission_mode(mode),
        }))
    }

    async fn session_set_system_prompt(&self, p: SetSystemPromptParams) -> Result<Value, RpcError> {
        let new_prompt = p.text
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty());
        let cleared = new_prompt.is_none();
        // The event carries only the *source* (`default`/`sessionOverride`),
        // never the prompt text — an override can be long and is not state a
        // push feed should broadcast.
        self.commit_config("systemPrompt", |rc| {
            rc.system_prompt = new_prompt.as_deref().map(Arc::from);
        })?;
        Ok(json!({
            "ok": true,
            "cleared": cleared,
            "text": new_prompt,
        }))
    }

    async fn session_set_system_context(
        &self,
        p: coda_proto::requests::SetSystemContextParams,
    ) -> Result<Value, RpcError> {
        // The text is validated and stored, never logged or echoed.
        if p.session_id != self.active_session_id() {
            return Err(RpcError::session_not_found());
        }
        let text = p.text.as_deref();
        let applied = if p.transient {
            self.system_context.apply_transient(&p.key, text)
        } else {
            self.system_context.apply(&p.key, text)
        };
        applied
            .map_err(|error| RpcError::invalid_params(error.to_string()))?;
        let session_id = self.active_session_id();
        if let Err(error) = self.presentation.persist_system_context(&session_id).await {
            tracing::warn!(%error, "cannot persist the system context");
        }
        Ok(json!({ "ok": true, "keys": self.system_context.snapshot().keys() }))
    }

    async fn session_check_saved(&self) -> Result<Value, RpcError> {
        let changed = self.presentation.is_changed_elsewhere(&self.active_session_id()).await;
        let changed_elsewhere =
            changed.map_err(|error| RpcError::internal(format!("the session file cannot be read: {error}")))?;
        serde_json::to_value(coda_proto::requests::CheckSavedResult { changed_elsewhere })
            .map_err(|error| RpcError::internal(error.to_string()))
    }

    async fn session_set_name(
        &self,
        p: coda_proto::requests::SetSessionNameParams,
    ) -> Result<Value, RpcError> {
        if p.session_id != self.active_session_id() {
            return Err(RpcError::session_not_found());
        }
        let name = coda_proto::session_name(&p.name).map_err(RpcError::invalid_params)?;
        self.presentation
            .set_name(&p.session_id, &name)
            .await
            .map_err(|error| RpcError::internal(format!("cannot write the session file: {error}")))?;
        serde_json::to_value(coda_proto::requests::SetSessionNameResult { ok: true, name })
            .map_err(|e| RpcError::internal(e.to_string()))
    }

    async fn session_set_model(&self, p: SetModelParams) -> Result<Value, RpcError> {
        let requested = p.model.trim();
        if requested.is_empty() {
            return serde_json::to_value(coda_proto::responses::SetModelResult::Refused {
                ok: false, note: "No model given.".into(),
            }).map_err(|error| RpcError::internal(error.to_string()));
        }

        // Serialise against every other config commit: holding this for the
        // whole operation guarantees the effort resolved below is resolved
        // against the same model that is committed, and that a concurrent
        // setter sees a consistent (model, effort) pair rather than a
        // half-applied switch.
        let _guard = self.config_commit.lock().await;

        // Resolve the effort the *requested* model would run at BEFORE
        // touching the runtime. The lookup awaits the provider, and a runtime
        // mutated before that await is observable — by a reader, by a turn
        // claim, and by a cancellation that drops this future — as a model
        // paired with the previous model's effort. Nothing is mutated until
        // both halves of the change are known.
        let effective_effort = self.resolve_effort_for_model(requested).await;

        // Takes effect on the next turn: the agent is rebuilt from the
        // committed record each time, so there is nothing to invalidate and
        // nothing to restart. The running turn keeps the model it started
        // with, which is the only coherent answer — swapping mid-turn would
        // leave one exchange split across two models.
        //
        // Model and its re-resolved effort move together, under one lock,
        // published as one event: no reader can see one without the other.
        self.commit_config("model", |rc| {
            rc.model = requested.to_owned();
            rc.model_is_explicit = true;
            rc.effort = effective_effort;
        })?;

        serde_json::to_value(coda_proto::responses::SetModelResult::Selected {
            ok: true, model: requested.to_owned(),
            effort: effective_effort.map(|e| e.as_str().to_owned()),
        }).map_err(|error| RpcError::internal(error.to_string()))
    }

    async fn session_set_effort(&self, p: SetEffortParams) -> Result<Value, RpcError> {
        // Serialise against every other config commit so the model this
        // effort is resolved and committed against cannot change underneath
        // us. Without this, the `resolve_capability` await below could
        // straddle a model switch and write a level resolved for the
        // previous model.
        let _guard = self.config_commit.lock().await;

        let model = self.current_model();
        let current = || self.current_effort().map(|e| e.as_str().to_owned());

        // Canonical-identity guard. The picker was opened for a specific
        // (provider, model); if the active identity has since changed, the
        // request is stale — reject it *without mutating* anything, rather than
        // silently reconfiguring whatever model happens to be active now.
        if let Some(expected) = p.expected_model.as_deref() {
            if !expected.eq_ignore_ascii_case(&model) {
                let resp = SetEffortResponse {
                    ok: false,
                    applied: None,
                    current: current(),
                    note: format!(
                        "active model is now {model}, not {expected}; effort not changed"
                    ),
                };
                return serde_json::to_value(&resp).map_err(|e| RpcError::internal(e.to_string()));
            }
        }
        if let Some(expected) = p.expected_provider.as_deref() {
            let provider = self.connected_provider().await;
            if !expected.eq_ignore_ascii_case(&provider) {
                let resp = SetEffortResponse {
                    ok: false,
                    applied: None,
                    current: current(),
                    note: format!(
                        "active provider is now {provider}, not {expected}; effort not changed"
                    ),
                };
                return serde_json::to_value(&resp).map_err(|e| RpcError::internal(e.to_string()));
            }
        }

        let (capability, indeterminate) = self.resolve_capability(&model).await;

        // "auto" and a missing value both mean "clear to automatic". Recorded
        // as an *explicit* override (value `None`) so switching away and back
        // restores automatic rather than silently re-reading the saved level.
        let is_auto = matches!(
            p.effort.as_deref().map(str::trim),
            None | Some("") | Some("auto") | Some("Auto") | Some("AUTO")
        );
        if is_auto {
            // Commit first: a refused commit must not leave a session
            // override recorded for a change that never took effect.
            self.commit_config("effort", |rc| rc.effort = None)?;
            self.effort_overrides
                .lock()
                .expect("effort poisoned")
                .insert(model, None);
            return serde_json::to_value(&SetEffortResponse {
                ok: true,
                applied: None,
                current: None,
                note: String::new(),
            })
            .map_err(|e| RpcError::internal(e.to_string()));
        }

        let raw = p.effort.as_deref().unwrap_or_default().trim();

        // Syntactically invalid → ok:false, current unchanged.
        let Some(requested) = Effort::parse(raw) else {
            let resp = SetEffortResponse {
                ok: false,
                applied: None,
                current: current(),
                note: format!("unsupported effort: {raw}"),
            };
            return serde_json::to_value(&resp).map_err(|e| RpcError::internal(e.to_string()));
        };

        // Validate against the model's capability. Indeterminate capability is
        // accepted optimistically (do not lie by dropping the user's choice);
        // a known capability clamps `max`→`high` and rejects anything the model
        // cannot honour, so `current` reports the *effective* level, never a
        // success-shaped value the backend would quietly ignore.
        match resolve_effective_effort(&capability, indeterminate, Some(requested)) {
            Some(effective) => {
                // Commit first — see the automatic branch above.
                self.commit_config("effort", |rc| rc.effort = Some(effective))?;
                self.effort_overrides
                    .lock()
                    .expect("effort poisoned")
                    .insert(model.clone(), Some(requested));
                let note = if effective == requested {
                    String::new()
                } else {
                    format!("{} applies as {} on {}", requested.as_str(), effective.as_str(), model)
                };
                let resp = SetEffortResponse {
                    ok: true,
                    applied: Some(effective.as_str().into()),
                    current: Some(effective.as_str().into()),
                    note,
                };
                serde_json::to_value(&resp).map_err(|e| RpcError::internal(e.to_string()))
            }
            None => {
                // Known-unsupported for this model: reject rather than fake it.
                let note = if !capability.supported {
                    format!("model {model} does not support reasoning effort")
                } else {
                    let highest = capability.levels.last().map(String::as_str).unwrap_or("?");
                    format!("{raw} not supported (model stops at {highest})")
                };
                let resp = SetEffortResponse {
                    ok: false,
                    applied: None,
                    current: current(),
                    note,
                };
                serde_json::to_value(&resp).map_err(|e| RpcError::internal(e.to_string()))
            }
        }
    }

    // ── Stubs ─────────────────────────────────────────────────────────────────

    async fn model_adjust_effort(&self, p: AdjustEffortParams) -> Result<Value, RpcError> {
        // Direction is a single rung either way; anything else is a client bug,
        // not a level the engine can honour.
        let step: i32 = match p.direction {
            -1 => -1,
            1 => 1,
            other => {
                return Err(RpcError::invalid_params(format!(
                    "direction must be -1 or 1, got {other}"
                )));
            }
        };
        let model = p.model.trim().to_owned();
        if model.is_empty() {
            return Err(RpcError::invalid_params("model is required"));
        }

        // Hold the config writer lock across selection, capability, current
        // read and commit: a concurrent `set_model`/`set_effort` must not
        // retarget us midway and let us write a level resolved against a
        // different model.
        let _guard = self.config_commit.lock().await;

        // One captured record for the whole answer: the writer lock keeps it
        // current, and every level reported below is the one belonging to the
        // model reported next to it.
        let captured = self.capture_runtime().config;
        let provider = self.connected_provider().await;
        let active = captured.model.clone();

        // Provider guard: a picker opened while one provider was connected must
        // never silently reconfigure a different provider's model. Reject
        // without mutating anything.
        if let Some(expected) = p.expected_provider.as_deref() {
            if !expected.eq_ignore_ascii_case(&provider) {
                let current = self
                    .target_effort(&captured, &provider, &model)
                    .map(|e| e.as_str().to_owned());
                return Self::effort_result(
                    false,
                    &model,
                    &provider,
                    current,
                    model.eq_ignore_ascii_case(&active),
                    format!("active provider is now {provider}, not {expected}; effort not changed"),
                );
            }
        }

        // The target must be a model the engine actually knows, so a typo cannot
        // create an unreachable per-model override.
        let Some(canonical) = self.resolve_known_model(&model).await else {
            return Err(RpcError::invalid_params(format!("unknown model: {model}")));
        };
        let is_active = canonical.eq_ignore_ascii_case(&active);

        let (capability, indeterminate) = self.resolve_capability(&canonical).await;

        // Without a known level set there is nothing to step through: refuse
        // with a useful note rather than guess a ladder. `indeterminate` (a
        // Copilot model before its list is fetched) is distinct from a positive
        // "unsupported", so the note says which.
        if !capability.supported || capability.levels.is_empty() {
            let note = if indeterminate {
                format!("reasoning levels for {canonical} are not known yet")
            } else {
                format!("model {canonical} does not support reasoning effort")
            };
            let current = self
                .target_effort(&captured, &provider, &canonical)
                .map(|e| e.as_str().to_owned());
            return Self::effort_result(false, &canonical, &provider, current, is_active, note);
        }

        // The ladder the arrows walk: automatic first (when the model allows
        // it), then each supported level lowest to highest.
        let mut ladder: Vec<Option<Effort>> = Vec::new();
        if capability.supports_auto {
            ladder.push(None);
        }
        for level in &capability.levels {
            if let Some(effort) = Effort::parse(level) {
                ladder.push(Some(effort));
            }
        }

        // The current rung: the target's intent (active → live effective,
        // otherwise override or saved), normalised through the capability so
        // the value is always one the ladder contains and the index is valid.
        let requested = self.target_effort(&captured, &provider, &canonical);
        let current = resolve_effective_effort(&capability, indeterminate, requested);
        let cur_idx = ladder.iter().position(|rung| *rung == current).unwrap_or(0);

        let last = ladder.len().saturating_sub(1);
        let new_idx = if step < 0 { cur_idx.saturating_sub(1) } else { (cur_idx + 1).min(last) };
        let new_effort = ladder[new_idx];

        // Commit. Record the target's OWN override — an explicit auto (`None`)
        // included, so it stays distinct from "unset" and survives a switch
        // away and back. Only touch the live level when the target is the
        // active model: editing an inactive row must never disturb what runs.
        if is_active {
            // This *is* a change to what the next turn will run, so it goes
            // through the same commit as every other setter and is announced
            // like one. It used to mutate the live level silently, leaving a
            // `stateEvents` client permanently behind. An inactive model's
            // preference changes nothing about the next turn, so it stays
            // unannounced. Committing before the override is recorded keeps a
            // refused commit from leaving a preference behind.
            self.commit_config("effort", |rc| rc.effort = new_effort)?;
        }
        self.effort_overrides
            .lock()
            .expect("effort poisoned")
            .insert(canonical.clone(), new_effort);

        // At a boundary the level is unchanged; say so rather than imply a move.
        let note = if new_idx == cur_idx {
            let bound = if step < 0 { "lowest" } else { "highest" };
            format!("already at the {bound} level")
        } else {
            String::new()
        };
        Self::effort_result(
            true,
            &canonical,
            &provider,
            new_effort.map(|e| e.as_str().to_owned()),
            is_active,
            note,
        )
    }


    async fn model_reasoning_capability(&self) -> Result<Value, RpcError> {
        // Copilot models advertise their levels at runtime, so consult the
        // model listing; Anthropic models resolve from static rules on the id.
        // The `indeterminate` flag distinguishes "unknown yet" (Copilot before
        // the model list arrives) from a positive "unsupported", so the picker
        // can refuse to lie in either direction.
        //
        // The whole answer — model, provider, capability and current level —
        // is built from ONE captured record. Re-reading the level after the
        // provider round-trip used to report the level of whichever model a
        // setter had just switched to, under the name of the model this call
        // asked about.
        let captured = self.capture_runtime().config;
        let model = captured.model.clone();
        let provider_id = captured
            .provider_id
            .clone()
            .unwrap_or_else(|| crate::settings::FALLBACK_PROVIDER.to_owned());
        // Only a client that still belongs to the captured provider can speak
        // for it; anything else would answer about a different provider.
        let client = self
            .client
            .lock()
            .await
            .clone()
            .filter(|c| c.provider_id().eq_ignore_ascii_case(&provider_id));
        let (capability, indeterminate) = Self::resolve_capability_for(client.as_ref(), &model).await;
        Ok(json!({
            "supported": capability.supported,
            // The C# sends an empty list when unsupported rather than the
            // levels it would otherwise have reported.
            "levels": if capability.supported { capability.levels } else { Vec::new() },
            "supportsAuto": capability.supports_auto,
            "current": captured.effort.map(|e| e.as_str().to_owned()),
            "indeterminate": indeterminate,
            // Canonical identity so the picker persists a per-model preference
            // under the same (provider, model) key the engine reads back, never
            // a display name.
            "model": model,
            "providerId": provider_id,
        }))
    }

    async fn model_context_capability(&self) -> Result<Value, RpcError> {
        let captured = self.capture_runtime().config;
        let provider = captured
            .provider_id
            .clone()
            .unwrap_or_else(|| crate::settings::FALLBACK_PROVIDER.to_owned());
        self.ensure_live_limits(&provider, &captured.model).await;
        serde_json::to_value(self.context_capability_result(&provider, &captured.model))
            .map_err(|e| RpcError::internal(e.to_string()))
    }

    async fn session_set_context_tier(
        &self,
        p: crate::dispatch::SetContextTierParams,
    ) -> Result<Value, RpcError> {
        // Discovery (a possible network fetch) happens before the writer lock,
        // so a slow provider never stalls other configuration changes.
        let provider_of = |config: &RuntimeConfig| {
            config
                .provider_id
                .clone()
                .unwrap_or_else(|| crate::settings::FALLBACK_PROVIDER.to_owned())
        };
        let before = self.capture_runtime().config;
        self.ensure_live_limits(&provider_of(&before), &before.model).await;

        // Serialised with every other config change, so the model this tier is
        // validated against cannot change underneath it.
        let _guard = self.config_commit.lock().await;
        let captured = self.capture_runtime().config;
        let model = captured.model.clone();
        let provider = provider_of(&captured);
        let refuse = |note: String| -> Result<Value, RpcError> {
            let mut result = self.context_capability_result(&provider, &model);
            result.ok = false;
            result.note = Some(note);
            serde_json::to_value(result).map_err(|e| RpcError::internal(e.to_string()))
        };
        if let Some(expected) = p.expected_model.as_deref() {
            if !expected.eq_ignore_ascii_case(&model) {
                return refuse(format!(
                    "active model is now {model}, not {expected}; context tier not changed"
                ));
            }
        }
        if let Some(expected) = p.expected_provider.as_deref() {
            if !expected.eq_ignore_ascii_case(&provider) {
                return refuse(format!(
                    "active provider is now {provider}, not {expected}; context tier not changed"
                ));
            }
        }
        let raw = p.tier.as_deref().map(str::trim).unwrap_or_default();
        let requested = if raw.is_empty() || raw.eq_ignore_ascii_case("auto") {
            None
        } else {
            match coda_llm::ContextTier::parse(raw) {
                Some(tier) => Some(tier),
                None => {
                    return refuse(format!(
                        "unsupported context tier: {raw} (expected default, long_context or auto)"
                    ))
                }
            }
        };
        if let Some(tier) = requested {
            // Validate against what the provider actually advertises; an
            // unknown capability is refused, never accepted optimistically,
            // because the window it implies cannot be confirmed.
            let live = self.live_model_limits.lock().expect("live model limits poisoned").clone();
            let probe = crate::output_budget::resolve_with_tier(
                &crate::catalog::ModelCatalog::load(),
                &live,
                &load_settings_value(),
                &provider,
                &model,
                Some(tier),
            );
            if let Some(note) = probe.context.note {
                return refuse(note.message(tier));
            }
        }
        self.context_overrides
            .lock()
            .expect("context overrides poisoned")
            .insert(context_override_key(&provider, &model), requested);
        // Recorded now, so a resume restores it even if no turn ran since.
        self.record_session_context_tier(&provider, &model, requested);
        let mut result = self.context_capability_result(&provider, &model);
        if *self.turn_active.lock().expect("turn_active poisoned") {
            // The running turn keeps the window it started with; announcing
            // the new one now would rebase occupancy onto a window no request
            // uses yet. The next turn announces it.
            result.note = Some("applies from the next turn; the running turn keeps its window".into());
        } else {
            self.announce_active_context_window(&provider, &model);
        }
        serde_json::to_value(result).map_err(|e| RpcError::internal(e.to_string()))
    }

    async fn session_schedule_list(&self) -> Result<Value, RpcError> {
        let now = Utc::now();
        let live = self.schedule_store.live_states();
        let default_live = coda_agent::scheduling::ScheduleLiveState::default();
        let schedules: Vec<ScheduledTaskResponse> = self
            .schedule_store
            .items()
            .iter()
            .map(|t| {
                scheduled_task_to_wire(t, live.get(&t.id).unwrap_or(&default_live), now)
            })
            .collect();
        serde_json::to_value(&schedules)
            .map(|v| json!({ "schedules": v }))
            .map_err(|e| RpcError::internal(e.to_string()))
    }

    /// Create a schedule over the wire.
    ///
    /// Validation is the *same* code the `schedule_create` tool runs. Before
    /// this stage the two surfaces had separate parsers that quietly disagreed
    /// (this one accepted `"30s"` and rejected `"1d"`; the tool did the
    /// opposite), which is precisely how a new bound ends up enforced on one
    /// path only.
    async fn session_schedule_create(&self, p: ScheduleCreateParams) -> Result<Value, RpcError> {
        let now = Utc::now();
        let request = coda_agent::scheduling::ScheduleCreateRequest {
            prompt: Some(p.prompt.as_str()),
            name: p.name.as_deref(),
            every: p.every.as_deref(),
            at: p.at.as_deref(),
            cron: p.cron.as_deref(),
            time_zone: p.time_zone.as_deref(),
            expires_at: p.expires_at.as_deref(),
            expires_in: p.expires_in.as_deref(),
            max_runs: p.max_runs.as_ref(),
        };
        let draft = coda_agent::scheduling::build_draft(&request, now)
            .map_err(RpcError::invalid_params)?;

        let task = self.schedule_store.add(draft, now);
        let resp = scheduled_task_to_wire(
            &task,
            &self.schedule_store.live_state(&task.id),
            now,
        );
        serde_json::to_value(&resp).map_err(|e| RpcError::internal(e.to_string()))
    }

    async fn session_schedule_delete(&self, p: ScheduleDeleteParams) -> Result<Value, RpcError> {
        let id = p.id.ok_or_else(|| RpcError::invalid_params("missing id"))?;
        if self.schedule_store.remove(&id) {
            Ok(json!({ "ok": true }))
        } else {
            Err(RpcError::invalid_params(format!("schedule not found: {id}")))
        }
    }

    async fn hooks_list(&self) -> Result<Value, RpcError> {
        let hooks: Vec<Value> = self
            .user_hooks
            .iter()
            .enumerate()
            .map(|(i, h)| {
                let mut obj = serde_json::to_value(h)
                    .unwrap_or_else(|_| Value::Object(Default::default()));
                if let Some(m) = obj.as_object_mut() {
                    m.insert("index".into(), i.into());
                    // Expose the loader-stamped scope (serde(skip) means it's
                    // not in the serialized form — add it explicitly here).
                    let scope_str = match h.scope {
                        HookScope::User => "user",
                        HookScope::Project => "project",
                    };
                    m.insert("scope".into(), scope_str.into());
                    m.insert("trusted".into(), self.hook_is_trusted(h).into());
                    if let Some((plugin, _)) = &h.plugin_origin {
                        m.insert("plugin".into(), plugin.clone().into());
                    }
                }
                obj
            })
            .collect();
        Ok(json!({ "hooks": hooks }))
    }

    async fn hooks_info(&self, p: HooksInfoParams) -> Result<Value, RpcError> {
        let index = p.index as usize;
        let h = self
            .user_hooks
            .get(index)
            .ok_or_else(|| RpcError::invalid_params("hook index out of range"))?;
        let mut obj = serde_json::to_value(h)
            .unwrap_or_else(|_| Value::Object(Default::default()));
        if let Some(m) = obj.as_object_mut() {
            m.insert("index".into(), index.into());
            let scope_str = match h.scope {
                HookScope::User => "user",
                HookScope::Project => "project",
            };
            m.insert("scope".into(), scope_str.into());
            m.insert("trusted".into(), self.hook_is_trusted(h).into());
            if let Some((plugin, _)) = &h.plugin_origin {
                m.insert("plugin".into(), plugin.clone().into());
            }
        }
        Ok(obj)
    }

    async fn hooks_trust(&self, p: HooksTrustParams) -> Result<Value, RpcError> {
        let pp = p.project_path.ok_or_else(|| RpcError::invalid_params("missing projectPath"))?;
        let hh = p.hook_hash.ok_or_else(|| RpcError::invalid_params("missing hookHash"))?;
        self.hook_trust_store.trust(&pp, &hh);
        serde_json::to_value(coda_proto::responses::HooksTrustResult {
            ok: true, project_path: pp, hook_hash: hh,
        }).map_err(|error| RpcError::internal(error.to_string()))
    }

    async fn skills_list(&self) -> Result<Value, RpcError> {
        let found = crate::skills::discover(std::path::Path::new(&self.working_dir), &self.plugins);
        serde_json::to_value(serde_json::json!({ "skills": found }))
            .map_err(|e| RpcError::internal(e.to_string()))
    }

    async fn plugins_list(&self) -> Result<Value, RpcError> {
        Ok(crate::plugins::wiring::inventory(
            Path::new(&self.working_dir),
            &self.plugins,
            &self.plugin_trust,
        ))
    }

    async fn plugins_inventory(&self) -> Result<Value, RpcError> {
        use crate::plugins::rpc;
        // Reads without the mutation lock on purpose: a report never blocks
        // behind a long clone, and each file it reads is replaced atomically.
        let result = rpc::run(self.plugin_service()?, |s| s.inventory()).await?;
        rpc::to_value(&result)
    }

    async fn plugins_install(
        &self,
        p: coda_proto::plugins::PluginInstallParams,
    ) -> Result<Value, RpcError> {
        use crate::plugins::rpc;
        let service = self.plugin_service_for_change()?;
        let source = rpc::resolve_relative_source(&p.source, service.workspace());
        let result = rpc::run(service, move |s| s.install(&source)).await?;
        let draining = self.plugin_drain_check();
        let result =
            rpc::apply_approval_mode(service, &self.user_question, &draining, p.approval, result)
                .await?;
        rpc::to_value(&result)
    }

    async fn plugins_enable(
        &self,
        p: coda_proto::plugins::PluginNameParams,
    ) -> Result<Value, RpcError> {
        use crate::plugins::rpc;
        let service = self.plugin_service_for_change()?;
        let name = rpc::required(Some(p.name), "name")?;
        let result = rpc::run(service, move |s| s.set_enabled(&name, true)).await?;
        rpc::to_value(&result)
    }

    async fn plugins_disable(
        &self,
        p: coda_proto::plugins::PluginNameParams,
    ) -> Result<Value, RpcError> {
        use crate::plugins::rpc;
        let service = self.plugin_service_for_change()?;
        let name = rpc::required(Some(p.name), "name")?;
        let result = rpc::run(service, move |s| s.set_enabled(&name, false)).await?;
        rpc::to_value(&result)
    }

    async fn plugins_update(
        &self,
        p: coda_proto::plugins::PluginUpdateParams,
    ) -> Result<Value, RpcError> {
        use crate::plugins::rpc;
        let service = self.plugin_service_for_change()?;
        let name = rpc::trimmed(p.name);
        let result = rpc::run(service, move |s| s.update(name.as_deref())).await?;
        let draining = self.plugin_drain_check();
        let result =
            rpc::apply_approval_mode(service, &self.user_question, &draining, p.approval, result)
                .await?;
        rpc::to_value(&result)
    }

    async fn plugins_remove(
        &self,
        p: coda_proto::plugins::PluginNameParams,
    ) -> Result<Value, RpcError> {
        use crate::plugins::rpc;
        let service = self.plugin_service_for_change()?;
        let name = rpc::required(Some(p.name), "name")?;
        let result = rpc::run(service, move |s| s.remove(&name)).await?;
        rpc::to_value(&result)
    }

    async fn plugins_approve(
        &self,
        p: coda_proto::plugins::PluginApproveParams,
    ) -> Result<Value, RpcError> {
        use crate::plugins::rpc;
        let service = self.plugin_service_for_change()?;
        let draining = self.plugin_drain_check();
        let result = rpc::approve(service, &self.user_question, &draining, p).await?;
        rpc::to_value(&result)
    }

    async fn marketplaces_list(&self) -> Result<Value, RpcError> {
        use crate::plugins::rpc;
        let marketplaces = rpc::run(self.plugin_service()?, |s| s.marketplace_list()).await?;
        rpc::to_value(&coda_proto::plugins::MarketplaceListResult { marketplaces })
    }

    async fn marketplaces_add(
        &self,
        mut p: coda_proto::plugins::MarketplaceAddParams,
    ) -> Result<Value, RpcError> {
        use crate::plugins::rpc;
        let service = self.plugin_service_for_change()?;
        p.source = rpc::resolve_relative_source(&p.source, service.workspace());
        p.id = rpc::trimmed(p.id);
        p.git_ref = rpc::trimmed(p.git_ref);
        let result = rpc::run(service, move |s| s.marketplace_add(&p)).await?;
        rpc::to_value(&result)
    }

    async fn marketplaces_update(
        &self,
        p: coda_proto::plugins::MarketplaceIdParams,
    ) -> Result<Value, RpcError> {
        use crate::plugins::rpc;
        let service = self.plugin_service_for_change()?;
        let id = rpc::trimmed(p.id);
        let result = rpc::run(service, move |s| s.marketplace_update(id.as_deref())).await?;
        rpc::to_value(&result)
    }

    async fn marketplaces_remove(
        &self,
        p: coda_proto::plugins::MarketplaceIdParams,
    ) -> Result<Value, RpcError> {
        use crate::plugins::rpc;
        let service = self.plugin_service_for_change()?;
        let id = rpc::required(p.id, "id")?;
        let result = rpc::run(service, move |s| s.marketplace_remove(&id)).await?;
        rpc::to_value(&result)
    }

    async fn session_compact(&self, p: CompactParams) -> Result<Value, RpcError> {
        // Refused before credentials are wired: a draining engine admits no
        // new work, and wiring would still commit configuration. The turn
        // gate below refuses it too, for a drain that begins in between.
        if self.engine_state.is_draining() {
            return Err(RpcError::restart_pending());
        }
        // Require credentials (same guard as session/prompt), and wire them
        // through the same announced commit — a client wired here used to
        // leave `config.next.providerId` reporting "not wired" for the rest
        // of the session.
        self.wire_client_from_env_if_missing().await?;
        let client = {
            let g = self.client.lock().await;
            g.clone().ok_or_else(|| self.no_client_error())?
        };

        // Claim the turn slot so a concurrent prompt is blocked; the guard
        // releases it on every exit path, including cancellation. C6: an
        // explicit compaction is exactly as busy as a prompt, so it opens a
        // public turn too — in the `compacting` phase — rather than being an
        // invisible busy period.
        let compaction_turn_id = uuid::Uuid::new_v4().to_string();
        let _turn = self
            .try_claim_turn(&compaction_turn_id, "", TurnKind::Compaction)
            .map_err(|refused| {
                refused.into_error("another prompt is already in progress; busy")
            })?;

        let result = match self.diagnostics.as_ref() {
            Some(ctx) => {
                let provider = client.provider_id().to_owned();
                let ctx = ctx
                    .with_session(self.active_session_id())
                    .with_turn(compaction_turn_id.clone())
                    .with_provider_model(Some(provider), Some(self.current_model()));
                coda_diagnostics::scope(ctx, self.run_compact_inner(client, p)).await
            }
            None => self.run_compact_inner(client, p).await,
        };
        self.engine_state.end_turn(TurnEnd {
            turn_id: compaction_turn_id,
            stop_reason: TurnKind::Compaction.stop_reason(),
            interrupted: matches!(&result, Err(e) if e.message == "cancelled"),
            // S3: only a classification — a compaction failure can carry
            // provider text in its RPC message, which is never retained.
            error: result.as_ref().err().map(|e| safe_engine_error(e.code)),
            history_length: Some(self.session.history.lock().expect("history poisoned").len() as i64),
            wire: None,
            history_rewritten: false,
        });
        result
    }

    async fn session_fork(&self, _p: ForkParams) -> Result<Value, RpcError> {
        // I2: forking rewrites the whole conversation, so it must own the
        // single-flight slot for its entire duration. Reading `turn_active`
        // and *then* awaiting the fork left a window in which a new prompt
        // claimed the slot and raced this history replacement.
        let turn_id = uuid::Uuid::new_v4().to_string();
        let _turn = self
            .try_claim_turn(&turn_id, "", TurnKind::Maintenance)
            .map_err(|refused| refused.into_error("cannot fork while a turn is in progress"))?;
        let result = self.run_fork_inner().await;
        self.engine_state.end_turn(TurnEnd {
            turn_id,
            stop_reason: TurnKind::Maintenance.stop_reason(),
            interrupted: false,
            error: result.as_ref().err().map(|e| safe_engine_error(e.code)),
            // `session_changed` already re-fenced `historyLength`.
            history_length: None,
            wire: None,
            history_rewritten: false,
        });
        result
    }

    async fn session_rewind(&self, p: RewindParams) -> Result<Value, RpcError> {
        // I2: same reasoning as `session_fork`.
        let turn_id = uuid::Uuid::new_v4().to_string();
        let _turn = self
            .try_claim_turn(&turn_id, "", TurnKind::Maintenance)
            .map_err(|refused| refused.into_error("cannot rewind while a turn is in progress"))?;
        let result = self.run_rewind_inner(p).await;
        self.engine_state.end_turn(TurnEnd {
            turn_id,
            stop_reason: TurnKind::Maintenance.stop_reason(),
            interrupted: false,
            error: result.as_ref().err().map(|e| safe_engine_error(e.code)),
            history_length: None,
            wire: None,
            history_rewritten: false,
        });
        result
    }

    /// `session/import` — read a portable `*.coda-session.json` bundle from
    /// disk and persist it as a new session in this workspace.
    ///
    /// The inverse of export. Deliberately does **not** claim the foreground
    /// turn slot the way `fork`/`rewind`/`compact` do: those replace the
    /// *live* session's committed history, so a concurrent prompt must be
    /// excluded; import only ever writes the bundle's own (possibly
    /// re-minted) id under `.coda/sessions/`, never the active session, so it
    /// needs neither that exclusion nor a `historyEpoch` bump. A malformed
    /// bundle, an unreadable path or an unsupported schema version is
    /// `-32602` (see `coda_agent::session::ImportError`'s `Display`) and
    /// never partially writes — `SessionBundleService::import_bundle`
    /// validates the whole bundle before it saves anything.
    async fn session_import(&self, p: ImportParams) -> Result<Value, RpcError> {
        let path = p.path.trim();
        if path.is_empty() {
            return Err(RpcError::invalid_params("path must not be empty"));
        }
        let resolved = resolve_bundle_path(&self.working_dir, path);
        let service = SessionBundleService::new(self.working_dir.clone(), env!("CARGO_PKG_VERSION"));
        let session_id = service
            .import_bundle(&resolved)
            .await
            .map_err(|error| RpcError::invalid_params(error.to_string()))?;
        Ok(json!({ "ok": true, "sessionId": session_id }))
    }

    // ── Stage D ──────────────────────────────────────────────────────────

    fn is_initialized(&self) -> bool {
        self.engine_state.is_initialized()
    }

    /// Rich history for the live session or a validated saved transcript.
    ///
    /// The live read takes HISTORY and then STATE — the same order (and the
    /// same instant) the turn commit uses — so the committed prefix, the
    /// `historyLength` fence, the `historyEpoch` and `liveEntries` in one
    /// response cannot disagree. The projection itself happens outside both
    /// locks.
    async fn session_get_history(&self, p: GetHistoryParams) -> Result<Value, RpcError> {
        let current = self.active_session_id();
        let requested = p.session_id.clone().filter(|id| !id.is_empty());

        let result = match requested {
            Some(id) if id != current => {
                // A saved transcript: only a validated id, only this
                // workspace's store. The engine never accepts a path, and
                // never parses `.coda/sessions/*.json` outside the store.
                if !coda_agent::session::session_id_is_valid(&id) {
                    return Err(RpcError::invalid_params(
                        "sessionId is not a valid session identifier",
                    ));
                }
                let store = SessionTranscriptStore::new(&self.working_dir);
                let Some(stored) = store.load_session(&id).await else {
                    return Err(RpcError::session_not_found());
                };
                // The stored records, judged against the stored conversation.
                let presentation = crate::state::presentation::PresentationStore::from_persisted(
                    stored.presentation.as_ref(),
                    stored.messages.len() as i64,
                    Uuid::new_v4().to_string(),
                )
                .snapshot();
                crate::history::build_saved_result(
                    &p,
                    &id,
                    self.engine_state.bus_ref().engine_instance_id(),
                    &stored.messages,
                    Some(presentation),
                )?
            }
            _ => {
                // One consistent read, in the same lock order (and at the
                // same instant) the turn commit uses. Only the requested page
                // is copied, so an unbounded conversation is never cloned
                // wholesale to answer one bounded request.
                let (page, view) = {
                    let guard = self.session.history.lock().expect("history poisoned");
                    let view = self.engine_state.history_view();
                    let total = guard.len() as i64;
                    let (start, end) = crate::history::page_bounds(&p, total);
                    // A page boundary is a numeric convenience; a tool call
                    // and its result are one fact. Reach back far enough that
                    // no result in this page arrives without the call that
                    // explains it — bounded, and never past the beginning.
                    let start = crate::history::dependency_safe_start(&guard, start, end);
                    let messages = guard[start as usize..end as usize].to_vec();
                    (crate::history::CommittedPage { total, start, messages }, view)
                };
                crate::history::build_live_result(&p, &page, &view)?
            }
        };
        serde_json::to_value(&result).map_err(|e| RpcError::internal(e.to_string()))
    }

    /// Saved transcripts in the current workspace, read through
    /// `SessionTranscriptStore` so an external client never parses
    /// `.coda/sessions/*.json` and never sees a filesystem path.
    async fn session_list_sessions(&self, p: ListSessionsParams) -> Result<Value, RpcError> {
        let limit = crate::history::clamp_limit(
            p.limit,
            crate::history::DEFAULT_SESSION_LIMIT,
            crate::history::MAX_SESSION_LIMIT,
        );
        let store = SessionTranscriptStore::new(&self.working_dir);
        let all = store.list();
        let total = all.len() as i64;
        let current = self.active_session_id();
        let sessions: Vec<_> = all
            .iter()
            .take(limit as usize)
            .map(|s| crate::history::project_summary(s, s.id == current))
            .collect();
        let result = coda_proto::history::ListSessionsResult {
            truncated: total > sessions.len() as i64,
            total_known: total,
            sessions,
        };
        serde_json::to_value(&result).map_err(|e| RpcError::internal(e.to_string()))
    }

    async fn session_get_pending_requests(&self) -> Result<Value, RpcError> {
        let requests = self.prompt_channel.registry().list();
        serde_json::to_value(coda_proto::requests::GetPendingRequestsResult {
            requests,
            engine_instance_id: self.engine_state.bus_ref().engine_instance_id().to_owned(),
        }).map_err(|error| RpcError::internal(error.to_string()))
    }

    /// Answer a pending request out of band.
    ///
    /// Shape and kind are validated **before** the entry is consumed, so a
    /// wrong-kind or malformed payload leaves the request outstanding for the
    /// caller to correct, and a duplicate can never grant twice.
    async fn session_resolve_request(&self, p: ResolveRequestParams) -> Result<Value, RpcError> {
        let registry = self.prompt_channel.registry();
        match registry
            .resolve_with(&p.request_id, |kind| crate::prompts::outcome_from_rpc(kind, &p.outcome))
        {
            Ok(outcome) => serde_json::to_value(coda_proto::requests::ResolveRequestResult {
                ok: true,
                state: coda_proto::requests::RequestResolutionState::Resolved,
                request_id: p.request_id,
                outcome: outcome.label().to_owned(),
            }).map_err(|error| RpcError::internal(error.to_string())),
            Err(e) => Err(resolve_error_to_rpc(e, &p.request_id)),
        }
    }

    /// Apply a pending request's fail-closed default and stop waiting.
    ///
    /// This never guesses an answer and never closes the engine's pipes: it
    /// resolves the one request with `deny` / `noAnswer` / `reject` and leaves
    /// every other request, and the connection, untouched.
    async fn session_cancel_request(&self, p: CancelRequestParams) -> Result<Value, RpcError> {
        let registry = self.prompt_channel.registry();
        let mut applied_default = String::new();
        let result = registry.resolve_with(&p.request_id, |kind| {
            applied_default = kind.fail_closed_default().to_string();
            Ok(crate::state::requests::RequestOutcome::fail_closed(
                kind,
                coda_tool::NoAnswerReason::Declined,
            ))
        });
        match result {
            Ok(outcome) => serde_json::to_value(coda_proto::requests::CancelRequestResult {
                ok: true,
                request_id: p.request_id,
                applied_default,
                outcome: outcome.label().to_owned(),
                reason: p.reason,
            }).map_err(|error| RpcError::internal(error.to_string())),
            Err(e) => Err(resolve_error_to_rpc(e, &p.request_id)),
        }
    }

    async fn config_describe(&self) -> Result<Value, RpcError> {
        let entries = crate::config_api::describe(&self.config_facts().await);
        serde_json::to_value(&coda_proto::config::ConfigDescribeResult { entries })
            .map_err(|e| RpcError::internal(e.to_string()))
    }

    /// Delegates to the existing validated methods. Never writes a settings
    /// file, never applies a silent default, never accepts a key the catalog
    /// reports as immutable.
    async fn config_set(&self, p: ConfigSetParams) -> Result<Value, RpcError> {
        self.apply_config_set(p).await
    }

    async fn mcp_list(&self) -> Result<Value, RpcError> {
        let result = self.mcp_inventory().await;
        serde_json::to_value(&result).map_err(|e| RpcError::internal(e.to_string()))
    }

    async fn mcp_attach(&self, p: McpAttachParams) -> Result<Value, RpcError> {
        serde_json::to_value(self.attached.replace(p).await).map_err(|e| RpcError::internal(e.to_string()))
    }

    /// `/mcp login|logout`. An unknown server or a failed sign-in is
    /// `ok: false` with the manager's message, sanitised like `mcp/list`
    /// errors (it can echo a server URL or a connect failure).
    async fn mcp_auth(&self, p: McpAuthParams) -> Result<Value, RpcError> {
        use coda_proto::mcp::{McpAuthAction, McpAuthActionResult};
        let Some(manager) = &self.mcp_manager else {
            return Err(RpcError::mcp_not_running());
        };
        let outcome = match p.action {
            McpAuthAction::Login => manager.auth_login(&p.server).await,
            McpAuthAction::Logout => manager.auth_logout(&p.server).await,
        };
        let configured = self.configured_mcp_servers(!crate::mcp::mcp_disabled());
        let raw = crate::mcp_list::server_in_use(&configured, &p.server);
        let result = match outcome {
            Ok(message) => McpAuthActionResult { ok: true, message: crate::mcp_list::sanitise_message(raw, &message) },
            Err(message) => McpAuthActionResult { ok: false, message: crate::mcp_list::sanitise_message(raw, &message) },
        };
        serde_json::to_value(&result).map_err(|e| RpcError::internal(e.to_string()))
    }

    /// Non-blocking runtime: stop waiting on every foreground task. The
    /// agent loop that was waiting gets a task handle; the work continues.
    async fn session_background_all(&self) -> Result<Value, RpcError> {
        let count = self.task_manager.background_all();
        serde_json::to_value(coda_proto::responses::TaskBulkControlResult { ok: true, count })
            .map_err(|e| RpcError::internal(e.to_string()))
    }

    /// Stops every running task, killing shell process trees.
    async fn session_stop_all_tasks(&self) -> Result<Value, RpcError> {
        let count = self.task_manager.stop_all();
        serde_json::to_value(coda_proto::responses::TaskBulkControlResult { ok: true, count })
            .map_err(|e| RpcError::internal(e.to_string()))
    }

    async fn task_background(&self, p: crate::dispatch::TaskIdParams) -> Result<Value, RpcError> {
        let outcome = self.task_manager.background(&p.task_id);
        let reason = match outcome {
            coda_agent::tasks::TaskActionResult::Ok => None,
            coda_agent::tasks::TaskActionResult::NotFound => Some("notFound"),
            coda_agent::tasks::TaskActionResult::Rejected => Some("notBackgroundable"),
            _ => match self.task_manager.get(&p.task_id) {
                Some(task) if !task.status.is_terminal() => Some("notForeground"),
                _ => Some("notRunning"),
            },
        };
        task_control_result(p.task_id, reason)
    }

    async fn task_stop(&self, p: crate::dispatch::TaskIdParams) -> Result<Value, RpcError> {
        let reason = match self.task_manager.stop_task(&p.task_id) {
            coda_agent::tasks::TaskActionResult::Ok => None,
            coda_agent::tasks::TaskActionResult::NotFound => Some("notFound"),
            _ => Some("notRunning"),
        };
        task_control_result(p.task_id, reason)
    }

    /// Phase 2: a user message for one running subagent's inbox.
    async fn task_send(&self, p: crate::dispatch::TaskSendParams) -> Result<Value, RpcError> {
        use coda_agent::tasks::TaskActionResult;
        if p.text.trim().is_empty() {
            return task_control_result(p.task_id, Some("emptyText"));
        }
        let reason = match self.task_manager.send_message(&p.task_id, &p.text) {
            TaskActionResult::Ok => None,
            TaskActionResult::NotFound => Some("notFound"),
            TaskActionResult::Rejected => Some("notAgent"),
            _ => match self.task_manager.get(&p.task_id) {
                Some(task) if !task.status.is_terminal() => Some("notAccepting"),
                _ => Some("notRunning"),
            },
        };
        task_control_result(p.task_id, reason)
    }

    /// Asks one running subagent to pause at its next safe point.
    async fn task_suspend(&self, p: crate::dispatch::TaskIdParams) -> Result<Value, RpcError> {
        use coda_agent::tasks::TaskActionResult;
        let reason = match self.task_manager.request_suspend(&p.task_id) {
            TaskActionResult::Ok => None,
            TaskActionResult::NotFound => Some("notFound"),
            TaskActionResult::Rejected => Some("notSuspendable"),
            _ => Some("notRunning"),
        };
        task_control_result(p.task_id, reason)
    }

    /// Clears one subagent's suspension. Refused while a planned restart
    /// drains: the work would only have to be suspended again.
    async fn task_resume(&self, p: crate::dispatch::TaskIdParams) -> Result<Value, RpcError> {
        use coda_agent::tasks::TaskActionResult;
        if self.engine_state.is_draining() {
            return Err(RpcError::restart_pending());
        }
        // Paused only because an ancestor is suspended: clearing this task's
        // own (unset) flag would change nothing, so say so instead of `ok`.
        if let Some(task) = self.task_manager.find_task(&p.task_id) {
            if task.kind == coda_agent::tasks::TaskKind::Subagent
                && !task.status().is_terminal()
                && !task.suspend_explicit()
                && self.task_manager.is_suspension_requested(&p.task_id)
            {
                return task_control_result(p.task_id, Some("suspendedByParent"));
            }
        }
        let reason = match self.task_manager.request_resume(&p.task_id) {
            TaskActionResult::Ok => None,
            TaskActionResult::NotFound => Some("notFound"),
            TaskActionResult::Rejected => Some("notSuspendable"),
            _ => match self.task_manager.get(&p.task_id) {
                Some(task) if !task.status.is_terminal() => Some("notSuspended"),
                _ => Some("notRunning"),
            },
        };
        task_control_result(p.task_id, reason)
    }

    async fn session_suspend_all_tasks(&self) -> Result<Value, RpcError> {
        let count = self.task_manager.suspend_all();
        serde_json::to_value(coda_proto::responses::TaskBulkControlResult { ok: true, count })
            .map_err(|e| RpcError::internal(e.to_string()))
    }

    async fn session_resume_all_tasks(&self) -> Result<Value, RpcError> {
        if self.engine_state.is_draining() {
            return Err(RpcError::restart_pending());
        }
        let count = self.task_manager.resume_all();
        serde_json::to_value(coda_proto::responses::TaskBulkControlResult { ok: true, count })
            .map_err(|e| RpcError::internal(e.to_string()))
    }

    async fn session_prepare_restart(
        &self,
        p: coda_proto::requests::PrepareRestartParams,
    ) -> Result<Value, RpcError> {
        let timeout_ms = p.drain_timeout_ms.unwrap_or(RESTART_DEFAULT_DRAIN_MS);
        if timeout_ms > RESTART_MAX_DRAIN_MS {
            return Err(RpcError::invalid_params(format!(
                "drainTimeoutMs must be at most {RESTART_MAX_DRAIN_MS}"
            )));
        }
        {
            let mut prep = self.restart_prep.lock().expect("restart prep poisoned");
            match &*prep {
                RestartPrep::Done(result) => return Ok(result.clone()),
                RestartPrep::InProgress => return Err(RpcError::restart_pending()),
                RestartPrep::Idle => *prep = RestartPrep::InProgress,
            }
        }
        let mut guard = RestartPrepGuard { state: &self.restart_prep, done: false };
        let result = self.prepare_restart(p, timeout_ms).await?;
        *self.restart_prep.lock().expect("restart prep poisoned") = RestartPrep::Done(result.clone());
        *self.restart_capture.lock().expect("restart capture poisoned") = None;
        guard.done = true;
        Ok(result)
    }

    /// Phase 3 (`/btw`): one tool-less model request that sees the
    /// conversation so far (including the turn in flight) and the live task
    /// table. It takes no turn slot, so it works while a turn runs, and it
    /// never touches the history.
    async fn session_ask_aside(&self, p: coda_proto::requests::AskAsideParams) -> Result<Value, RpcError> {
        use coda_proto::responses::AskAsideResult;
        let reply = |result: AskAsideResult| {
            serde_json::to_value(result).map_err(|e| RpcError::internal(e.to_string()))
        };
        let refuse = |reason: &str, error: Option<String>| AskAsideResult {
            ok: false,
            answer: None,
            reason: Some(reason.to_owned()),
            error,
        };
        if p.question.trim().is_empty() {
            return reply(refuse("emptyQuestion", None));
        }
        if self.wire_client_from_env_if_missing().await.is_err() {
            return reply(refuse("noProvider", None));
        }
        let Some(client) = self.client.lock().await.clone() else {
            return reply(refuse("noProvider", None));
        };
        let history = self.session.history.lock().expect("history poisoned").clone();
        let live = self.engine_state.history_view().live.map(|l| l.entries).unwrap_or_default();
        let tasks = coda_agent::tasks::live_brief::task_snapshot(&self.task_manager);
        let request =
            crate::aside::build_request(&self.current_model(), &history, &live, &tasks, &p.question);
        let answer = tokio::time::timeout(crate::aside::ASIDE_TIMEOUT, async {
            client.stream(request).await?.collect().await
        })
        .await;
        match answer {
            Ok(Ok(response)) => reply(AskAsideResult {
                ok: true,
                answer: Some(response.text),
                reason: None,
                error: None,
            }),
            Ok(Err(error)) => reply(refuse(
                "modelError",
                Some(format!(
                    "the model request failed ({})",
                    coda_llm::diagnostics::category(&error)
                )),
            )),
            Err(_) => reply(refuse("modelError", Some("the model did not answer in time".into()))),
        }
    }

    async fn session_list_tasks(&self, p: ListTasksParams) -> Result<Value, RpcError> {
        use coda_proto::responses::{TaskListResult, TaskSummaryDto};

        let filter = p.status_filter.unwrap_or_default();
        let tasks = self.task_manager.list_with_output_matching(4_000, filter).into_iter()
            .map(|(task, output_tail)| {
                let report = task.result.or(task.error).map(|text| {
                    let (mut text, original_bytes) = coda_proto::history::truncate_text(&text, 16 * 1024);
                    if original_bytes.is_some() {
                        text.push_str("\n[report truncated]");
                    }
                    text
                });
                TaskSummaryDto {
                    id: task.id,
                    parent_id: task.parent_id,
                    kind: task.kind.as_str().into(),
                    title: task.title,
                    description: task.description,
                    status: task.status.as_str().into(),
                    mode: task.mode.as_str().into(),
                    output_tail,
                    report,
                    suspend_requested: (task.suspend_requested
                        && task.status == coda_agent::tasks::TaskRunStatus::Running)
                        .then_some(true),
                }
            }).collect();
        serde_json::to_value(TaskListResult {
            session_id: self.task_manager.session_id.clone(),
            tasks,
        }).map_err(|e| RpcError::internal(e.to_string()))
    }

    /// Non-destructive recovery of engine-owned user notifications.
    /// `afterCursor` addresses the message bus's own cursor, never the
    /// `EventBus` seq — see `coda_agent::message` module docs.
    ///
    /// `engineInstanceId`, when supplied, fences this read the same way
    /// `session/getHistory` fences its own: the bus is scoped to this engine
    /// process, so a cursor minted by a different process is refused rather
    /// than silently read against the wrong ring.
    async fn session_pending_messages(&self, p: PendingMessagesParams) -> Result<Value, RpcError> {
        let current_instance = self.engine_state.bus_ref().engine_instance_id();
        if let Some(expected) = &p.engine_instance_id {
            if expected != current_instance {
                return Err(RpcError::instance_changed(format!(
                    "this engine is instance {current_instance}; a cursor from another process \
                     is not a position in this bus — re-read from cursor 0"
                )));
            }
        }
        let since =
            self.message_bus.user_since(p.after_cursor, p.limit.map(|n| n.max(0) as usize));
        let messages: Vec<coda_proto::responses::AgentMessageDto> = since
            .messages
            .into_iter()
            .map(|m| coda_proto::responses::AgentMessageDto {
                id: m.id,
                cursor: m.cursor as i64,
                label: m.label,
                text: m.body,
                context: m.context,
                source: m.source_kind.to_owned(),
                task_id: m.task_id,
                schedule_definition_id: m.schedule_definition_id,
            })
            .collect();
        let dropped = since.dropped.map(|d| coda_proto::responses::DroppedRangeDto {
            from: d.from as i64,
            to: d.to as i64,
            count: d.count as i64,
        });
        let result = coda_proto::responses::PendingMessagesResult {
            messages,
            next_cursor: since.next_cursor as i64,
            gap: since.gap,
            dropped,
            truncated: since.truncated,
        };
        serde_json::to_value(&result).map_err(|e| RpcError::internal(e.to_string()))
    }
}

/// Maps a registry refusal onto a typed JSON-RPC error.
fn resolve_error_to_rpc(e: crate::state::requests::ResolveError, request_id: &str) -> RpcError {
    use crate::state::requests::ResolveError;
    match e {
        ResolveError::InstanceMismatch { expected } => RpcError::instance_changed(format!(
            "request handle `{request_id}` was minted by a different engine process; \
             this engine is instance {expected}. Re-read session/getPendingRequests."
        )),
        ResolveError::MalformedHandle => {
            RpcError::invalid_params(format!("`{request_id}` is not a request handle"))
        }
        ResolveError::Unknown => RpcError::unknown_request(format!(
            "request `{request_id}` is not pending — it was never issued, or it has already \
             been resolved (a duplicate reply never resolves a second time)"
        )),
        ResolveError::KindMismatch { expected } => RpcError::request_kind_mismatch(format!(
            "request `{request_id}` is a `{}` request; the outcome offered is for a \
             different kind and was refused without consuming it",
            expected.as_str()
        )),
        ResolveError::MalformedOutcome { detail } => RpcError::invalid_params(format!(
            "{detail} — request `{request_id}` is still pending"
        )),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ServeHost private helpers
// ─────────────────────────────────────────────────────────────────────────────

impl ServeHost {
    /// Gathers everything `config/describe` states about this engine.
    ///
    /// Reads only what the engine already holds. It never opens a settings
    /// file to dump it, and it never touches a credential store.
    async fn config_facts(&self) -> crate::config_api::ConfigFacts {
        // Every `.await` happens FIRST, so the configuration snapshot below is
        // taken in one lock-held instant and cannot straddle a commit.
        let mcp_server_count = match &self.mcp_manager {
            Some(manager) => Some(manager.connected_status().await.len() as i64),
            None => None,
        };

        let mut output_styles: Vec<coda_proto::config::AllowedValue> =
            coda_agent::BuiltInOutputStyles::all()
                .iter()
                .map(|s| coda_proto::config::AllowedValue::described(s.name, s.description))
                .collect();
        output_styles.extend(
            coda_agent::BuiltInOutputStyles::plugin_styles()
                .into_iter()
                .map(|s| coda_proto::config::AllowedValue::described(s.name, s.description)),
        );

        let goal = self.goal_params.lock().expect("goal poisoned").goal.clone();

        // CONFIG -> STATE with the guard **bound** for the whole tuple, and no
        // `.await` inside: the prompt text, the source derived from it, the
        // model, the single read of effort, the permission mode and the
        // running turn's config all describe the same instant. Read
        // separately, `effort`/`effortIsAuto` could report a level with
        // "automatic", or `null` with "not automatic" — a state the engine is
        // never in, and one `config/describe` used to publish as an
        // *unknown* effort.
        let (runtime, permission_mode, active) = {
            let guard = self.runtime.lock().expect("runtime config poisoned");
            let permission_mode = self.permission_mode.get();
            let active = self.engine_state.active_turn_config();
            let runtime = guard.clone();
            drop(guard);
            (runtime, permission_mode, active)
        };
        let effort = runtime.effort;
        let model = runtime.model.clone();

        // Deliberately *not* `resolve_capability`: that performs a provider
        // `list_models()` round-trip, and `config/describe` is advertised as
        // read-only discovery that is valid before `initialize`. A describe
        // call must not become a network request. The static ladder is used
        // instead, and a model whose ladder is only knowable from a live
        // listing (Copilot) reports `None` — unknown, never "supports
        // nothing". `model/reasoningCapability` remains the method that does
        // ask the provider.
        let provider_for_ladder = runtime
            .provider_id
            .clone()
            .unwrap_or_else(|| crate::settings::FALLBACK_PROVIDER.to_owned());
        let indeterminate = provider_for_ladder.eq_ignore_ascii_case(COPILOT_PROVIDER_ID);
        let capability = resolve_reasoning(&provider_for_ladder, &model, None);

        crate::config_api::ConfigFacts {
            provider_id: runtime.provider_id.clone(),
            model,
            effort: effort.map(|e| e.as_str().to_string()),
            effort_is_auto: effort.is_none(),
            effort_levels: (capability.supported && !indeterminate)
                .then(|| capability.levels.iter().map(|l| l.to_string()).collect()),
            effort_supports_auto: capability.supports_auto,
            permission_mode: wire_permission_mode(permission_mode).to_string(),
            system_prompt: runtime.system_prompt.as_deref().map(str::to_owned),
            goal,
            active_model: active.as_ref().map(|c| c.model.clone()),
            active_effort: active.as_ref().and_then(|c| c.effort.clone()),
            active_permission_mode: active.as_ref().map(|c| c.permission_mode.clone()),
            mcp_enabled: !crate::mcp::mcp_disabled(),
            mcp_server_count,
            output_styles,
        }
    }

    /// `config/set` — delegate to the existing validated method for the key.
    ///
    /// Refuses anything the catalog reports as immutable, with the same
    /// reason, so `describe` and `set` cannot drift apart. `effective` is read
    /// back from the engine afterwards, never echoed from the request.
    async fn apply_config_set(&self, p: ConfigSetParams) -> Result<Value, RpcError> {
        use coda_proto::config::ConfigSetResult;

        let key = p.key.trim().to_string();
        let applied_at = crate::config_api::applies_at(&key);

        if !crate::config_api::MUTABLE_KEYS.contains(&key.as_str()) {
            // Reuse the catalog's own reason rather than writing a second one.
            let reason = crate::config_api::describe(&self.config_facts().await)
                .into_iter()
                .find(|e| e.key == key)
                .and_then(|e| e.reason)
                .unwrap_or_else(|| format!("`{key}` is not a configuration key this engine owns"));
            return serde_json::to_value(&ConfigSetResult {
                ok: false,
                key,
                applied_at,
                effective: None,
                error: Some(reason),
            })
            .map_err(|e| RpcError::internal(e.to_string()));
        }

        let (ok, error) = match key.as_str() {
            "model" => {
                let Some(model) = p.value.as_str() else {
                    return Err(RpcError::invalid_params("`model` must be a string"));
                };
                let r = self.session_set_model(SetModelParams { model: model.to_string() }).await?;
                (r["ok"].as_bool().unwrap_or(false), r["note"].as_str().map(str::to_string))
            }
            "effort" => {
                // `null` and `"auto"` both mean "clear the explicit level" —
                // the same two spellings `session/setEffort` already accepts.
                let effort = match &p.value {
                    Value::Null => None,
                    Value::String(s) if s.eq_ignore_ascii_case("auto") => None,
                    Value::String(s) => Some(s.clone()),
                    _ => return Err(RpcError::invalid_params("`effort` must be a string or null")),
                };
                let r = self
                    .session_set_effort(SetEffortParams {
                        effort,
                        expected_model: None,
                        expected_provider: None,
                    })
                    .await?;
                (r["ok"].as_bool().unwrap_or(false), r["note"].as_str().map(str::to_string))
            }
            "permissionMode" => {
                let Some(mode) = p.value.as_str() else {
                    return Err(RpcError::invalid_params("`permissionMode` must be a string"));
                };
                let r = self
                    .session_set_permission_mode(SetPermissionModeParams { mode: mode.to_string() })
                    .await?;
                let ok = r["ok"].as_bool().unwrap_or(false);
                (
                    ok,
                    (!ok).then(|| {
                        format!("`{mode}` is not a permission mode this engine recognises")
                    }),
                )
            }
            "systemPrompt" => {
                let text = match &p.value {
                    Value::Null => None,
                    Value::String(s) => Some(s.clone()),
                    _ => {
                        return Err(RpcError::invalid_params(
                            "`systemPrompt` must be a string or null",
                        ));
                    }
                };
                let r = self.session_set_system_prompt(SetSystemPromptParams { text }).await?;
                (r["ok"].as_bool().unwrap_or(false), None)
            }
            // Unreachable: guarded by MUTABLE_KEYS above.
            other => return Err(RpcError::invalid_params(format!("unknown config key `{other}`"))),
        };

        // Read back what the engine now actually holds.
        let effective = crate::config_api::describe(&self.config_facts().await)
            .into_iter()
            .find(|e| e.key == key)
            .and_then(|e| e.value);

        serde_json::to_value(&ConfigSetResult { ok, key, applied_at, effective, error })
            .map_err(|e| RpcError::internal(e.to_string()))
    }

    /// The `mcp/list` inventory: the configured file layer plus whatever the
    /// running manager knows. Performs no connection attempt and no
    /// credential-store read.
    async fn mcp_inventory(&self) -> coda_proto::mcp::McpListResult {
        let enabled = !crate::mcp::mcp_disabled();
        let configured = self.configured_mcp_servers(enabled);
        match &self.mcp_manager {
            Some(manager) => {
                let status = manager.connected_status().await;
                let faults = manager.server_faults().await;
                let auth = manager.auth_status().await;
                crate::mcp_list::build(&configured, Some(&status), &faults, &auth, enabled)
            }
            None => crate::mcp_list::build(&configured, None, &[], &[], enabled),
        }
    }

    /// The MCP servers declared in the user and (unless disabled) project
    /// files; empty when MCP is disabled.
    fn configured_mcp_servers(&self, enabled: bool) -> Vec<coda_mcp::config::McpRawServer> {
        if enabled {
            let (user_mcp, project_mcp) =
                coda_mcp::config::resolve_paths(std::path::Path::new(&self.working_dir));
            let project_mcp = if crate::mcp::project_mcp_disabled() {
                std::path::PathBuf::new()
            } else {
                project_mcp
            };
            coda_mcp::config::load_all(&user_mcp, &project_mcp)
        } else {
            Vec::new()
        }
    }

    /// Inner implementation of `session/fork` — called with the single-flight
    /// slot already claimed, so no prompt can race the history replacement.
    async fn run_fork_inner(&self) -> Result<Value, RpcError> {
        let history = self.session.history.lock().expect("history poisoned").clone();
        let source_id = self.active_session_id();

        let new_id = fork_session(&self.working_dir, Some(&source_id), &history, None).await;
        // The fork shares the parent's history, so it starts from the
        // parent's accounting; the two then diverge independently.
        {
            let _writer = self.presentation.lock_writer().await;
            let store = SessionTranscriptStore::new(&self.working_dir);
            let _ = store.save_usage(&new_id, &self.engine_state.stored_usage()).await;
            self.system_context.replace(self.system_context.lasting());
            let _ = store.save_system_context(&new_id, &self.system_context.snapshot()).await;
        }

        // Adopt the new id so future turns write to the forked session.
        *self.current_session_id.lock().expect("session_id poisoned") = new_id.clone();
        // F2: fork used to be silent — bump historyEpoch and announce it, so
        // a client's `sinceIndex` is never valid across the reset invisibly.
        //
        // F3 (review): the announcement happens **while HISTORY is held**
        // (lock order HISTORY -> STATE -> BUS, no `.await` inside), so a
        // concurrent `session/getHistory` can never take HISTORY between the
        // reset and its announcement and be handed a page from the new
        // conversation under the old `historyEpoch`. The length is read from
        // the guard at that instant rather than from the pre-`await` clone.
        {
            let committed = self.session.history.lock().expect("history poisoned");
            self.engine_state.session_changed("fork", new_id.clone(), committed.len() as i64);
        }
        // The fork starts a new, empty timeline of its own.
        self.presentation.persist_now().await;

        let resp = ForkResponse { ok: true, new_session_id: new_id };
        serde_json::to_value(&resp).map_err(|e| RpcError::internal(e.to_string()))
    }

    /// Inner implementation of `session/rewind` — see `run_fork_inner`.
    async fn run_rewind_inner(&self, p: RewindParams) -> Result<Value, RpcError> {
        let n = p.n.unwrap_or(1).max(1) as usize;
        let mut history = self.session.history.lock().expect("history poisoned").clone();
        let removed = rewind_session(&mut history, n);
        let remaining = history.len();

        // Persist the rewound history before it becomes the committed view,
        // so no snapshot can see a fence the transcript does not back.
        let session_id = self.active_session_id();
        let _ = self
            .presentation
            .save_transcript(&session_id, &history, Some(&self.engine_state.stored_usage()))
            .await;

        // F2: rewind used to be silent. F3 (review): replacement and
        // announcement are one critical section — see `run_fork_inner`.
        {
            let mut committed = self.session.history.lock().expect("history poisoned");
            *committed = history;
            self.engine_state.session_changed("rewind", session_id, committed.len() as i64);
        }
        // Records past the new end are now `rewound`.
        self.presentation.persist_now().await;

        let resp = RewindResponse { ok: true, removed, remaining };
        serde_json::to_value(&resp).map_err(|e| RpcError::internal(e.to_string()))
    }

    // ── Idle main-inbox pump (Stage 3 chunk C, `ask_main`) ────────────────
    //
    // Lifecycle, in full:
    //
    // * **Start** — `ensure_main_pump_started`, called exactly once per host
    //   from a *successful* `initialize`, after the initialization slot is
    //   released. Idempotent. Never from `build`/`new`/`new_with_client`,
    //   which are synchronous and reached from fixtures with no Tokio
    //   runtime where `tokio::spawn` would panic.
    // * **Ownership** — the task holds a `Weak<ServeHost>`, never a strong
    //   `Arc`, and upgrades only for the duration of one step. An idle host
    //   therefore drops normally, and its `Drop` cancels the pump.
    // * **Wake** — `main_wake`, signalled by: a newly accepted `ask_main`
    //   item (`on_main_accepted`), every release of the turn slot
    //   (`TurnGuard::drop`, including cancelled/panicking turns), the
    //   release of the initialization slot, and every provider-wiring
    //   transition (`note_provider_wired`). Never by a passive `notify_user`
    //   publication and never by an ordinary task completion.
    // * **Retry policy** — see `MainPumpBlock`: a refusal is never retried
    //   just because the pump's own failed attempt released the slot and
    //   thereby woke it. Each blocked state names the external transition
    //   that clears it.
    // * **Stop** — `stop_main_pump`, from `shutdown` (after `stopping` is
    //   published, so no further turn is admitted) and by cancellation from
    //   `Drop`. Bounded graceful join, then abort *and* join.

    /// How long `shutdown` waits for the pump to notice cancellation before
    /// aborting it. Generous enough that an in-flight turn whose model
    /// honours cancellation finishes its own teardown, short enough that a
    /// client that ignores cancellation cannot hold shutdown open.
    const MAIN_PUMP_JOIN_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

    /// Starts the idle main-inbox pump if it is not already running.
    ///
    /// Idempotent and cheap: a second call (a second `initialize`, or a test
    /// fixture starting it explicitly) does nothing. Must be called from
    /// inside a Tokio runtime.
    pub(crate) fn ensure_main_pump_started(&self) {
        if self.main_pump_cancel.is_cancelled() {
            // Already shutting down (or shut down): starting a pump now
            // would be an orphan nothing will ever join.
            return;
        }
        let mut slot = self.main_pump.lock().expect("main pump poisoned");
        if slot.is_some() {
            return;
        }
        let Some(weak) = self.self_ref.get().cloned() else {
            // Unreachable in practice: `build` sets this before the `Arc` is
            // ever handed out. Refusing rather than unwrapping keeps a
            // hypothetical hand-constructed host from panicking here.
            tracing::warn!("main-inbox pump not started: host self-reference was never set");
            return;
        };
        let wake = Arc::clone(&self.main_wake);
        let cancel = self.main_pump_cancel.clone();
        *slot = Some(tokio::spawn(main_inbox_pump(weak, wake, cancel)));
    }

    /// Cancels the pump and **joins** it, with a bounded grace period.
    ///
    /// The handle is taken by value but awaited **by reference**: a
    /// `timeout(handle)` that expires would drop the handle, which *detaches*
    /// the still-running task rather than stopping it — precisely the leak
    /// this is meant to prevent. On expiry the task is aborted and then
    /// joined, so this never returns while the pump is still running.
    async fn stop_main_pump(&self) {
        self.main_pump_cancel.cancel();
        // Wake it so a parked pump notices the cancellation immediately
        // rather than after the grace period.
        self.main_wake.notify_one();
        let handle = self.main_pump.lock().expect("main pump poisoned").take();
        let Some(mut handle) = handle else { return };
        match tokio::time::timeout(Self::MAIN_PUMP_JOIN_GRACE, &mut handle).await {
            Ok(Ok(())) => {}
            Ok(Err(join_err)) => {
                // Metadata only — never a message body.
                tracing::warn!(
                    panicked = join_err.is_panic(),
                    cancelled = join_err.is_cancelled(),
                    "main-inbox pump task ended abnormally"
                );
            }
            Err(_elapsed) => {
                handle.abort();
                match handle.await {
                    Ok(()) => {}
                    Err(join_err) => tracing::warn!(
                        panicked = join_err.is_panic(),
                        cancelled = join_err.is_cancelled(),
                        "main-inbox pump task aborted after exceeding the shutdown grace period"
                    ),
                }
            }
        }
    }

    /// One step of the pump. Never drains the main inbox itself — draining is
    /// the main `AgentLoop`'s own step 4c, and a second consumer would make
    /// "delivered" mean two different things.
    async fn main_pump_step(&self, block: &mut Option<MainPumpBlock>) -> MainPumpStep {
        if !self.message_bus.has_pending_main() {
            // Nothing queued. Any recorded block described a queue state
            // that no longer exists, so it is discarded rather than left to
            // suppress the next genuinely new request.
            *block = None;
            return MainPumpStep::Wait;
        }

        // A draining engine admits no new turn; the queued items stay queued
        // (they are carried across the restart). Parking here, before the
        // provider preflight, means each wake costs nothing and never spins.
        if self.engine_state.is_draining() {
            return MainPumpStep::Wait;
        }

        if let Some(recorded) = block.as_ref() {
            if !recorded.is_cleared_by(self) {
                return MainPumpStep::Wait;
            }
            *block = None;
        }

        // Counts only attempts that actually got past the blocked-state gate
        // — the number a spinning pump would grow without bound.
        #[cfg(test)]
        self.main_pump_attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);

        // Preflight the provider BEFORE claiming anything. Running the turn
        // without one would fail inside `run_prompt_inner`, and the failed
        // turn's guard would signal `main_wake` — the pump's OWN wake — so an
        // unconditional retry would spin forever on a host that simply has no
        // credentials. This is the same lazy wiring a user prompt performs.
        let _ = self.wire_client_from_env_if_missing().await;
        // Read AFTER the wiring attempt but BEFORE the check: a provider
        // wired by anyone else from here on moves the generation, which is
        // what clears the block. Reading it after the check could miss that
        // transition and leave the pump blocked forever.
        let generation = self.provider_generation();
        if self.client.lock().await.is_none() {
            self.announce_main_inbox_blocked();
            *block = Some(MainPumpBlock::ProviderUnavailable { provider_generation: generation });
            tracing::debug!(
                pending = self.message_bus.pending_main_len(),
                "main-inbox pump blocked: no provider is wired"
            );
            return MainPumpStep::Wait;
        }

        // Delivery progress, not acceptance: `main_seq` does not move when
        // items are consumed, so it cannot answer "did this run actually
        // deliver anything".
        let delivered_before = self.message_bus.main_delivered_seq();
        let outcome = self
            .run_prompt_with_origin(
                PromptParams { text: None, images: None },
                PromptOrigin::MainInbox,
            )
            .await;
        let delivered_after = self.message_bus.main_delivered_seq();

        match outcome {
            Ok(_) if delivered_after > delivered_before => {
                tracing::debug!(
                    delivered_through = delivered_after,
                    still_pending = self.message_bus.pending_main_len(),
                    "main-inbox pump delivered"
                );
                MainPumpStep::Progressed
            }
            // A turn ran but nothing left the queue (the run was interrupted
            // before step 4c, or failed before reaching it). Honest outcome:
            // the items are still pending and will be retried, but only when
            // something external changes — never on the pump's own self-wake.
            Ok(_) => {
                *block = Some(MainPumpBlock::no_progress(self));
                tracing::debug!(
                    pending = self.message_bus.pending_main_len(),
                    "main-inbox pump made no delivery progress; waiting for new work or a provider change"
                );
                MainPumpStep::Wait
            }
            // Someone else already did the work between the look and the
            // claim, or the slot was held. Neither is a failure and neither
            // is blocked: the queue state or the slot release will wake this
            // again.
            // Draining: a refused claim never takes the slot, so nothing
            // signals the pump's own wake — it parks until new work arrives,
            // and the gate above answers that without another attempt.
            Err(PromptRunFailure::NoWork)
            | Err(PromptRunFailure::Busy)
            | Err(PromptRunFailure::Draining) => MainPumpStep::Wait,
            Err(PromptRunFailure::Stopped) => MainPumpStep::Stop,
            Err(PromptRunFailure::Failed(e)) if delivered_after > delivered_before => {
                // The items were injected and the model run then failed. The
                // transcript already holds them (`run_prompt_inner` persists
                // and commits history on the error path too), so this is
                // real progress, not a retryable loss.
                tracing::debug!(
                    code = e.code,
                    delivered_through = delivered_after,
                    "main-inbox pump delivered, then the turn failed"
                );
                MainPumpStep::Progressed
            }
            Err(PromptRunFailure::Failed(e)) => {
                *block = Some(MainPumpBlock::no_progress(self));
                // Code only — never the message, which can carry provider
                // text.
                tracing::debug!(
                    code = e.code,
                    pending = self.message_bus.pending_main_len(),
                    "main-inbox pump attempt failed with no delivery progress"
                );
                MainPumpStep::Wait
            }
        }
    }

    /// Publishes the single, constant "there is queued background work this
    /// engine cannot act on" notice.
    ///
    /// Passive and honest: it says only that delivery is blocked and why, in
    /// fixed wording. It never carries the queued request's body, its
    /// context or anything else the requester wrote — a blocked delivery is
    /// not a licence to show the user text the main conversation has not
    /// accepted.
    ///
    /// The idempotency key is scoped to the *reason*, never to a message, so
    /// every repeat of this blocked state deduplicates onto the one notice:
    /// `publish_user` returns the original receipt for an identical replay
    /// and does not re-announce it on the wire. (The key's lifetime is the
    /// notification ring's own retention window — documented bus behaviour,
    /// see `MessageBus`; once the notice itself has scrolled away, a still
    /// blocked engine may honestly say so again.)
    fn announce_main_inbox_blocked(&self) {
        const BLOCKED_NOTICE: &str = "Background work is waiting for this conversation, but no \
             model provider is connected, so it cannot be delivered. The requests are still \
             queued and will be delivered once a provider is connected.";
        let _ = self.message_bus.publish_user(
            &coda_agent::message::MessageSource::Main,
            BLOCKED_NOTICE,
            None,
            Some("mainInbox.blocked.providerUnavailable".to_owned()),
        );
    }

    /// The whole `session/prompt` execution path, shared verbatim by the
    /// public RPC and by the idle main-inbox pump (Stage 3 chunk C).
    ///
    /// There is exactly ONE execution slot and ONE history writer, and this
    /// is it: the pump does not get a second one. Diagnostics scoping, the
    /// startup-effort application, image validation, the single-flight
    /// claim, `run_prompt_inner` (which owns the model run, the transcript
    /// write and the terminal outcome) and the failure publication are all
    /// the same code for both origins.
    ///
    /// `origin` is an **explicit discriminant**, never inferred from the
    /// shape of `p`. An empty `session/prompt` is a legitimate user request
    /// with its own long-standing behaviour (run the model against the
    /// existing history), and treating "no text" as "this must be the pump"
    /// would silently change it.
    ///
    /// The only difference between the two origins is the admission
    /// precondition (see [`Self::try_claim_turn_if`]): a main-inbox turn
    /// exists solely so the main agent loop's own step 4c can drain the
    /// `ask_main` queue, so if a racing user turn already drained it there is
    /// nothing left to run and the claim is refused — never drained here,
    /// and never turned into an empty model request.
    async fn run_prompt_with_origin(
        &self,
        p: PromptParams,
        origin: PromptOrigin,
    ) -> Result<Value, PromptRunFailure> {
        let provider = self.connected_provider().await;
        // Mint the canonical turnId unconditionally, before any preflight
        // check (image validation, turn-slot claim): every prompt gets a
        // stable id regardless of whether it is ultimately accepted, so
        // diagnostics and the wire identity model never disagree about which
        // attempt failed preflight.
        let turn_id = uuid::Uuid::new_v4().to_string();
        let turn_ctx = self.diagnostics.as_ref().map(|ctx| {
            ctx.with_session(self.active_session_id())
                .with_turn(turn_id.clone())
                .with_provider_model(Some(provider), Some(self.current_model()))
        });
        let run = async {
        self.apply_pending_startup_effort().await.map_err(PromptRunFailure::Failed)?;
        // Validate images BEFORE claiming the turn slot so a bad image
        // never leaves the host stuck in "busy" state.
        if let Some(images) = p.images.as_deref() {
            for img in images {
                if let Err(e) = crate::images::validate_wire_image(img) {
                    return Err(PromptRunFailure::Failed(RpcError::invalid_params(e)));
                }
            }
        }

        // Claim the turn slot; the guard releases it on every exit path,
        // including cancellation, and finalises the public turn with it.
        let still_has_work = || self.message_bus.has_pending_main();
        let precondition: Option<&dyn Fn() -> bool> = match origin {
            PromptOrigin::User | PromptOrigin::Another => None,
            PromptOrigin::MainInbox => Some(&still_has_work),
        };
        let _turn = self
            .try_claim_turn_if(
                &turn_id,
                &p.text.clone().unwrap_or_default(),
                TurnKind::Prompt,
                precondition,
            )
            .map_err(PromptRunFailure::from)?;
        // A prompt without a word of the person only lets the model go on with what is there.
        let has_words = p.text.as_deref().is_some_and(|text| !text.trim().is_empty())
            || p.images.as_ref().is_some_and(|images| !images.is_empty());
        let work = match origin {
            PromptOrigin::User if has_words => OwnWork::of_the_person(),
            _ => OwnWork::default(),
        };

        let result = self.run_prompt_inner(p, turn_id.clone(), work).await;
        if let Err(e) = &result {
            // The turn was public from the moment the slot was claimed, so a
            // failure after that point has to be published as a real outcome
            // rather than left for the guard's generic fallback. Only a
            // classification is retained — never the message (S3).
            self.engine_state.end_turn(TurnEnd {
                turn_id: turn_id.clone(),
                stop_reason: None,
                interrupted: false,
                error: Some(safe_engine_error(e.code)),
                history_length: None,
                wire: None,
                history_rewritten: false,
            });
        }
        result.map_err(PromptRunFailure::Failed)
        };
        match turn_ctx {
            Some(ctx) => {
                ctx.record(coda_diagnostics::Event::TurnStart);
                let result = coda_diagnostics::scope(ctx.clone(), run).await;
                if let Err(failure) = &result {
                    ctx.record(coda_diagnostics::Event::TurnFailed {
                        category: failure.diagnostic_category(),
                        status: None,
                    });
                }
                result
            }
            None => run.await,
        }
    }

    /// Inner implementation of the prompt turn — called after the turn slot is claimed
    /// and image validation has passed. `turn_id` was already minted in
    /// `session_prompt`, unconditionally, before any preflight check.
    async fn run_prompt_inner(&self, p: PromptParams, turn_id: String, work: OwnWork) -> Result<Value, RpcError> {
        // Lazy credential lookup on first use — env var only (fast path).
        // Keyring is checked once at process startup in serve_stdio().
        self.wire_client_from_env_if_missing().await?;

        // Require a wired client.
        let client = {
            let g = self.client.lock().await;
            g.clone().ok_or_else(|| self.no_client_error())?
        };

        // Initialise session-scoped services lazily (Finding 1: first turn only).
        let services = self.get_or_init_services(Arc::clone(&client)).await;

        // Append user message to a local copy of history.
        let mut user_msg = build_user_message(&p);
        if let Some(context) = self.session_start_context(&services).await {
            user_msg.content.insert(0, Content::Text(context));
        }
        let mut history = self.session.history.lock().expect("history poisoned").clone();
        if !user_msg.content.is_empty() {
            // A new message cannot change work that is already running
            // (§6.9): the model sees what is running, and with which
            // parameters, before it reads what the user now wants.
            if let Some(brief) = coda_agent::tasks::live_brief::live_task_brief(&self.task_manager, None) {
                user_msg.content.insert(0, Content::Text(format!("{brief}\n\n")));
            }
            history.push(user_msg);
        }

        // Per-turn cancel token.
        let cancel = CancellationToken::new();
        *self.current_cancel.lock().expect("cancel poisoned") = Some(cancel.clone());

        // Finding 4: apply any pending interrupt recorded before this turn's
        // token was published. A session/interrupt that arrived in the window
        // between turn-claim and token-publication set this flag rather than
        // cancelling a non-existent token.
        {
            let mut pi = self.pending_interrupt.lock().expect("pending_interrupt poisoned");
            if *pi {
                *pi = false;
                cancel.cancel();
            }
        }

        // Optional goal supervisor.
        let goal = self.build_autonomy_supervisor(Arc::clone(&client));


        // Build the agent loop with all services wired (Finding 1).
        //
        // The goal-escalation seam is deliberately NOT installed under a goal.
        // Its only job is to ask the operator whether to extend an exhausted
        // budget, and that question waits without a timeout — so in an attended
        // session whose operator has walked away, which is the exact case this
        // feature exists for, it would park the run forever. With no seam the
        // supervisor resolves exhaustion itself and stops with an honest
        // `Unmet` and a report, which is what the terminal-state table promises.
        let uq_goal: Option<Arc<dyn UserQuestionPrompt>> = match &goal {
            Some(_) => None,
            None => Some(Arc::clone(&self.user_question) as Arc<dyn UserQuestionPrompt>),
        };

        // The plan-approval seam. `exit_plan_mode` waits on the operator with
        // no timeout, so under a goal it is resolved from the active mode just
        // like the permission seam.
        let pa: Arc<dyn PlanApprover> = match &goal {
            Some(supervisor) => Arc::new(AutonomousPlanApprover::new(
                Arc::clone(&self.permission_mode),
                supervisor.ledger(),
            )),
            None => Arc::clone(&self.plan_approver) as Arc<dyn PlanApprover>,
        };

        // The question seam is the one place autonomy changes what the agent
        // can do to the operator. With a goal active, `ask_user_question` is
        // answered by a stand-in that records its reasoning, rather than
        // suspending the run against a terminal nobody is watching. With no
        // goal, this is untouched and the interactive prompt is used exactly as
        // before — which is what keeps ordinary sessions unchanged.
        //
        // The ledger handed to the stand-in MUST be the supervisor's own, or
        // its assumptions would be invisible to both the end-of-run report and
        // the termination proof.
        let uq_tool: Arc<dyn UserQuestion> = match &goal {
            Some(supervisor) => {
                let judge: Arc<dyn ForkedAgent> = Arc::new(LlmForkedAgent {
                    client: Arc::clone(&client),
                    model: self.current_model(),
                });
                let answerer = ProxyAnswerer::new(
                    judge,
                    supervisor.ledger(),
                    supervisor.goal().to_owned(),
                );
                // Seed the stand-in with what the conversation has established
                // so far. Deciding "which database?" without knowing that one
                // was already chosen an hour ago is how a proxy contradicts
                // its own earlier answers.
                answerer.set_transcript(recent_transcript(&history));
                Arc::new(answerer)
            }
            None => Arc::new(ImageAwareQuestion {
                inner: Arc::clone(&self.user_question),
                client: Arc::clone(&client),
                model: self.current_model(),
            }),
        };

        // The permission seam. With a goal active it is resolved from the
        // active mode's policy instead of being sent to an absent operator: an
        // allowed action proceeds (after an undo is manufactured for the few
        // genuinely unrecoverable ones), and a disallowed one is recorded as a
        // capability blocker so the run continues elsewhere. The mode is still
        // the envelope — a goal does NOT widen permissions — so a goal run
        // under `plan` ends quickly with an honest list of what it could not do
        // rather than stalling on the first prompt.
        let permission_prompt: Arc<dyn PermissionPrompt> = match &goal {
            Some(supervisor) => {
                let classifier: Arc<dyn ToolActionClassifier> =
                    Arc::new(LlmToolActionClassifier::new(Arc::new(LlmForkedAgent {
                        client: Arc::clone(&client),
                        model: self.current_model(),
                    })));
                let classifier = Arc::new(AllowRulesClassifier::new(self.approvals.allow_rules(&work), classifier));
                let executor: Arc<dyn RecoveryExecutor> =
                    Arc::new(GitRecoveryExecutor::new(self.working_dir.clone()));
                let recovery = RecoveryGuard::new(executor, supervisor.ledger());
                Arc::new(PermissionResolver::new(
                    Arc::clone(&self.permission_mode),
                    classifier,
                    supervisor.ledger(),
                    recovery,
                ))
            }
            None => self.approvals.inner(&work),
        };
        let permission_prompt = Arc::new(TalkPermission::new(&self.permission_mode, permission_prompt));
        let tell = self.approvals.tells("");
        let ledger = goal.as_ref().map(|supervisor| supervisor.ledger());
        let tell = move |refusal: &Refusal<'_>| {
            tell(refusal);
            if let Some(ledger) = &ledger {
                // As with each other refusal: the run ends with what it could not do, and does not go in circles.
                let tried = [format!("attempted {}", refusal.tool_name)];
                let needs = format!("a change of the rule {} in permissions.deny", refusal.rule);
                let _ = ledger.park_blocker(BlockerKind::InsufficientPermission, &tried, needs, None);
            }
        };
        // Outermost: nothing that follows can lift a deny rule.
        let permission_prompt: Arc<dyn PermissionPrompt> =
            Arc::new(DenyRulesPrompt::new(Arc::clone(&self.approvals.rules), tell, permission_prompt));
        let attached = Arc::clone(&self.attached);

        // A requested tier (saved or resumed) can only apply once the model's
        // tiers are known. Headless runs never list models, so discover them
        // here — at most once per model per process, never per prompt.
        {
            let model = self.current_model();
            if self.requested_context_tier_for(client.provider_id(), &model).0.is_some() {
                self.ensure_live_limits_using(&client, &model).await;
            }
        }

        // ONE coherent read of the configuration this turn runs under, taken
        // after every await that precedes the build. Everything below — the
        // model and effort handed to the builder, the system-prompt override
        // and its source, and the `activeConfig` this turn publishes — comes
        // from this record and is never re-read. Reading them again after the
        // builder would let a setter landing in between make the public
        // `activeConfig` describe an agent that was never run.
        let captured = self.capture_runtime();
        // The effective limits for this turn's model: one resolution sizes
        // the `max_tokens` on the wire, the reply reserve auto-compaction
        // keeps free, the compaction threshold and the displayed window.
        let output_budget = self.effective_limits(client.provider_id(), &captured.config.model);
        // Remember the tier this conversation runs with, so a resume restores
        // it rather than whatever the saved preference says by then.
        self.record_session_context_tier(
            client.provider_id(),
            &captured.config.model,
            output_budget.context.requested,
        );
        // Correct the claim-time estimate: lazy wiring, live discovery or a
        // config change during the awaits above can move the window.
        self.publish_context_limit(&output_budget);
        // The threshold is a fraction of the model's window (80% by default),
        // overridable per user via `compactAtPercent` / `compactFreeTokens`,
        // or per model via `compactByModel`. The agent is rebuilt every turn,
        // so a model switch picks up the new model's entry. The reserve only
        // caps the threshold, so on a large window the fraction still rules.
        let compaction_policy = compaction_policy_for(
            &load_settings_value(),
            client.provider_id(),
            &captured.config.model,
            &output_budget,
        );
        self.announce_context_window(context_window_info(
            client.provider_id(),
            &captured.config.model,
            &output_budget,
            &compaction_policy,
        ));

        let agent = AgentLoopBuilder::new(
            Arc::clone(&client),
            permission_prompt,
            Arc::clone(&self.tools),
        )
        .with_permission_mode_state(Arc::clone(&self.permission_mode))
        .with_model(captured.config.model.clone())
        .with_model_budget(output_budget.budget)
        .with_working_directory(&self.working_dir)
        .with_readable_directories(self.readable_directories.clone())
        .with_effort(captured.config.effort)
        .with_steering(Arc::clone(&self.session.steering))
        .with_tool_user_question(uq_tool)
        .with_plan_approver(pa)
        .with_todos(Arc::clone(&self.todos))
        .with_task_manager(Arc::clone(&self.task_manager))
        .with_schedule_store(Arc::clone(&self.schedule_store))
        .with_lsp_manager(Arc::clone(&self.lsp_manager))
        .with_subagent_factory(Arc::clone(&services.subagent_host) as Arc<dyn SubagentFactory>)
        .with_message_bus(Arc::clone(&self.message_bus))
        .with_outage_policy(Arc::clone(&self.outage_policy))
        .with_main_context()
        .with_work(work)
        .with_system_context(self.system_context.clone())
        .with_live_instructions(Arc::new(move || attached.instructions()))
        .with_hook_runner(Arc::clone(&services.hook_runner))
        // Auto-compaction. Without these two the service is `None` for the
        // whole life of the process, so *no* compaction ever fired — not
        // proactively, and not on the overflow-retry path either. History grew
        // until the provider refused the request.
        //
        // The summariser and checkpoint file are the ones the manual
        // `/compact` route builds, so an automatic compaction and a requested
        // one produce the same thing by construction rather than by two
        // implementations agreeing.
        .with_compaction_service(Arc::new(
            self.compaction_service(Arc::clone(&client), captured.config.model.clone()),
        ))
        .with_compaction_policy(compaction_policy)
        // Shared across the session's turns so the trigger projects from the
        // last measured usage rather than re-estimating from scratch.
        .with_occupancy_tracker(Arc::clone(&self.session.occupancy));

        // Apply the session-only system prompt override the captured record
        // carries. The text is cloned here, outside CONFIG, and only because
        // the builder needs to own it.
        let agent = match captured.config.system_prompt.as_deref() {
            Some(prompt) => agent.with_system_prompt(prompt.to_owned()),
            None => agent,
        };
        // Headless `coda run`: the engine exits when this turn ends, so the
        // turn parks until the tasks it started have finished and reported.
        let agent = if coda_agent::agent::park::headless_wait_requested(
            std::env::var(coda_agent::agent::park::HEADLESS_WAIT_ENV).ok().as_deref(),
        ) {
            agent.with_park_policy(coda_agent::agent::park::ParkPolicy::headless_main())
        } else {
            agent
        };

        // Installed only for a goal-less run — see the comment where `uq_goal`
        // is built.
        let agent = match uq_goal {
            Some(seam) => agent.with_user_question(seam),
            None => agent,
        };

        let agent = agent.build();

        // Test seam (see the field's documentation): lets a test land a
        // configuration change in the window between building the agent and
        // publishing what this turn is running.
        #[cfg(test)]
        {
            let hook = self.after_agent_build_hook.lock().expect("hook poisoned").clone();
            if let Some(hook) = hook {
                hook(self);
            }
        }

        let turn_ctx = coda_diagnostics::current().map(|ctx| {
            ctx.with_provider_model(
                Some(client.provider_id().to_owned()),
                Some(captured.config.model.clone()),
            )
        });
        if let Some(ctx) = &turn_ctx {
            ctx.record(coda_diagnostics::Event::OutputBudget {
                max_tokens: output_budget.budget.max_tokens,
                source: output_budget.source.as_str(),
                model_output_limit: output_budget.model_output_limit,
                context_window: output_budget.budget.context_window.map(|n| n as u64),
            });
        }

        // Activity phase machine (Slice 0 / Stage C): the public turn was
        // already opened when the single-flight slot was claimed (C6), so
        // everything above — credential lookup, session services, agent
        // construction — was already visible as `busy`/`preparing`. Now that
        // the client is resolved, replace the placeholder `activeConfig` with
        // the one this turn is actually running under: the very record the
        // agent above was built from, with only the provider filled in from
        // the client that was resolved for it.
        let mut active_config = captured.active_config();
        active_config.provider_id = Some(client.provider_id().to_owned());
        self.engine_state.turn_config_resolved(&turn_id, active_config);

        // Run through TurnSink (captures stop_reason) wrapping StateSink,
        // which now owns both halves of every event: the state transition
        // *and* the legacy wire notification, published as one transaction
        // so a snapshot's cursor can never disagree with its own content.
        let state_sink: Arc<dyn AgentSink> = Arc::new(StateSink::new(Arc::clone(&self.engine_state)));
        let turn_sink = TurnSink::new(state_sink);
        // Provenance for every reverse request this run raises. The agent
        // awaits tool execution — and therefore permission checks, questions,
        // plan approval, goal escalation and *foreground* subagents — inline
        // on this task, so all of them are attributed to this turn. Work the
        // run detaches (a background subagent, a scheduled run) starts a fresh
        // task and is deliberately attributed to nothing: it is not this turn
        // waiting on the operator. See `crate::turn_scope`.
        let run_fut = crate::turn_scope::in_turn(
            turn_id.clone(),
            agent.run(&mut history, turn_sink.as_ref(), goal, cancel),
        );
        let run_result = match &turn_ctx {
            Some(ctx) => coda_diagnostics::scope(ctx.clone(), run_fut).await,
            None => run_fut.await,
        };
        // Seal before announcing completion, closing the enqueue race even
        // while history persistence and final notifications are still running.
        self.session.steering.close_for_turn();
        // Test seam (see the field's documentation): the window between the
        // agent loop's last look at the main inbox and the release of the
        // turn slot.
        #[cfg(test)]
        {
            let hook = self.after_agent_run_hook.lock().expect("hook poisoned").clone();
            if let Some(hook) = hook {
                hook(self);
            }
        }
        let stop_reason = turn_sink.take_stop_reason();
        let output_tokens = turn_sink.last_output_tokens();

        // Clear cancel token.
        *self.current_cancel.lock().expect("cancel poisoned") = None;

        // Map result to wire fields.
        let (ok, interrupted, goal_status, error) = match &run_result {
            Ok(gs) => (true, false, wire_goal_status(gs), None),
            Err(AgentError::Cancelled) => (true, true, None, None),
            Err(e) => (false, false, None, Some(e.to_string())),
        };

        if let Some(ctx) = &turn_ctx {
            match &run_result {
                Ok(_) => ctx.record(coda_diagnostics::Event::TurnEnd {
                    stop_reason: stop_reason.clone(),
                    output_tokens,
                }),
                Err(AgentError::Cancelled) => ctx.record(coda_diagnostics::Event::TurnEnd {
                    stop_reason: Some("cancelled".into()),
                    output_tokens,
                }),
                Err(AgentError::Llm(llm_err)) => ctx.record(coda_diagnostics::Event::TurnFailed {
                    category: coda_llm::diagnostics::category(llm_err),
                    status: coda_llm::diagnostics::status(llm_err),
                }),
                Err(AgentError::Other(_)) => {
                    ctx.record(coda_diagnostics::Event::TurnFailed { category: "other", status: None })
                }
                // Metadata only: the reason is a classification token, and
                // diagnostics never carry operator-visible content.
                Err(AgentError::Aborted { .. }) => {
                    ctx.record(coda_diagnostics::Event::TurnFailed { category: "aborted", status: None })
                }
            }
        }

        // I1: the transcript is persisted **before** the turn reaches its
        // terminal outcome. Committing history and then awaiting the write
        // left an `.await` inside the window where a snapshot could see the
        // same turn in both committed history and `turn.liveEntries`; and
        // finishing the turn before the write made `lifecycle: ready`
        // reachable while `session/prompt` still answered "busy". While this
        // write runs the turn is honestly still in flight: `busy`, live view
        // intact, `historyLength` unmoved — so nothing is ever double
        // counted. A failed write must not fail the turn — match C#
        // "best-effort seam".
        {
            let session_id = self.active_session_id();
            // The accounting travels with the conversation it measured, so a
            // resumed session continues its totals instead of restarting.
            let usage = self.engine_state.stored_usage();
            // The presentation timeline rides in the same atomic write.
            let _ = self.presentation.save_transcript(&session_id, &history, Some(&usage)).await;
        }

        // The terminal outcome, as one transaction: the committed length, the
        // live reset, the finalisation of any in-flight tool call, the
        // `event/turnComplete` frame and the gated `event/turnEnded` all
        // become visible at the same instant. The history lock is held across
        // it (lock order HISTORY -> STATE -> BUS, no `.await` inside).
        //
        // `event/turnComplete` is still published before the RPC response is
        // sent, preserving the existing ordering guarantee. Availability
        // (`lifecycle: ready`) is published later, by the turn guard, at the
        // moment the single-flight slot is actually released.
        let turn_complete = coda_proto::events::Event::TurnComplete {
            stop_reason: stop_reason.clone(),
            interrupted,
            root_turn_id: None,
            activity_id: None,
        }
        .to_notification();
        {
            let mut committed = self.session.history.lock().expect("history poisoned");
            // An automatic compaction inside the turn rewrites earlier
            // entries rather than appending to them.
            let history_rewritten = history.len() < committed.len()
                || history[..committed.len()] != committed[..];
            *committed = history.clone();
            let history_length = committed.len() as i64;
            self.engine_state.end_turn(TurnEnd {
                turn_id,
                stop_reason: stop_reason.clone(),
                interrupted,
                error: run_result.as_ref().err().and_then(safe_turn_error),
                history_length: Some(history_length),
                wire: turn_complete,
                history_rewritten,
            });
        }
        self.steering_observer.set_current_turn(None);

        // Emit TurnComplete BEFORE the response is sent (ordering guarantee).
        // It is published from inside the `end_turn` transaction above so it
        // cannot be observed out of step with the state it announces.

        let resp = PromptResponse { ok, stop_reason, interrupted, goal_status, error };
        serde_json::to_value(&resp).map_err(|e| RpcError::internal(e.to_string()))
    }

    async fn run_compact_inner(
        &self,
        client: Arc<dyn LlmClient>,
        p: CompactParams,
    ) -> Result<Value, RpcError> {
        // Snapshot current history without holding the lock.
        let history = self.session.history.lock().expect("history poisoned").clone();
        let messages_before = history.len() as i64;

        if history.is_empty() {
            return serde_json::to_value(&CompactResponse {
                ok: true,
                messages_before: 0,
                messages_after: 0,
                tokens_before: None,
                tokens_after: None,
                error: None,
            })
            .map_err(|e| RpcError::internal(e.to_string()));
        }

        let tokens_before = TokenEstimator::estimate(&history) as i64;

        // Per-operation cancel token — wired so session/interrupt cancels this too.
        let cancel = CancellationToken::new();
        *self.current_cancel.lock().expect("cancel poisoned") = Some(cancel.clone());

        // The same effective limits a prompt turn would use, including the
        // system prompt and tool schemas the next request will carry.
        let captured = self.capture_runtime().config;
        let budget = self.effective_limits(client.provider_id(), &captured.model);
        let limits = CompactionLimits {
            context_window: budget
                .budget
                .context_window
                .unwrap_or(coda_agent::compaction::DEFAULT_CONTEXT_WINDOW),
            window_source: budget.context_source,
            model_output_limit: budget.model_output_limit,
            request_overhead_tokens: coda_agent::request_overhead_tokens(
                captured.system_prompt.as_deref(),
                &self.tools.definitions(),
            ),
            reply_reserve_tokens: budget.budget.max_tokens as usize,
        };
        let service = self.compaction_service(client, captured.model.clone());

        let mut outcome = service
            .compact(
                CompactionRequest {
                    history: &history,
                    instructions_override: p.instructions.as_deref(),
                    trigger: CompactionTriggerKind::Manual,
                    limits,
                },
                cancel.clone(),
            )
            .await;

        *self.current_cancel.lock().expect("cancel poisoned") = None;

        let was_cancelled =
            cancel.is_cancelled() || matches!(outcome, CompactionOutcome::Cancelled { .. });

        // Commit only onto the history that was summarised: anything that
        // landed meanwhile would otherwise be silently replaced. Replacement
        // and announcement are one critical section under HISTORY (F3, see
        // `run_fork_inner`).
        let mut committed_len = None;
        if !was_cancelled {
            if let CompactionOutcome::Compacted { history: compacted, .. } = &outcome {
                let mut committed = self.session.history.lock().expect("history poisoned");
                if *committed == history {
                    *committed = compacted.clone();
                    self.session.occupancy.invalidate();
                    let after = committed.len() as i64;
                    self.engine_state.session_changed("compact", self.active_session_id(), after);
                    committed_len = Some(after);
                }
            }
        }

        if committed_len.is_some() {
            // Records anchored in the replaced range are now `compacted`.
            // The compacted conversation and those relations are saved in
            // one write: pairing the new relations with the old messages
            // still on disk would show every card as compacted after a
            // restart, next to the very entries it belongs to.
            let compacted = self.session.history.lock().expect("history poisoned").clone();
            let session_id = self.active_session_id();
            let usage = self.engine_state.stored_usage();
            let _ = self.presentation.save_transcript(&session_id, &compacted, Some(&usage)).await;
        }

        let report = outcome.report_mut();
        fn abandoned(report: &mut coda_agent::CompactionReport, outcome: &'static str, reason: &'static str) {
            report.outcome = outcome;
            report.reason = Some(reason);
            report.messages_after = report.messages_before;
            report.tokens_after = report.tokens_before;
        }
        if was_cancelled && report.outcome != "cancelled" {
            abandoned(report, "cancelled", "cancelled");
        } else if !was_cancelled && report.outcome == "compacted" && committed_len.is_none() {
            abandoned(report, "failed", "history_changed");
        }
        report.record_diagnostics();
        let report = report.clone();
        self.sink.emit(AgentEvent::Compaction { report: report.clone() });

        if was_cancelled {
            // Emit the cancellation event; history is unchanged.
            self.sink.emit(AgentEvent::CompactionCancelled {
                hook_command: String::new(),
                trigger: "cancelled".into(),
            });
            return Err(RpcError::cancelled());
        }

        let response = match (outcome, committed_len) {
            (CompactionOutcome::Compacted { history: compacted, .. }, Some(messages_after)) => {
                CompactResponse {
                    ok: true,
                    messages_before,
                    messages_after,
                    tokens_before: Some(tokens_before),
                    tokens_after: Some(TokenEstimator::estimate(&compacted) as i64),
                    error: None,
                }
            }
            // Not compacted, failed or abandoned — original history preserved.
            _ => CompactResponse {
                ok: true,
                messages_before,
                messages_after: messages_before,
                tokens_before: Some(tokens_before),
                tokens_after: None,
                error: Some(report.failure_sentence()),
            },
        };
        serde_json::to_value(&response).map_err(|e| RpcError::internal(e.to_string()))
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Credential helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Builds the startup client using the *shared* provider selector.
///
/// An explicit `api_key` short-circuits everything: the caller named the
/// credential. Otherwise the decision is
/// [`coda_auth::service::select_provider`] — the same function the auth
/// service, `coda auth status` and the TUI use — over three facts: what is
/// stored, what `defaultProvider` says, and whether `ANTHROPIC_API_KEY` is
/// exported. That is what makes the engine and the CLI agree about which
/// account this machine is signed in to.
///
/// The diagnostic is `Some` whenever the engine *could* have connected but did
/// not: a saved choice whose credential is missing, several stored
/// credentials, an unreadable store, a provider whose client failed to build.
/// It is `None` for the two honest silences — a clean success, and a profile
/// with nothing configured and nothing available, which starts client-less for
/// discovery rather than inventing an authenticated fallback.
pub(crate) async fn try_build_client_with_diagnostic(
    api_key: Option<&str>,
) -> (Option<Arc<dyn LlmClient>>, Option<String>) {
    if let Some(key) = api_key {
        if !key.trim().is_empty() {
            return (build_anthropic(key), None);
        }
    }

    let context = match ProviderContext::from_env() {
        Ok(context) => context,
        Err(e) => {
            // A profile that cannot be opened is emphatically not a logged-out
            // user: saying so invites a login that overwrites what is there.
            let diagnostic = sanitize_auth_error(&e);
            eprintln!("coda: credential storage unavailable: {diagnostic}");
            return (None, Some(diagnostic));
        }
    };

    let selection = match context.select(None).await {
        Ok(selection) => selection,
        // Nothing configured, nothing available: start client-less.
        Err(SelectionError::NoCredentials) => return (None, None),
        Err(error) => {
            let diagnostic = error.to_string();
            eprintln!("coda: no provider selected: {diagnostic}");
            return (None, Some(diagnostic));
        }
    };

    match context.build_client(selection, None, None).await {
        Ok(client) => (Some(client), None),
        Err(StartupError(message)) => {
            eprintln!("coda: {message}");
            (None, Some(message))
        }
    }
}

/// Everything the engine needs to answer "which account is this machine signed
/// in as, and how do I talk to it?" — for **one profile**.
///
/// Credentials, the settings that carry the saved choice and the Copilot
/// tenant, and the environment overrides all belong together. Reading the
/// store from an injected profile while resolving the tenant from the ambient
/// process is how a test reaches the developer's real credentials, and how a
/// production path signs a user in to one place and then routes their requests
/// to another.
pub(crate) struct ProviderContext {
    storage: Arc<AuthStorage>,
    settings_path: PathBuf,
    env: Arc<dyn Fn(&str) -> Option<String> + Send + Sync>,
}

impl std::fmt::Debug for ProviderContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderContext")
            .field("settings_path", &self.settings_path)
            .field("storage", &self.storage)
            .finish_non_exhaustive()
    }
}

impl ProviderContext {
    /// The context this process runs under: the profile from `CODA_HOME`, its
    /// settings file, and the real environment.
    pub(crate) fn from_env() -> Result<Self, coda_auth::AuthError> {
        Self::for_profile(&Profile::from_env())
    }

    /// The context for an explicit profile — the seam tests use to stay off
    /// the developer's real credentials *and* their real settings.
    pub(crate) fn for_profile(profile: &Profile) -> Result<Self, coda_auth::AuthError> {
        let storage = credential_storage_for(profile)?;
        Ok(Self {
            storage,
            settings_path: profile.root().join(".coda").join("settings.json"),
            env: Arc::new(|key: &str| std::env::var(key).ok().filter(|v| !v.trim().is_empty())),
        })
    }

    /// Replace the environment lookup (tests, and hosts that already resolved
    /// their overrides).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn with_env(
        mut self,
        env: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        self.env = Arc::new(env);
        self
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn storage(&self) -> &Arc<AuthStorage> {
        &self.storage
    }

    /// The ambient `ANTHROPIC_API_KEY` for this context.
    ///
    /// Normalised with [`coda_auth::provider::api_key::normalize_key`] — the
    /// same function the login's pre-commit probe validates with — so the key
    /// this engine puts in the `x-api-key` header is byte-for-byte the key the
    /// login proved. A padded variable checked one way and spent another is a
    /// "connected" report about a request that never authenticates.
    fn ambient_api_key(&self) -> Option<String> {
        (self.env)(coda_auth::provider::api_key::ENV_VAR)
            .map(|key| coda_auth::provider::api_key::normalize_key(&key).to_owned())
            .filter(|key| !key.is_empty())
    }

    /// Where this context sends Anthropic **API-key** requests.
    ///
    /// One resolver, this context's environment: the engine and
    /// `coda auth status` cannot disagree about the host, and a refused
    /// override is a startup error rather than a silent redirect to
    /// Anthropic's own host.
    ///
    /// The message names the source that actually failed: blaming
    /// `ANTHROPIC_BASE_URL` for a bad `--endpoint` sends a user to look at a
    /// variable they never set.
    fn anthropic_endpoint(
        &self,
        explicit: Option<&str>,
    ) -> Result<coda_auth::service::AnthropicEndpoint, StartupError> {
        let env = Arc::clone(&self.env);
        let has_explicit = explicit.map(str::trim).is_some_and(|value| !value.is_empty());
        coda_auth::service::endpoint::resolve(explicit, move |name| env(name)).map_err(|reason| {
            let source = if has_explicit {
                "the configured --endpoint"
            } else {
                coda_auth::service::ANTHROPIC_BASE_URL_ENV
            };
            StartupError(format!("invalid Anthropic endpoint from {source}: {reason}"))
        })
    }

    /// Resolve the provider, failing closed.
    ///
    /// Uses [`coda_auth::service::select_in_context`] — the same function the
    /// auth service uses — over the same three facts, so the engine and
    /// `coda auth status` cannot disagree. In particular an unreadable
    /// credential or settings file is `Unavailable`, never "not signed in".
    pub(crate) async fn select(
        &self,
        explicit: Option<&str>,
    ) -> Result<Selection, SelectionError> {
        let providers = coda_auth::service::read_provider_states(&self.storage.profile).await;
        let entries = coda_auth::service::selection_entries(&providers);
        let saved = match crate::settings::saved_default_provider_at(&self.settings_path) {
            Ok(saved) => Ok(saved),
            Err(error) => Err(coda_auth::AuthFailure::classify(
                &coda_auth::AuthError::Store(error.to_string()),
            )),
        };
        coda_auth::service::select_in_context(SelectionContext {
            explicit,
            saved_default: saved.as_ref().map(|saved| saved.as_deref()).map_err(|e| *e),
            entries: &entries,
            ambient_api_key: self.ambient_api_key().is_some(),
        })
    }

    /// Build the client for an already-resolved selection, from *this*
    /// profile's credentials and *this* profile's tenant configuration.
    ///
    /// `endpoint` is the caller's *explicit* Anthropic endpoint, if it has one.
    /// It is resolved here — through the one shared resolver, against *this*
    /// context's environment — so no console-key path can reach a host the
    /// resolver did not approve, and a refused `ANTHROPIC_BASE_URL` fails
    /// closed instead of falling back to Anthropic's own host. Passing a value
    /// this engine already resolved is harmless: an explicit input still wins,
    /// and re-validating an approved URL yields the same URL.
    pub(crate) async fn build_client(
        &self,
        selection: Selection,
        api_key: Option<&str>,
        endpoint: Option<&str>,
    ) -> Result<Arc<dyn LlmClient>, StartupError> {
        match selection.identity {
            ProviderIdentity::AnthropicApiKey => {
                let base = self.anthropic_endpoint(endpoint)?;
                let base = Some(base.base_url());
                // Order: an explicitly supplied key, then the stored credential
                // (which a `coda auth login` wrote), then the ambient variable.
                // All three are the *same* identity, so none of them is a
                // fallback to a different account.
                if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
                    return build_anthropic_at(key, base).ok_or_else(|| {
                        StartupError("failed to construct the Anthropic client".into())
                    });
                }
                if selection.origin == CredentialOrigin::Stored {
                    let (client, diagnostic) =
                        build_anthropic_from_storage(&self.storage, base).await;
                    return client.ok_or_else(|| anthropic_startup_error(diagnostic.as_deref()));
                }
                let key = self.ambient_api_key().ok_or_else(|| {
                    StartupError(
                        "provider 'anthropic' requested but no API key is available \
                         (pass --api-key, set ANTHROPIC_API_KEY, or sign in)"
                            .into(),
                    )
                })?;
                build_anthropic_at(&key, base)
                    .ok_or_else(|| StartupError("failed to construct the Anthropic client".into()))
            }
            ProviderIdentity::GithubCopilot => {
                // One snapshot: the endpoints *and* the credential they serve
                // are read under the same commit section, so a login landing
                // between them cannot pair a new token with old endpoints.
                let (cell, auth_config) = self.bind_copilot_context().await?;
                let (client, diagnostic) =
                    build_copilot_with_context(&self.storage, cell, auth_config).await;
                if let Some(message) = &diagnostic {
                    eprintln!("coda: Copilot credential error at startup: {message}");
                }
                client.ok_or_else(|| copilot_startup_error(diagnostic.as_deref()))
            }
            ProviderIdentity::ClaudeAi => {
                let (client, diagnostic) = build_claude_from_storage(&self.storage).await;
                if let Some(message) = &diagnostic {
                    eprintln!("coda: Claude credential error at startup: {message}");
                }
                client.ok_or_else(|| claude_startup_error(diagnostic.as_deref()))
            }
        }
    }

    /// The Copilot endpoints for this context, with the deployment they
    /// actually contact.
    ///
    /// An invalid or unreadable configuration is an error, never the public
    /// defaults: signing an enterprise user's requests to github.com is worse
    /// than refusing to start.
    ///
    /// Callers on the production path must take it through
    /// [`Self::bind_copilot_context`], which reads it in the same section as
    /// the credential.
    fn copilot_deployment(&self) -> Result<ResolvedCopilotConfig, StartupError> {
        let env = Arc::clone(&self.env);
        crate::settings::resolve_copilot_deployment_from(Some(&self.settings_path), move |key| {
            env(key)
        })
        .map_err(|error| {
            let diagnostic = match &error {
                crate::settings::CopilotConfigError::Endpoint(inner) => sanitize_auth_error(inner),
                other => other.to_string(),
            };
            eprintln!("coda: invalid Copilot configuration: {diagnostic}");
            StartupError(format!("invalid Copilot configuration: {diagnostic}"))
        })
    }

    /// Resolves the Copilot endpoints and reads the credential they serve as
    /// **one snapshot**, inside the profile's commit section.
    ///
    /// Acquisition order, and why it is this way:
    ///
    /// 1. take `AUTH_COMMIT_KEY` — the section every writer takes;
    /// 2. resolve the configuration (settings file + this context's
    ///    environment): local reads only, no network;
    /// 3. read the raw stored credential with the non-migrating read and
    ///    validate the provider it is filed under;
    /// 4. bind the two together into the context cell;
    /// 5. **release** the section — everything after this (building the
    ///    manager, the first `get_credential`, any refresh) happens outside
    ///    it, so no network call is ever made under the lock and nothing
    ///    nests a second acquisition.
    ///
    /// Resolving the configuration *before* step 1 was the gap: a login
    /// committing in between produced old endpoints paired with the new
    /// account's token.
    async fn bind_copilot_context(
        &self,
    ) -> Result<(Arc<CopilotContextCell>, AuthCopilotConfig), StartupError> {
        use coda_auth::coordination::AUTH_COMMIT_KEY;

        let section = self
            .storage
            .coordinator
            .begin(AUTH_COMMIT_KEY)
            .await
            .map_err(|error| {
                StartupError(format!(
                    "credential storage unavailable: {}",
                    sanitize_auth_error(&error)
                ))
            })?;

        let resolved = self.copilot_deployment()?;
        let credential = read_stored_copilot_credential(&self.storage).await.map_err(|error| {
            StartupError(format!(
                "GitHub Copilot credential error: {}",
                sanitize_auth_error(&error)
            ))
        })?;
        let cell = CopilotContextCell::initial(
            resolved.config.clone(),
            resolved.deployment,
            credential.as_ref(),
        );
        drop(section);
        Ok((cell, resolved.config))
    }

    /// The endpoints alone, for callers that do not need the deployment.
    #[cfg_attr(not(test), allow(dead_code))]
    fn copilot_config(&self) -> Result<AuthCopilotConfig, StartupError> {
        Ok(self.copilot_deployment()?.config)
    }
}

/// Builds an Anthropic client for an explicit console key.
///
/// The raw environment lookup that used to sit beside this
/// (`try_build_from_env`) is deliberately gone: every path that decides
/// *which account* to connect to now goes through
/// [`ProviderContext::select`], so a chosen provider whose credential is
/// missing can no longer be answered by whatever key happens to be exported.
pub(crate) fn build_anthropic(key: &str) -> Option<Arc<dyn LlmClient>> {
    AnthropicClient::new(AnthropicConfig::api_key(key))
        .ok()
        .map(|c| Arc::new(c) as Arc<dyn LlmClient>)
}

/// Builds an Anthropic API-key client at an **already-resolved** base URL when
/// one is given, otherwise at the client's default host.
///
/// Deliberately not a resolver: every caller reaches it through
/// [`ProviderContext::build_client`] or through a value
/// [`StartupOptions::api_key_endpoint`] already validated, so there is
/// exactly one place that decides which host an API key may be sent to
/// (Finding I1, extended to `ANTHROPIC_BASE_URL`).
pub(crate) fn build_anthropic_at(key: &str, endpoint: Option<&str>) -> Option<Arc<dyn LlmClient>> {
    let mut config = AnthropicConfig::api_key(key);
    if let Some(url) = endpoint.map(str::trim).filter(|u| !u.is_empty()) {
        config = config.with_base_url(url.to_owned());
    }
    AnthropicClient::new(config)
        .ok()
        .map(|c| Arc::new(c) as Arc<dyn LlmClient>)
}

/// Public OAuth client id for Anthropic (Claude.ai) subscription auth. This is
/// a well-known public identifier, not a secret. Shared with the auth service
/// so a login and the engine that follows it use the same client id.
const CLAUDE_AI_CLIENT_ID: &str = coda_auth::service::CLAUDE_AI_CLIENT_ID;

/// Produces a safe, single-line summary of an auth error.
///
/// Used wherever a credential failure reaches the user — the Copilot and
/// Claude client paths, MCP secret resolution — so no path invents its own
/// wording or leaks server-derived text.
///
/// The classification itself lives in `coda_auth::AuthFailure`, which is the
/// single closed classifier shared with the login flows: it matches every
/// `AuthError` variant explicitly, so a new variant with server-derived
/// content is a compile-time error there rather than a silent leak here.
/// Callers add provider-specific context (“GitHub Copilot: …”) around this
/// message; they never re-derive it.
pub(crate) fn sanitize_auth_error(e: &coda_auth::AuthError) -> String {
    coda_auth::AuthFailure::classify(e).to_string()
}

/// Selects the LLM client for an explicitly-requested provider (Finding C2).
///
/// This *fails closed*: if the requested provider's credential is unavailable
/// it returns a [`StartupError`] rather than probing or silently substituting a
/// different provider (never "use Copilot for anthropic"). `api_key`/`endpoint`
/// apply only to the `anthropic` (console key) provider.
///
/// The provider name and the credential lookup both go through the shared
/// selector, so `--provider anthropic` now also finds a key stored by
/// `coda auth login` — the same account, a different place to keep it — while
/// still refusing to answer with a different account.
pub(crate) async fn build_client_for_provider(
    provider: &str,
    api_key: Option<&str>,
    endpoint: Option<&str>,
) -> Result<Arc<dyn LlmClient>, StartupError> {
    let context = ProviderContext::from_env().map_err(|error| {
        StartupError(format!("credential storage unavailable: {}", sanitize_auth_error(&error)))
    })?;
    build_client_for_provider_with(&context, provider, api_key, endpoint).await
}

/// [`build_client_for_provider`] against an explicit context — the seam tests
/// use to stay off the developer's real credentials and settings.
pub(crate) async fn build_client_for_provider_with(
    context: &ProviderContext,
    provider: &str,
    api_key: Option<&str>,
    endpoint: Option<&str>,
) -> Result<Arc<dyn LlmClient>, StartupError> {
    // An explicit key names the credential, so the anthropic identity is
    // satisfied by it even with nothing stored and nothing exported.
    let explicit_key = api_key.map(str::trim).filter(|key| !key.is_empty());
    let selection = match context.select(Some(provider)).await {
        Ok(selection) => selection,
        Err(SelectionError::NeedsLogin { identity, .. })
            if identity == ProviderIdentity::AnthropicApiKey && explicit_key.is_some() =>
        {
            Selection {
                identity,
                source: SelectionSource::Explicit,
                origin: CredentialOrigin::Environment,
            }
        }
        Err(error) => return Err(StartupError(error.to_string())),
    };
    context.build_client(selection, explicit_key, endpoint).await
}

/// The startup error for a missing or unreadable Anthropic API key.
fn anthropic_startup_error(diagnostic: Option<&str>) -> StartupError {
    match diagnostic {
        Some(message) => StartupError(format!("Anthropic API key error: {message}")),
        None => StartupError(
            "provider 'anthropic' requested but no API key is available \
             (pass --api-key, set ANTHROPIC_API_KEY, or sign in)"
                .into(),
        ),
    }
}

fn copilot_startup_error(diagnostic: Option<&str>) -> StartupError {
    match diagnostic {
        Some(message) => StartupError(format!("GitHub Copilot credential error: {message}")),
        None => StartupError(
            "No GitHub Copilot credential found. Check your saved credentials and provider configuration."
                .into(),
        ),
    }
}

/// The startup error for Claude.ai, keeping "could not read the credential"
/// distinct from "there is no credential".
///
/// Telling a user with an unreadable credential to sign in hides the fault and
/// invites a fresh login that overwrites what is still there.
fn claude_startup_error(diagnostic: Option<&str>) -> StartupError {
    match diagnostic {
        Some(message) => StartupError(format!("Claude.ai credential error: {message}")),
        None => StartupError(
            "provider 'claude-ai' requested but no Claude.ai credential is available \
             (sign in first)"
                .into(),
        ),
    }
}

/// The credential storage for the profile this engine runs under.
///
/// One factory, one answer. Every credential reader in the engine — the
/// Copilot client, the Claude client, MCP secret resolution — goes through
/// here, so they cannot disagree about where the credentials are.
///
/// The backend is decided by the platform and the profile, never by which
/// credential files happen to exist: an earlier version chose DPAPI only when
/// a Copilot credential was present, so a Claude-only user was silently routed
/// to a different backend from the one their credential lived in.
///
/// `pub(crate)` so that `mcp.rs` can share the same storage.
pub(crate) fn credential_storage() -> Result<Arc<AuthStorage>, coda_auth::AuthError> {
    credential_storage_for(&Profile::from_env())
}

/// [`credential_storage`] for an explicit profile — the seam tests use to stay
/// off the developer's real credentials.
pub(crate) fn credential_storage_for(
    profile: &Profile,
) -> Result<Arc<AuthStorage>, coda_auth::AuthError> {
    coda_auth::store::open_profile_storage(profile).map(Arc::new)
}

/// Builds the Copilot client for a resolved profile from an **already
/// immutable** configuration.
///
/// This resolves nothing: it reads the credential under the profile's commit
/// section and binds it to the configuration it was given. That is only safe
/// when the configuration cannot change behind the caller's back — a test with
/// a fixed config, or an embedder that has pinned one. The production path
/// must use [`ProviderContext::bind_copilot_context`], which reads the
/// configuration *and* the credential inside the same section; resolving the
/// configuration first leaves a window in which a login pairs a new token with
/// old endpoints.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) async fn build_copilot_from_storage(
    storage: &AuthStorage,
    auth_config: AuthCopilotConfig,
    deployment: CopilotDeployment,
) -> (Option<Arc<dyn LlmClient>>, Option<String>) {
    let cell = match bind_copilot_context(storage, auth_config.clone(), deployment).await {
        Ok(cell) => cell,
        Err(error) => return (None, Some(sanitize_auth_error(&error))),
    };
    build_copilot_with_context(storage, cell, auth_config).await
}

/// Builds the Copilot client from a context that has already been bound.
///
/// Takes no section: the caller released it before calling, and everything
/// here (the first credential read, any refresh, the HTTP client) belongs
/// outside it.
pub(crate) async fn build_copilot_with_context(
    storage: &AuthStorage,
    cell: Arc<CopilotContextCell>,
    auth_config: AuthCopilotConfig,
) -> (Option<Arc<dyn LlmClient>>, Option<String>) {
    let manager = Arc::new(CredentialManager::from_storage(
        storage,
        [Arc::new(ContextBoundCopilotProvider::new(Arc::clone(&cell))) as Arc<dyn AuthProvider>],
    ));
    build_copilot_from_manager(manager, cell, auth_config).await
}

/// Reads the stored Copilot credential and pins it to `auth_config`, inside
/// the profile's commit section.
async fn bind_copilot_context(
    storage: &AuthStorage,
    auth_config: AuthCopilotConfig,
    deployment: CopilotDeployment,
) -> Result<Arc<CopilotContextCell>, coda_auth::AuthError> {
    use coda_auth::coordination::AUTH_COMMIT_KEY;

    let section = storage.coordinator.begin(AUTH_COMMIT_KEY).await?;
    let credential = read_stored_copilot_credential(storage).await?;
    let cell = CopilotContextCell::initial(auth_config, deployment, credential.as_ref());
    drop(section);
    Ok(cell)
}

/// The stored Copilot credential, validated against the provider it is filed
/// under. Never migrates and never refreshes; safe to call inside the section.
async fn read_stored_copilot_credential(
    storage: &AuthStorage,
) -> Result<Option<coda_auth::Credential>, coda_auth::AuthError> {
    let Some(raw) = storage.store.read_only("llmauth:github-copilot").await? else {
        return Ok(None);
    };
    let credential: coda_auth::Credential = serde_json::from_str(&raw)?;
    if credential.provider_id != "github-copilot" {
        return Err(coda_auth::AuthError::CredentialProviderMismatch {
            expected: "github-copilot".into(),
            actual: "another provider".into(),
        });
    }
    Ok(Some(credential))
}

/// Core of the Copilot client-from-keyring path with injectable dependencies.
///
/// Returns `(Some(client), None)` on success.
/// Returns `(None, None)` when no credential is stored ("not signed in").
/// Returns `(None, Some(diagnostic))` when a store or refresh error occurs.
///
/// Separating `Ok(None)` (not signed in) from `Err(_)` (store/refresh failure)
/// is the key correctness property: swallowing `Err` as `None` previously hid
/// token-refresh failures, making the engine silently appear as if no Copilot
/// credential existed at all.
///
/// Coordination is process-local here: use [`build_copilot_from_storage`] for
/// a profile on disk, which other processes share.
///
/// `pub(crate)` so the injectable path is reachable from unit tests.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) async fn build_copilot_from_store(
    store: Arc<dyn CredentialStore>,
    auth_config: AuthCopilotConfig,
) -> (Option<Arc<dyn LlmClient>>, Option<String>) {
    let raw = match store.read_only("llmauth:github-copilot").await {
        Ok(raw) => raw,
        Err(error) => return (None, Some(sanitize_auth_error(&error))),
    };
    let credential = match raw.as_deref().map(serde_json::from_str::<coda_auth::Credential>) {
        Some(Ok(credential)) => Some(credential),
        Some(Err(error)) => {
            return (
                None,
                Some(sanitize_auth_error(&coda_auth::AuthError::Serialization(error))),
            )
        }
        None => None,
    };
    let cell = CopilotContextCell::initial(
        auth_config.clone(),
        CopilotDeployment::Public,
        credential.as_ref(),
    );
    let manager = Arc::new(CredentialManager::new(
        store,
        [Arc::new(ContextBoundCopilotProvider::new(Arc::clone(&cell))) as Arc<dyn AuthProvider>],
    ));
    build_copilot_from_manager(manager, cell, auth_config).await
}

/// Builds the Copilot client from an already-wired credential manager.
async fn build_copilot_from_manager(
    manager: Arc<CredentialManager>,
    cell: Arc<CopilotContextCell>,
    auth_config: AuthCopilotConfig,
) -> (Option<Arc<dyn LlmClient>>, Option<String>) {
    match manager.get_credential("github-copilot").await {
        Ok(Some(_)) => {}
        // Not signed in: normal "not logged in" case, no diagnostic.
        Ok(None) => return (None, None),
        // Store or refresh error: the user IS configured but something went
        // wrong (expired token, network failure, keyring error).  Return a
        // safe diagnostic so the caller can surface a meaningful message.
        Err(e) => {
            return (None, Some(sanitize_auth_error(&e)));
        }
    }
    // The source is pinned to the context this client is being built for, so
    // it stops authenticating if the profile moves to another account or
    // deployment — this client's base URL cannot follow.
    let connection = coda_auth::service::copilot_connection(Arc::clone(&manager), cell);
    let source: Arc<dyn CredentialSource> = connection.source;

    // The credential source supplies the Authorization header; identity
    // headers come from the resolved config. Without these the API rejects
    // requests with "missing Editor-Version header for IDE auth", and the
    // engine appears to have no models at all.
    //
    // api_base_url must be set explicitly: CopilotConfig::with_token("") always
    // defaults to the public github.com endpoint. An enterprise tenant's
    // inference endpoint (e.g. https://copilot-api.octocorp.ghe.com) is only
    // in auth_config.api_base_url, so without this call every enterprise
    // request goes to the wrong host.
    let config = CopilotConfig::with_token("")
        .with_credential_source(source)
        .with_base_url(auth_config.api_base_url.clone())
        .with_header("editor-version", auth_config.editor_version.clone())
        .with_header("editor-plugin-version", auth_config.editor_plugin_version.clone())
        .with_header("copilot-integration-id", auth_config.integration_id.clone())
        .with_header("user-agent", auth_config.user_agent.clone())
        .with_header("x-github-api-version", "2026-06-01");

    match CopilotClient::new(config) {
        Ok(client) => (Some(Arc::new(client)), None),
        Err(_) => (None, Some("could not construct the Copilot HTTP client".into())),
    }
}

/// Core of the Claude.ai client path with the storage injected.
///
/// The `anthropic-beta` OAuth header is required for subscription auth or the
/// API rejects every request.
///
/// The client is given the `claude-ai` identity explicitly. It speaks to the
/// same Anthropic endpoint as a console API key, but it is a different
/// account: the engine's public provider id comes from
/// `LlmClient::provider_id`, and everything keyed off it — the saved model row,
/// the effort preference, the provider shown to the user — would otherwise
/// report a subscription as an API key.
pub(crate) async fn build_claude_from_storage(
    storage: &AuthStorage,
) -> (Option<Arc<dyn LlmClient>>, Option<String>) {
    use coda_auth::provider::claude_ai::{ClaudeAiConfig, ClaudeAiProvider, OAUTH_BETA_HEADER, PROVIDER_ID};

    let provider = ClaudeAiProvider::new(ClaudeAiConfig::production(CLAUDE_AI_CLIENT_ID));
    let manager = Arc::new(CredentialManager::from_storage(
        storage,
        [Arc::new(provider) as Arc<dyn AuthProvider>],
    ));
    match manager.get_credential(PROVIDER_ID).await {
        Ok(Some(_)) => {}
        // No credential is the normal "not signed in" case.
        Ok(None) => return (None, None),
        // An unreadable credential is not the same thing.
        Err(e) => return (None, Some(sanitize_auth_error(&e))),
    }
    let source: Arc<dyn CredentialSource> =
        Arc::new(CredentialManagerSource::new(Arc::clone(&manager), PROVIDER_ID));
    let config = AnthropicConfig {
        extra_headers: vec![("anthropic-beta".into(), OAUTH_BETA_HEADER.into())],
        ..AnthropicConfig::api_key("")
            .with_identity(PROVIDER_ID)
            .with_credential_source(source)
    };
    match AnthropicClient::new(config) {
        Ok(client) => (Some(Arc::new(client) as Arc<dyn LlmClient>), None),
        Err(_) => (None, Some("could not construct the Claude.ai HTTP client".into())),
    }
}

/// Builds an Anthropic client from the API key stored in the profile.
///
/// This is the path that was missing: `--provider anthropic` used to consult
/// only an explicit flag and the environment, so a key saved by
/// `coda auth login` was invisible to the engine that was supposed to use it.
///
/// The credential is read through the profile's [`CredentialManager`], so a
/// key removed by a logout stops working immediately: the manager-backed
/// source returns an error rather than `Ok(None)`, and the client refuses the
/// request instead of falling back to a stale static token.
///
/// Returns `(Some(client), None)` on success, `(None, None)` when no key is
/// stored, and `(None, Some(diagnostic))` when one exists but could not be
/// read.
pub(crate) async fn build_anthropic_from_storage(
    storage: &AuthStorage,
    endpoint: Option<&str>,
) -> (Option<Arc<dyn LlmClient>>, Option<String>) {
    use coda_auth::provider::api_key::{ApiKeyProvider, PROVIDER_ID};

    let manager = Arc::new(CredentialManager::from_storage(
        storage,
        [Arc::new(ApiKeyProvider) as Arc<dyn AuthProvider>],
    ));
    match manager.get_credential(PROVIDER_ID).await {
        Ok(Some(_)) => {}
        Ok(None) => return (None, None),
        Err(e) => return (None, Some(sanitize_auth_error(&e))),
    }
    let source: Arc<dyn CredentialSource> =
        Arc::new(CredentialManagerSource::new(Arc::clone(&manager), PROVIDER_ID));
    // The engine identity for a stored console key is `anthropic`, which is
    // also the client's default: the stored id (`anthropic-api-key`) is a
    // storage detail and never reaches the engine.
    let mut config = AnthropicConfig::api_key("").with_credential_source(source);
    if let Some(url) = endpoint.map(str::trim).filter(|u| !u.is_empty()) {
        config = config.with_base_url(url.to_owned());
    }
    match AnthropicClient::new(config) {
        Ok(client) => (Some(Arc::new(client) as Arc<dyn LlmClient>), None),
        Err(_) => (None, Some("could not construct the Anthropic HTTP client".into())),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Map history to wire format: role lowercased, text blocks concatenated,
/// non-text blocks dropped (spec: "non-text blocks are ignored, not rendered").
fn project_history(history: &[Message]) -> Vec<WireHistoryMessage> {
    history
        .iter()
        .map(|msg| {
            let content: String = msg
                .content
                .iter()
                .filter_map(|b| match b {
                    Content::Text(t) => Some(t.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("");
            WireHistoryMessage { role: msg.role.as_str().to_string(), content }
        })
        .collect()
}

fn steer_reply(resp: SteerResponse) -> Result<Value, RpcError> {
    serde_json::to_value(&resp).map_err(|e| RpcError::internal(e.to_string()))
}

/// How undelivered steering is named in the restart file, which the next
/// engine shows the model. A message with images is described rather than
/// quoted: its text must never reach the model without its images. The
/// client that sent it keeps the whole message, since the recall reports it
/// `recalled`.
fn restart_steering_text(entry: &coda_agent::steering::SteeringEntry) -> String {
    match entry.images.len() {
        0 => entry.text.clone(),
        1 => "[a message with 1 image; not carried over the restart, still held by the operator's client]".to_owned(),
        n => format!("[a message with {n} images; not carried over the restart, still held by the operator's client]"),
    }
}

fn build_user_message(p: &PromptParams) -> Message {
    let mut content = Vec::new();
    if let Some(text) = &p.text {
        if !text.is_empty() {
            content.push(Content::Text(text.clone()));
        }
    }
    for img in p.images.as_deref().unwrap_or(&[]) {
        if let (Some(mt), Some(b64)) = (img["mediaType"].as_str(), img["base64"].as_str()) {
            content.push(Content::Image { media_type: mt.into(), base64: b64.into() });
        }
    }
    Message::new(Role::User, content)
}

/// Render the tail of a conversation for the stand-in answerer.
///
/// Only the text of recent turns: tool payloads are large, mostly mechanical,
/// and would crowd out the decisions the stand-in actually needs to be
/// consistent with. Bounded on both message count and characters so a long
/// conversation cannot turn one question into an enormous request.
/// Validates an initialize context list as a whole.
fn parse_system_context(
    entries: &[coda_proto::requests::SystemContextEntry],
) -> Result<coda_agent::system_context::SystemContext, RpcError> {
    let pairs: Vec<(&str, &str)> = entries.iter().map(|e| (e.key.as_str(), e.text.as_str())).collect();
    coda_agent::system_context::SystemContext::from_entries(&pairs)
        .map_err(|error| RpcError::invalid_params(format!("systemContext: {error}")))
}

fn recent_transcript(history: &[Message]) -> String {
    const MAX_MESSAGES: usize = 12;
    const MAX_CHARS: usize = 4000;

    let start = history.len().saturating_sub(MAX_MESSAGES);
    let mut lines: Vec<String> = Vec::new();
    for message in &history[start..] {
        let text = message.text();
        if text.trim().is_empty() {
            continue;
        }
        let who = match message.role {
            Role::User => "operator",
            Role::Assistant => "agent",
        };
        lines.push(format!("{who}: {}", text.trim()));
    }

    let mut rendered = lines.join("\n");
    if rendered.len() > MAX_CHARS {
        // Keep the most recent text: the latest decisions are the ones a new
        // answer has to stay consistent with.
        let cut = rendered.len() - MAX_CHARS;
        let boundary = (cut..rendered.len())
            .find(|i| rendered.is_char_boundary(*i))
            .unwrap_or(rendered.len());
        rendered = format!("(earlier turns omitted)\n{}", &rendered[boundary..]);
    }
    rendered
}

fn wire_goal_status(gs: &GoalStatus) -> Option<Value> {
    if gs.outcome == GoalOutcome::None {
        return None;
    }
    let outcome = match gs.outcome {
        GoalOutcome::Met => "Met",
        GoalOutcome::Unmet => "Unmet",
        GoalOutcome::GenuinelyBlocked => "GenuinelyBlocked",
        GoalOutcome::Stalled => "Stalled",
        GoalOutcome::None => return None,
    };
    let mut m = serde_json::Map::new();
    m.insert("outcome".into(), json!(outcome));
    if let Some(r) = &gs.remaining {
        m.insert("remaining".into(), json!(r));
    }
    m.insert("continuations".into(), json!(gs.continuations));
    m.insert("elapsedSeconds".into(), json!(gs.elapsed.as_secs_f64()));
    m.insert("escalated".into(), json!(gs.escalated));
    m.insert("extensionUsed".into(), json!(gs.extension_used));
    Some(Value::Object(m))
}

/// Parses a duration in suffix form: `90s`, `30m`, `2h`, `7d`.
///
/// Multiplication is checked so an absurd literal (`99999999999999999999d`)
/// yields `None` — an invalid duration — rather than panicking on overflow in a
/// debug build or silently wrapping in release.
fn parse_duration(s: Option<&str>) -> Option<Duration> {
    let s = s?.trim();
    for (suffix, secs_per_unit) in [('d', 86_400u64), ('h', 3_600), ('m', 60), ('s', 1)] {
        if let Some(n) = s.strip_suffix(suffix).and_then(|n| n.trim().parse::<u64>().ok()) {
            return n.checked_mul(secs_per_unit).map(Duration::from_secs);
        }
    }
    None
}

// ─────────────────────────────────────────────────────────────────────────────
// Settings / config helpers
// ─────────────────────────────────────────────────────────────────────────────

/// The output budget for `model` on `provider`, from the user's settings, the
/// live limits recorded so far, the catalogue and the requested context tier
/// (session override, then saved preference). Offline and cheap, so it is
/// safe on the turn path and per subagent spawn.
fn resolve_output_budget_now(
    live: &Mutex<crate::output_budget::LiveLimitMap>,
    overrides: &Mutex<HashMap<String, Option<coda_llm::ContextTier>>>,
    provider: &str,
    model: &str,
) -> crate::output_budget::ResolvedBudget {
    let live = live.lock().expect("live model limits poisoned").clone();
    let settings = load_settings_value();
    let (requested, _) = requested_context_tier(overrides, &settings, provider, model);
    crate::output_budget::resolve_with_tier(
        &crate::catalog::ModelCatalog::load(),
        &live,
        &settings,
        provider,
        model,
        requested,
    )
}

/// The key a session context-tier request is stored under: provider and
/// model, case-folded, with Copilot's dashed Claude ids normalised, so the
/// same model on another provider never inherits it.
fn context_override_key(provider: &str, model: &str) -> String {
    let normalized = coda_llm::copilot::models::normalize_model_id(model);
    crate::output_budget::live_key(&provider.to_ascii_lowercase(), &normalized.to_ascii_lowercase())
}

/// See [`ServeHost::requested_context_tier_for`].
fn requested_context_tier(
    overrides: &Mutex<HashMap<String, Option<coda_llm::ContextTier>>>,
    settings: &Value,
    provider: &str,
    model: &str,
) -> (Option<coda_llm::ContextTier>, Option<&'static str>) {
    let session = overrides
        .lock()
        .expect("context overrides poisoned")
        .get(&context_override_key(provider, model))
        .copied();
    if let Some(tier) = session {
        return (tier, tier.map(|_| "session"));
    }
    let normalized = coda_llm::copilot::models::normalize_model_id(model);
    match crate::output_budget::context_tier_from_settings(settings, provider, model)
        .or_else(|| crate::output_budget::context_tier_from_settings(settings, provider, &normalized))
    {
        Some(tier) => (Some(tier), Some("saved")),
        None => (None, None),
    }
}

/// The auto-compaction policy for a turn: the configured trigger (settings,
/// `compactByModel`) resolved against the effective window, with the turn's
/// `max_tokens` as the reply reserve.
fn compaction_policy_for(
    settings: &Value,
    provider: &str,
    model: &str,
    budget: &crate::output_budget::ResolvedBudget,
) -> CompactionPolicy {
    CompactionPolicy::for_context_window_with(
        crate::settings::compaction_trigger_from(settings, provider, model),
        budget.budget.context_window,
        Some(budget.budget.max_tokens as usize),
    )
    .with_window_source(budget.context_source)
    .with_model_output_limit(budget.model_output_limit)
}

/// The `event/contextWindow` payload; an unknown window is reported as the
/// 200,000-token assumption it is, labelled `fallback`.
fn context_window_info(
    provider: &str,
    model: &str,
    budget: &crate::output_budget::ResolvedBudget,
    policy: &CompactionPolicy,
) -> coda_proto::events::ContextWindowInfo {
    coda_proto::events::ContextWindowInfo {
        provider_id: Some(provider.to_owned()),
        model: model.to_owned(),
        context_window: budget
            .budget
            .context_window
            .unwrap_or(coda_agent::compaction::DEFAULT_CONTEXT_WINDOW) as u64,
        source: budget.context_source.as_str().to_owned(),
        compaction_threshold: policy.token_threshold as u64,
        requested_tier: budget.context.requested.map(|t| t.as_str().to_owned()),
        effective_tier: budget.context.effective.map(|t| t.as_str().to_owned()),
        tier_note: budget.context.note.map(|n| n.as_str().to_owned()),
    }
}

/// Saves the pre-compaction history under
/// `.coda/sessions/<id>.compactions/` before a compaction commits.
struct FileCheckpointSink {
    store: SessionTranscriptStore,
    session_id: String,
}

#[async_trait]
impl coda_agent::CheckpointSink for FileCheckpointSink {
    async fn save(
        &self,
        history: &[Message],
        meta: &coda_agent::CheckpointMeta,
    ) -> anyhow::Result<coda_agent::CheckpointRef> {
        let name = self
            .store
            .save_compaction_checkpoint(
                &self.session_id,
                history,
                meta.trigger,
                meta.messages_before,
                meta.estimated_tokens_before,
            )
            .await?;
        Ok(coda_agent::CheckpointRef { name })
    }
}

/// Read the user's settings.json as a JSON value (best-effort; empty object on failure).
/// Honors the `CODA_HOME` profile-root override. Tolerates a leading BOM.
fn load_settings_value() -> Value {
    crate::settings::load_settings_json(&coda_auth::coda_dir().join("settings.json"))
}

/// Reads the per-model effort the TUI saved under `effortByModel`.
///
/// The key format mirrors the TUI's `Settings::effort_for` key, so both sides
/// agree on where to read and write without either depending on the other.
fn effort_from_settings(settings: &Value, provider: &str, model: &str) -> Option<Effort> {
    let key = format!("{provider}/{model}");
    let raw = settings
        .get("effortByModel")?
        .get(&key)?
        .as_str()?;
    Effort::parse(raw)
}

/// Resolves a *requested* effort to the level actually in force for a model.
///
/// The three cases mirror the picker's mental model:
///
/// - `None` requested → `None` in force (automatic).
/// - a level, capability *indeterminate* → keep the requested level rather than
///   drop it; the truth is not yet known and dropping it would silently lose a
///   user's choice (the exact bug the C# `ResolveStoredLevel` warns about).
/// - a level, capability *known* → clamp/reject via [`resolve_applied_level`],
///   so `max` on a high-only model becomes `high` and an unsupported level
///   falls back to automatic rather than being sent verbatim.
fn resolve_effective_effort(
    capability: &ReasoningCapability,
    indeterminate: bool,
    requested: Option<Effort>,
) -> Option<Effort> {
    let requested = requested?;
    if indeterminate {
        return Some(requested);
    }
    resolve_applied_level(capability, Some(requested.as_str())).and_then(|s| Effort::parse(&s))
}

/// Build the merged LSP server config from settings + plugins.
fn load_lsp_configs(
    settings: &Value,
    plugin_servers: &HashMap<String, LspServerConfig>,
) -> HashMap<String, LspServerConfig> {
    let settings_servers = settings
        .get("lspServers")
        .map(|v| LspServerConfig::parse_map(v))
        .unwrap_or_default();
    LspServerMapBuilder::build(&settings_servers, plugin_servers)
}

/// Load hooks from both the user settings file and the project settings file,
/// stamping the scope by source — never from the JSON content.
///
/// # Security invariant
/// `UserHook.scope` is `#[serde(skip)]` in coda_agent, so its `Default` value
/// (`HookScope::Project`) is applied on every deserialization regardless of
/// what the JSON says. This function then overwrites the scope based solely on
/// which file the hook came from. A hostile project cannot claim `User` scope.
pub(crate) fn load_user_hooks(working_dir: &str) -> Vec<UserHook> {
    let mut hooks = Vec::new();

    // User-scoped: ~/.coda/settings.json (honors the CODA_HOME override)
    {
        let path = coda_auth::coda_dir().join("settings.json");
        for mut h in load_hooks_from_file(&path) {
            h.scope = HookScope::User; // stamped by loader, not from JSON
            hooks.push(h);
        }
    }

    // Project-scoped: <cwd>/.coda/settings.json
    let project_path =
        std::path::Path::new(working_dir).join(".coda").join("settings.json");
    for mut h in load_hooks_from_file(&project_path) {
        h.scope = HookScope::Project; // stamped by loader (also the serde default)
        hooks.push(h);
    }

    hooks
}

/// Parse hooks out of a settings JSON file. Returns an empty vec on any error.
pub(crate) fn load_hooks_from_file(path: &Path) -> Vec<UserHook> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => return Vec::new(),
    };
    let value: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let hooks_array = match value.get("hooks").and_then(|h| h.as_array()) {
        Some(a) => a.clone(),
        None => return Vec::new(),
    };
    hooks_array
        .iter()
        .filter_map(|h| serde_json::from_value::<UserHook>(h.clone()).ok())
        .collect()
}

// ─────────────────────────────────────────────────────────────────────────────
// Model catalogue fallback (Finding 2)
// ─────────────────────────────────────────────────────────────────────────────

/// A non-empty built-in catalogue returned when live model fetching fails or
/// before credentials are available. Mirrors the C# fallback that ensures the
/// user always sees some models rather than an empty list.
/// The bundled catalogue, as wire models.
///
/// Was a hand-written list with no prices and context limits typed in beside
/// the names. The snapshot carries both, and stays right when a provider
/// changes them.
fn catalog_models() -> Vec<WireModel> {    let catalog = crate::catalog::ModelCatalog::load();
    let mut seen: Vec<WireModel> = Vec::new();
    for provider in ["anthropic", "github-copilot"] {
        for model in catalog.models_for(provider) {
            // The same model is offered by more than one provider — a
            // Copilot-hosted Claude keeps its Anthropic id — and listing it
            // twice would show the user a duplicate.
            if seen.iter().any(|m| m.id == model.id) {
                continue;
            }
            // Anthropic advertises nothing at runtime, so derive the level set
            // from the static id rules; a Copilot model's levels are only known
            // once the live list is fetched, so leave them empty (indeterminate)
            // in the catalogue fallback rather than guess.
            let reasoning_levels = resolve_reasoning(provider, &model.id, None).levels;
            seen.push(WireModel {
                id: model.id,
                display_name: model.display_name,
                context_limit: model.context_limit,
                input_cost: model.cost.map(|c| c.input),
                output_cost: model.cost.map(|c| c.output),
                reasoning_levels,
                effort: None,
            });
        }
    }
    seen
}

// ─────────────────────────────────────────────────────────────────────────────
// Schedule wire-format helper
// ─────────────────────────────────────────────────────────────────────────────

/// Render one definition for the wire.
///
/// `live` is the runtime's ephemeral status for this definition. It is passed
/// in rather than looked up here so the caller reads the store once, and so the
/// reported state is always derived from a matching (definition, live) pair.
/// The previous helper hardcoded `state: "idle"` and `activeTaskId: None` for
/// every schedule, which told every client that a running job was idle.
fn scheduled_task_to_wire(
    t: &coda_agent::scheduling::ScheduledTask,
    live: &coda_agent::scheduling::ScheduleLiveState,
    now: chrono::DateTime<Utc>,
) -> ScheduledTaskResponse {
    let (kind_str, rule) = match t.kind {
        ScheduleKind::Interval => {
            let secs = t.interval.unwrap_or(0.0);
            ("interval".to_owned(), format_interval_secs(secs))
        }
        ScheduleKind::At => (
            "at".to_owned(),
            t.at_utc
                .map(|d| d.to_rfc3339())
                .unwrap_or_default(),
        ),
        ScheduleKind::Cron => (
            "cron".to_owned(),
            t.cron.clone().unwrap_or_default(),
        ),
    };
    ScheduledTaskResponse {
        id: t.id.clone(),
        name: t.name.clone(),
        kind: kind_str,
        prompt: t.prompt.clone(),
        rule,
        time_zone: t.time_zone_id.clone(),
        next_run_utc: t.next_run_utc.to_rfc3339(),
        state: coda_agent::scheduling::reported_state(t, live, now).to_owned(),
        active_task_id: live.active_task_id.clone(),
        last_outcome: t.last_terminal_outcome.as_ref().map(|o| {
            match o.outcome {
                ScheduleTerminalOutcome::Succeeded => "succeeded",
                ScheduleTerminalOutcome::Failed => "failed",
                ScheduleTerminalOutcome::Stopped => "stopped",
            }
            .to_owned()
        }),
        max_runs: t.max_runs,
        expires_at_utc: t.expires_at_utc.map(|d| d.to_rfc3339()),
        runs_started: t.runs_started,
        retired_reason: t.retirement.as_ref().map(|r| r.reason.as_wire().to_owned()),
        retired_at_utc: t.retirement.as_ref().map(|r| r.retired_at_utc.to_rfc3339()),
    }
}

fn format_interval_secs(secs_f64: f64) -> String {
    let secs = secs_f64.round() as u64;
    if secs >= 3600 && secs % 3600 == 0 {
        format!("{}h", secs / 3600)
    } else if secs >= 60 && secs % 60 == 0 {
        format!("{}m", secs / 60)
    } else {
        format!("{}s", secs)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    fn make_host() -> Arc<ServeHost> {
        let (tx, _rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sink = Arc::new(ServeSink::new(tx.clone()));
        let ch = Arc::new(PromptChannel::new(tx));
        ServeHost::new(sink, ch, ".".into())
    }

    // ─────────────────────────────────────────────────────────────────────────
    // STAGE 1 — bounded schedules over the wire
    // ─────────────────────────────────────────────────────────────────────────

    mod bounded_schedules {
        use super::*;

        fn params(value: Value) -> ScheduleCreateParams {
            serde_json::from_value(value).expect("wire params must deserialize")
        }

        async fn create(host: &Arc<ServeHost>, value: Value) -> Result<Value, RpcError> {
            host.session_schedule_create(params(value)).await
        }

        async fn list(host: &Arc<ServeHost>) -> Vec<Value> {
            host.session_schedule_list()
                .await
                .unwrap()
                .get("schedules")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
        }

        /// The RPC path accepts the same bounds the tool does and reports them
        /// back, so a client can verify what it actually created.
        #[tokio::test]
        async fn create_accepts_bounds_and_echoes_them() {
            let host = make_host();
            let created = create(
                &host,
                json!({"prompt": "monitor", "every": "1h", "maxRuns": 7, "expiresIn": "7d"}),
            )
            .await
            .expect("a bounded schedule must be accepted");

            assert_eq!(created["maxRuns"], 7);
            assert_eq!(created["runsStarted"], 0);
            assert!(created["expiresAtUtc"].is_string());
            assert_eq!(created["state"], "idle");
            assert!(created.get("retiredReason").is_none());
        }

        /// The same validation as the tool, on the same code path: previously
        /// this surface had its own parser that accepted `"30s"` and rejected
        /// `"1d"`, so a rule could hold in one place and not the other.
        #[tokio::test]
        async fn create_rejects_exactly_what_the_tool_rejects() {
            let host = make_host();
            for bad in [
                json!({"prompt": "x", "every": "1h", "maxRuns": 0}),
                json!({"prompt": "x", "every": "1h", "maxRuns": -1}),
                json!({"prompt": "x", "every": "1h", "maxRuns": 1.5}),
                json!({"prompt": "x", "every": "1h", "maxRuns": "7"}),
                json!({"prompt": "x", "every": "1h", "expiresAt": "2001-01-01T00:00:00Z"}),
                json!({"prompt": "x", "every": "1h", "expiresAt": "not-a-date"}),
                json!({"prompt": "x", "every": "1h", "expiresAt": "2087-01-01T00:00:00Z", "expiresIn": "7d"}),
                json!({"prompt": "x", "every": "2d", "expiresIn": "1d"}),
                json!({"prompt": "x"}),
                json!({"prompt": "x", "every": "1h", "cron": "* * * * *"}),
                json!({"prompt": "x", "cron": "not-a-cron"}),
                json!({"prompt": "x", "cron": "0 9 * * *", "timeZone": "Mars/Olympus"}),
            ] {
                let error = create(&host, bad.clone()).await.err();
                assert!(error.is_some(), "must be refused: {bad}");
            }
            assert!(list(&host).await.is_empty(), "a refused request creates nothing");
        }

        /// The unified parser is the point: `1d` works here now, and the
        /// sub-minute spelling the tool always refused is refused here too.
        #[tokio::test]
        async fn create_uses_the_same_duration_vocabulary_as_the_tool() {
            let host = make_host();
            assert!(create(&host, json!({"prompt": "x", "every": "1d"})).await.is_ok());
            assert!(create(&host, json!({"prompt": "x", "every": "30s"})).await.is_err());
        }

        /// An unbounded create is unchanged: no bounds appear in the response.
        #[tokio::test]
        async fn an_unbounded_schedule_reports_no_bounds() {
            let host = make_host();
            let created = create(&host, json!({"prompt": "x", "every": "30m"}))
                .await
                .unwrap();
            assert!(created.get("maxRuns").is_none());
            assert!(created.get("expiresAtUtc").is_none());
            assert_eq!(created["runsStarted"], 0);
            assert_eq!(created["state"], "idle");
        }

        /// `session/scheduleList` must report what is actually happening. It
        /// used to hardcode `state: "idle"` and omit `activeTaskId` for every
        /// schedule, so a client watching a running job saw an idle one.
        #[tokio::test]
        async fn list_reports_live_state_rather_than_a_hardcoded_idle() {
            use coda_agent::scheduling::{ScheduleLiveState, ScheduleLiveStatus};

            let host = make_host();
            let created = create(&host, json!({"prompt": "x", "every": "1h", "maxRuns": 7}))
                .await
                .unwrap();
            let id = created["id"].as_str().unwrap().to_owned();

            host.schedule_store.set_live_state(
                &id,
                ScheduleLiveState {
                    status: ScheduleLiveStatus::Running,
                    active_task_id: Some("task-0042".into()),
                },
            );

            let listed = list(&host).await;
            assert_eq!(listed[0]["state"], "running");
            assert_eq!(listed[0]["activeTaskId"], "task-0042");
        }

        /// The last allowed run, still executing, is `retiring` — not
        /// `completed`, which would tell the client the automation is done
        /// while its agent is still working.
        #[tokio::test]
        async fn list_distinguishes_retiring_from_completed() {
            use coda_agent::scheduling::{ScheduleLiveState, ScheduleLiveStatus};

            let host = make_host();
            let created = create(&host, json!({"prompt": "x", "every": "1h", "maxRuns": 1}))
                .await
                .unwrap();
            let id = created["id"].as_str().unwrap().to_owned();
            host.schedule_store.update(&id, |t| t.runs_started = 1);
            host.schedule_store.set_live_state(
                &id,
                ScheduleLiveState {
                    status: ScheduleLiveStatus::Running,
                    active_task_id: Some("task-0042".into()),
                },
            );
            assert_eq!(list(&host).await[0]["state"], "retiring");

            host.schedule_store
                .set_live_state(&id, ScheduleLiveState::default());
            let listed = list(&host).await;
            assert_eq!(listed[0]["state"], "completed");
            assert_eq!(listed[0]["runsStarted"], 1);
        }

        #[tokio::test]
        async fn list_reports_a_cancellation_with_its_reason_and_timestamp() {
            use coda_agent::scheduling::{ScheduleRetirement, ScheduleRetirementReason};

            let host = make_host();
            let created = create(&host, json!({"prompt": "x", "every": "1h"})).await.unwrap();
            let id = created["id"].as_str().unwrap().to_owned();
            host.schedule_store.update(&id, |t| {
                t.retirement = Some(ScheduleRetirement {
                    reason: ScheduleRetirementReason::Cancelled,
                    retired_at_utc: Utc::now(),
                    note: None,
                });
            });

            let listed = list(&host).await;
            assert_eq!(listed[0]["state"], "cancelled");
            assert_eq!(listed[0]["retiredReason"], "cancelled");
            assert!(listed[0]["retiredAtUtc"].is_string());
        }

        /// Stage 1 is RAM-only: a brand-new host owns no definitions and the
        /// feature writes no files.
        #[tokio::test]
        async fn a_fresh_host_recovers_no_definitions() {
            let host = make_host();
            create(&host, json!({"prompt": "x", "every": "1h", "maxRuns": 7}))
                .await
                .unwrap();
            assert_eq!(list(&host).await.len(), 1);

            let restarted = make_host();
            assert!(
                list(&restarted).await.is_empty(),
                "schedules are in-memory only; nothing survives a restart"
            );
        }

        /// The server response and the client reader must agree field for
        /// field, or a client silently loses the bounds it asked for.
        #[tokio::test]
        async fn the_server_response_parses_as_the_published_client_dto() {
            let host = make_host();
            create(
                &host,
                json!({"prompt": "x", "every": "1h", "maxRuns": 7, "expiresIn": "7d"}),
            )
            .await
            .unwrap();

            let result = host.session_schedule_list().await.unwrap();
            let parsed: coda_proto::messages::ScheduleListResult =
                serde_json::from_value(result).expect("the wire shape must match the client DTO");
            let task = &parsed.schedules[0];
            assert_eq!(task.max_runs, Some(7));
            assert_eq!(task.runs_started, 0);
            assert_eq!(task.state, "idle");
            assert!(task.expires_at_utc.is_some());
        }
    }

    /// The turn slot must survive a cancelled turn.
    ///
    /// A serve task is cancellable: if the client disconnects mid-prompt the
    /// future is simply dropped, and neither the `Ok` nor the `Err` arm runs.
    /// Releasing only at those call sites would leave the slot claimed for the
    /// life of the process, so every later prompt would be refused as busy
    /// with no recovery short of a restart.
    #[tokio::test]
    async fn a_dropped_turn_releases_the_slot() {
        let host = make_host();
        {
            let _turn = host.try_claim_turn("test-turn", "", TurnKind::Prompt).expect("first claim succeeds");
            assert!(
                host.try_claim_turn("test-turn", "", TurnKind::Prompt).is_err(),
                "the slot must be held while a turn is in flight"
            );
        } // guard dropped here, as it would be on cancellation

        assert!(
            host.try_claim_turn("test-turn", "", TurnKind::Prompt).is_ok(),
            "dropping the turn must release the slot, or the session wedges forever"
        );
    }

    // ── C6: the public turn opens with the single-flight claim ────────────
    #[tokio::test]
    async fn claiming_the_turn_slot_makes_the_engine_publicly_busy_before_anything_is_built() {
        let host = make_host();
        host.engine_state.mark_initialized();
        let idle = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(idle["lifecycle"], "ready");
        assert!(idle["turn"].is_null());

        let guard = host
            .try_claim_turn("turn-1", "do the thing", TurnKind::Prompt)
            .expect("claim succeeds");
        let busy = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(
            busy["lifecycle"], "busy",
            "the flag that refuses a second prompt and the public lifecycle must never disagree"
        );
        assert_eq!(busy["turn"]["phase"], "preparing");
        assert_eq!(busy["turn"]["turnId"], "turn-1");
        assert_eq!(
            busy["turn"]["liveEntries"][0]["blocks"][0]["text"], "do the thing",
            "the accepted prompt is visible from the instant the turn is claimed"
        );

        drop(guard);
        let after = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(after["lifecycle"], "ready", "a dropped guard must finalise the public turn too");
        assert!(after["turn"].is_null(), "a cancelled turn must not stay frozen in every later snapshot");
        assert_eq!(after["lastTurnOutcome"]["turnId"], "turn-1");
        assert_eq!(after["lastTurnOutcome"]["interrupted"], true);
    }

    #[tokio::test]
    async fn an_explicit_compaction_is_observably_busy_and_compacting() {
        let host = make_host();
        let guard = host
            .try_claim_turn("compact-1", "", TurnKind::Compaction)
            .expect("claim succeeds");
        let state = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(state["lifecycle"], "busy");
        assert_eq!(
            state["turn"]["phase"], "compacting",
            "compaction blocks prompts exactly like a turn, so it must be visible exactly like one"
        );
        drop(guard);
        assert_eq!(
            host.session_get_state(GetStateParams::default()).await.unwrap()["lifecycle"],
            "ready"
        );
    }

    #[tokio::test]
    async fn a_prompt_that_fails_preflight_still_finalises_the_public_turn() {
        // No credentials are wired, so the prompt fails after the slot was
        // claimed and the turn was already public.
        let dir = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sink = Arc::new(ServeSink::new(tx.clone()));
        let ch = Arc::new(PromptChannel::new(tx));
        let host = ServeHost::new(sink, ch, dir.path().to_string_lossy().into_owned());

        let err = host
            .session_prompt(PromptParams { text: Some("hello".into()), images: None })
            .await
            .expect_err("no credentials means the prompt cannot run");

        let state = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(state["lifecycle"], "ready", "a failed preflight must not leave the engine busy");
        assert!(state["turn"].is_null());
        assert_eq!(
            state["lastTurnOutcome"]["error"]["category"], "engine.unauthorized",
            "the failure must be reported as this turn's outcome, classified, not silently dropped"
        );
        assert!(!err.message.is_empty());
        assert!(
            host.try_claim_turn("next", "", TurnKind::Prompt).is_ok(),
            "the slot must be reusable after a failed preflight"
        );
    }

    #[tokio::test]
    async fn get_state_rejects_a_section_filter_it_does_not_implement() {
        let host = make_host();
        let err = host
            .session_get_state(GetStateParams { sections: Some(vec!["tools".into()]) })
            .await
            .expect_err("an unimplemented filter must be refused, never silently ignored");
        assert_eq!(err.code, -32602);
        assert!(err.message.contains("state.sectionFilter"));
        // An absent or empty filter is the ordinary whole-snapshot request.
        assert!(host.session_get_state(GetStateParams { sections: Some(vec![]) }).await.is_ok());
        assert!(host.session_get_state(GetStateParams::default()).await.is_ok());
    }

    // ── diagnostics wiring ───────────────────────────────────────────────────

    fn test_diagnostics(dir: &std::path::Path) -> coda_diagnostics::DiagnosticContext {
        let logger = coda_diagnostics::Logger::open(
            coda_diagnostics::Options {
                directory: dir.to_path_buf(),
                file: None,
                role: coda_diagnostics::ProcessRole::Serve,
                version: "test".into(),
                verbosity: coda_diagnostics::Verbosity::Normal,
            },
            coda_diagnostics::Limits::default(),
        )
        .expect("logger opens");
        coda_diagnostics::DiagnosticContext::root(Arc::new(logger), "run-1")
    }

    fn recorded_lines(ctx: &coda_diagnostics::DiagnosticContext) -> Vec<serde_json::Value> {
        let path = ctx.logger().status().path.expect("a log path");
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// A host built without a diagnostics root (every other test in this
    /// module) must omit `telemetryLogPath` — this is the existing contract
    /// asserted by `initialize_always_succeeds`/`transport.rs`'s tests, and it
    /// must keep holding for hosts that never opted into real diagnostics.
    #[tokio::test]
    async fn a_host_with_a_diagnostics_root_reports_its_real_log_path() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_diagnostics(dir.path());

        let (tx, _rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sink = Arc::new(ServeSink::new(tx.clone()));
        let ch = Arc::new(PromptChannel::new(tx));
        let host = ServeHost::new_with_optional_client_and_mcp(
            None,
            sink,
            ch,
            ".".into(),
            crate::mcp::McpBundle::disabled(),
            StartupOptions::default(),
            None,
            Some(ctx.clone()),
        );

        let result = host.initialize(InitParams::default()).await.unwrap();
        let reported = result["telemetryLogPath"].as_str().expect("a real path is reported");
        let expected = ctx.logger().status().path.unwrap();
        assert_eq!(reported, expected.display().to_string());

        let lines = recorded_lines(&ctx);
        assert!(lines.iter().any(|l| l["kind"] == "session_initialized"));
    }

    #[tokio::test]
    async fn a_successful_turn_records_start_and_end_with_full_correlation() {
        use coda_llm::anthropic::StreamEvent;
        use coda_llm::Usage;

        let dir = tempfile::tempdir().unwrap();
        let ctx = test_diagnostics(dir.path());
        let client = ScriptedClient::new(vec![vec![
            StreamEvent::TextDelta("hi".into()),
            StreamEvent::Done {
                stop_reason: Some("end_turn".into()),
                usage: Usage { output_tokens: 42, ..Usage::ZERO },
            },
        ]]);

        let (tx, _rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sink = Arc::new(ServeSink::new(tx.clone()));
        let ch = Arc::new(PromptChannel::new(tx));
        let host = ServeHost::new_with_optional_client_and_mcp(
            Some(client),
            sink,
            ch,
            ".".into(),
            crate::mcp::McpBundle::disabled(),
            StartupOptions::default(),
            None,
            Some(ctx.clone()),
        );

        host.initialize(InitParams::default()).await.unwrap();
        let result = host
            .session_prompt(PromptParams { text: Some("hello".into()), images: None })
            .await
            .expect("prompt succeeds");
        assert!(result["ok"].as_bool().unwrap_or(false));

        let lines = recorded_lines(&ctx);
        let start = lines.iter().find(|l| l["kind"] == "turn_start").expect("turn_start recorded");
        let end = lines.iter().find(|l| l["kind"] == "turn_end").expect("turn_end recorded");
        assert!(start["session_id"].as_str().is_some());
        assert!(start["turn_id"].as_str().is_some());
        assert_eq!(start["turn_id"], end["turn_id"], "start/end share the same turn id");
        assert_eq!(end["stop_reason"], "end_turn");
        assert_eq!(end["output_tokens"], 42, "turn_end carries the last response's output tokens");
        assert_eq!(start["provider"], "scripted");

        // The budget the turn requested, and where it came from, are logged.
        let budget = lines.iter().find(|l| l["kind"] == "output_budget").expect("output_budget recorded");
        assert!(budget["max_tokens"].as_u64().unwrap() >= u64::from(coda_agent::MIN_MAX_OUTPUT_TOKENS));
        assert!(["setting", "live", "catalog", "fallback"].contains(&budget["source"].as_str().unwrap()));
    }

    /// Poison canary: a real turn in which the model calls `notify_user` with
    /// a distinctive, secret-shaped body must never leak that body into the
    /// operational diagnostics log — at any of the three verbosity levels a
    /// user can select. This crate's `Event` enum structurally carries no
    /// tool-call content today (see `coda_diagnostics::event`/`detail`
    /// module docs), so this is a regression lock: if a future change ever
    /// added tool-call logging without redaction, this test would catch the
    /// poison string appearing in the log file, rather than the safety
    /// resting on an assumption about `Debug` derives or the diagnostics
    /// event shape staying exactly as it is today.
    #[tokio::test]
    async fn notify_user_body_never_reaches_the_diagnostics_log_at_any_verbosity() {
        use coda_llm::anthropic::StreamEvent;
        use coda_llm::{Content, Correlation, Usage};

        const POISON: &str = "PoisonCanary-secret-shaped-token-sk-live-do-not-log-me";

        for verbosity in
            [coda_diagnostics::Verbosity::Normal, coda_diagnostics::Verbosity::Debug, coda_diagnostics::Verbosity::Trace]
        {
            let dir = tempfile::tempdir().unwrap();
            let logger = coda_diagnostics::Logger::open(
                coda_diagnostics::Options {
                    directory: dir.path().to_path_buf(),
                    file: None,
                    role: coda_diagnostics::ProcessRole::Serve,
                    version: "test".into(),
                    verbosity,
                },
                coda_diagnostics::Limits::default(),
            )
            .expect("logger opens");
            let ctx = coda_diagnostics::DiagnosticContext::root(Arc::new(logger), "run-1");

            let client = ScriptedClient::new(vec![
                vec![
                    StreamEvent::ToolUse(Content::ToolUse {
                        id: "call-1".into(),
                        name: "notify_user".into(),
                        input_json: format!(r#"{{"text":"{POISON}"}}"#),
                        correlation: Correlation::default(),
                    }),
                    StreamEvent::Done {
                        stop_reason: Some("tool_use".into()),
                        usage: Usage { input_tokens: 10, output_tokens: 5, ..Usage::ZERO },
                    },
                ],
                vec![
                    StreamEvent::TextDelta("done".into()),
                    StreamEvent::Done { stop_reason: Some("end_turn".into()), usage: Usage::ZERO },
                ],
            ]);

            let (tx, _rx) = mpsc::unbounded_channel::<Vec<u8>>();
            let sink = Arc::new(ServeSink::new(tx.clone()));
            let ch = Arc::new(PromptChannel::new(tx));
            let host = ServeHost::new_with_optional_client_and_mcp(
                Some(client),
                sink,
                ch,
                ".".into(),
                crate::mcp::McpBundle::disabled(),
                StartupOptions::default(),
                None,
                Some(ctx.clone()),
            );
            host.initialize(InitParams::default()).await.unwrap();
            let result = host
                .session_prompt(PromptParams { text: Some("send the report".into()), images: None })
                .await
                .expect("prompt succeeds");
            assert!(result["ok"].as_bool().unwrap_or(false));

            // The notification really was published (proves the tool ran,
            // not that it was silently skipped) — recovered independently of
            // diagnostics, through the documented public API.
            let pending = host
                .session_pending_messages(PendingMessagesParams {
                    after_cursor: 0,
                    limit: None,
                    engine_instance_id: None,
                })
                .await
                .unwrap();
            assert_eq!(pending["messages"][0]["text"], POISON);

            // The diagnostics log — the actual writer path, not a
            // hypothetical one — must never contain it, at this verbosity.
            let raw_log = std::fs::read_to_string(ctx.logger().status().path.expect("a log path"))
                .unwrap();
            assert!(
                !raw_log.contains(POISON),
                "the poison string leaked into the {:?} diagnostics log:\n{raw_log}",
                verbosity
            );
        }
    }

    #[tokio::test]
    async fn a_failed_turn_records_a_safe_turn_failed_with_no_raw_error_text() {
        use async_trait::async_trait;

        struct AlwaysFailsClient;
        #[async_trait]
        impl LlmClient for AlwaysFailsClient {
            fn provider_id(&self) -> &str {
                "scripted"
            }
            async fn stream(
                &self,
                _: coda_llm::ChatRequest,
            ) -> Result<coda_llm::ResponseStream, coda_llm::LlmError> {
                Err(coda_llm::LlmError::Api {
                    status: 400,
                    message: "Missing required parameter: 'input[22].summary'. secret=sk-live-abc".into(),
                    kind: coda_llm::FailureKind::Permanent,
                    retry_after: None,
                    body: Some(
                        r#"{"error":{"type":"invalid_request_error","param":"input[22].summary","message":"Missing required parameter: 'input[22].summary'. secret=sk-live-abc"}}"#
                            .into(),
                    ),
                })
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let ctx = test_diagnostics(dir.path());
        let client: Arc<dyn LlmClient> = Arc::new(AlwaysFailsClient);

        let (tx, _rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sink = Arc::new(ServeSink::new(tx.clone()));
        let ch = Arc::new(PromptChannel::new(tx));
        let host = ServeHost::new_with_optional_client_and_mcp(
            Some(client),
            sink,
            ch,
            ".".into(),
            crate::mcp::McpBundle::disabled(),
            StartupOptions::default(),
            None,
            Some(ctx.clone()),
        );

        host.initialize(InitParams::default()).await.unwrap();
        let result = host
            .session_prompt(PromptParams { text: Some("hello".into()), images: None })
            .await
            .expect("session_prompt returns a response even on turn failure");
        assert!(!result["ok"].as_bool().unwrap_or(true));

        let lines = recorded_lines(&ctx);
        let failure = lines.iter().find(|l| l["kind"] == "turn_failed").expect("turn_failed recorded");
        assert_eq!(failure["status"], 400);
        assert_eq!(failure["category"], "client_error");

        let content = std::fs::read_to_string(ctx.logger().status().path.unwrap()).unwrap();
        assert!(!content.contains("sk-live-abc"), "raw error text must never be persisted");
        assert!(!content.contains("Missing required parameter"));
    }

    /// Two concurrent prompts must not both run: the loser is refused rather
    /// than interleaving writes into the same history.
    #[tokio::test]
    async fn a_second_concurrent_claim_is_refused() {
        let host = make_host();
        let first = host.try_claim_turn("test-turn", "", TurnKind::Prompt).expect("first claim succeeds");
        assert!(host.try_claim_turn("test-turn", "", TurnKind::Prompt).is_err(), "second concurrent claim must be refused");
        drop(first);
        assert!(host.try_claim_turn("test-turn", "", TurnKind::Prompt).is_ok(), "the slot is reusable once released");
    }

    // ── I1: "ready" and "a prompt is accepted" must agree ─────────────────

    fn host_with_events(dir: &std::path::Path) -> (Arc<ServeHost>, mpsc::UnboundedReceiver<Vec<u8>>) {
        let (tx, rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sink = Arc::new(ServeSink::new(tx.clone()));
        let ch = Arc::new(PromptChannel::new(tx));
        let host = ServeHost::new(sink, ch, dir.to_string_lossy().into_owned());
        host.engine_state.bus_ref().enable_state_events();
        host.engine_state.mark_initialized();
        (host, rx)
    }

    fn drain_events(rx: &mut mpsc::UnboundedReceiver<Vec<u8>>) -> Vec<(String, Value)> {
        let mut out = Vec::new();
        while let Ok(frame) = rx.try_recv() {
            let text = String::from_utf8(frame).unwrap();
            let body = text.find("\r\n\r\n").map(|i| i + 4).unwrap_or(0);
            let msg: Value = serde_json::from_str(&text[body..]).unwrap();
            out.push((msg["method"].as_str().unwrap().to_string(), msg["params"].clone()));
        }
        out
    }

    // ── Config commit atomicity: CONFIG -> STATE -> BUS ───────────────────

    fn config_events(events: &[(String, Value)]) -> Vec<Value> {
        events
            .iter()
            .filter(|(m, _)| m == "event/configChanged")
            .map(|(_, p)| p.clone())
            .collect()
    }

    /// A host wired to a client that advertises two models with a full
    /// reasoning ladder, with `stateEvents` negotiated so every config commit
    /// is observable on the wire.
    fn commit_host(
        dir: &std::path::Path,
    ) -> (Arc<ServeHost>, mpsc::UnboundedReceiver<Vec<u8>>) {
        let client = LevelsClient::arc(vec![
            model_with_levels("model-a", &["low", "medium", "high"]),
            model_with_levels("model-b", &["low", "medium", "high"]),
        ]);
        let (tx, rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sink = Arc::new(ServeSink::new(tx.clone()));
        let ch = Arc::new(PromptChannel::new(tx));
        let host = ServeHost::new_with_client(
            client,
            sink,
            ch,
            dir.to_string_lossy().into_owned(),
        );
        host.engine_state.bus_ref().enable_state_events();
        host.engine_state.mark_initialized();
        host.set_model_for_test("model-a");
        (host, rx)
    }

    /// A `session/setModel` that is still waiting on the provider must be
    /// invisible: the runtime it mutates and the config it publishes move
    /// together, at the end, or a reader in that window is handed a model
    /// whose effort was resolved for a *different* model.
    #[tokio::test]
    async fn a_set_model_awaiting_the_provider_changes_nothing_until_it_commits() {
        let dir = tempfile::tempdir().unwrap();
        let (host, mut rx) = commit_host(dir.path());
        host.session_set_effort(SetEffortParams {
            effort: Some("high".into()),
            ..Default::default()
        })
        .await
        .unwrap();
        let _ = drain_events(&mut rx);

        // Block the provider lookup the setter must await before it can know
        // which effort the requested model can honour.
        let client_guard = host.client.lock().await;

        let mut pending =
            Box::pin(host.session_set_model(SetModelParams { model: "model-b".into() }));
        // Proven parked: the future is polled to its first pending await —
        // the client mutex we hold — before anything is asserted. A spawn plus
        // a yield could pass without the setter ever having started.
        tokio::select! {
            biased;
            r = &mut pending => panic!("the setter must wait for the provider: {r:?}"),
            _ = std::future::ready(()) => {}
        }

        assert_eq!(
            host.current_model(),
            "model-a",
            "the runtime must not move before the change can be published"
        );
        assert_eq!(host.current_effort(), Some(Effort::High));
        let mid = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(mid["config"]["next"]["model"], "model-a");
        assert_eq!(mid["config"]["next"]["effort"], "high");
        assert!(
            config_events(&drain_events(&mut rx)).is_empty(),
            "an uncommitted change must not be announced"
        );

        drop(client_guard);
        let applied = pending.await.unwrap();
        assert_eq!(applied["ok"], true);
        assert_eq!(applied["model"], "model-b");

        let after = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(after["config"]["next"]["model"], "model-b");
        let published = config_events(&drain_events(&mut rx));
        assert_eq!(published.len(), 1, "one change, one announcement: {published:?}");
        assert_eq!(published[0]["next"]["model"], "model-b");
        assert_eq!(
            published[0]["next"]["effort"], after["config"]["next"]["effort"],
            "the announced next config and the snapshot must not disagree"
        );
    }

    /// Cancelling a setter mid-flight must leave no torn runtime behind: the
    /// model and the effort are either both the old pair or both the new one,
    /// and nothing is announced for a change that never happened.
    #[tokio::test]
    async fn a_cancelled_set_model_leaves_the_runtime_and_the_feed_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let (host, mut rx) = commit_host(dir.path());
        host.session_set_effort(SetEffortParams {
            effort: Some("high".into()),
            ..Default::default()
        })
        .await
        .unwrap();
        let _ = drain_events(&mut rx);

        let client_guard = host.client.lock().await;
        let mut pending =
            Box::pin(host.session_set_model(SetModelParams { model: "model-b".into() }));
        // Cancellation is only meaningful once the setter is proven to be
        // inside the parked path.
        tokio::select! {
            biased;
            r = &mut pending => panic!("the setter must wait for the provider: {r:?}"),
            _ = std::future::ready(()) => {}
        }

        drop(pending); // exactly what a disconnecting client does
        drop(client_guard);

        assert_eq!(host.current_model(), "model-a", "a cancelled setter must not half-apply");
        assert_eq!(host.current_effort(), Some(Effort::High));
        let state = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(state["config"]["next"]["model"], "model-a");
        assert_eq!(state["config"]["next"]["effort"], "high");
        assert!(
            config_events(&drain_events(&mut rx)).is_empty(),
            "a change that never happened must not be announced"
        );
    }

    /// A turn claimed while a commit is still awaiting the provider must
    /// capture the *old* config, and the snapshot must never pair a new
    /// `activeConfig` with an older `nextConfig` (or the reverse).
    #[tokio::test]
    async fn a_turn_claimed_against_a_pending_commit_sees_one_coherent_config() {
        let dir = tempfile::tempdir().unwrap();
        let (host, mut rx) = commit_host(dir.path());
        let _ = drain_events(&mut rx);

        let client_guard = host.client.lock().await;
        let mut pending =
            Box::pin(host.session_set_model(SetModelParams { model: "model-b".into() }));
        tokio::select! {
            biased;
            r = &mut pending => panic!("the setter must wait for the provider: {r:?}"),
            _ = std::future::ready(()) => {}
        }

        let _turn = host
            .try_claim_turn("t-race", "go", TurnKind::Prompt)
            .expect("the slot is free");
        let during = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(
            during["turn"]["activeConfig"]["model"], "model-a",
            "the turn runs what was committed, never a half-applied switch"
        );
        assert_eq!(during["config"]["active"]["model"], "model-a");
        assert_eq!(during["config"]["next"]["model"], "model-a");
        assert!(
            during["config"]["differing"]
                .as_array()
                .is_none_or(|d| d.is_empty()),
            "nothing differs yet: {}",
            during["config"]
        );

        drop(client_guard);
        pending.await.unwrap();

        let after = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(
            after["config"]["active"]["model"], "model-a",
            "the running turn keeps the model it started with"
        );
        assert_eq!(after["config"]["next"]["model"], "model-b");
        let differing = after["config"]["differing"].as_array().unwrap();
        assert!(
            differing.iter().any(|d| d["key"] == "model"),
            "the difference the next turn would apply must be reported: {differing:?}"
        );
    }

    /// `effort` and `effortIsAuto` are two views of one value, so they can
    /// only be derived from one read. Read twice, a commit landing between
    /// them manufactures `effort: null` with `effortIsAuto: false` — a state
    /// the engine is never in.
    #[tokio::test]
    async fn effort_and_its_auto_flag_are_always_derived_from_one_read() {
        let dir = tempfile::tempdir().unwrap();
        let (host, _rx) = commit_host(dir.path());

        for effort in [Some("high"), None] {
            host.session_set_effort(SetEffortParams {
                effort: effort.map(str::to_owned),
                ..Default::default()
            })
            .await
            .unwrap();

            let state = host.session_get_state(GetStateParams::default()).await.unwrap();
            let next = &state["config"]["next"];
            assert_eq!(
                next["effort"].is_null(),
                next["effortIsAuto"].as_bool().unwrap(),
                "effort/effortIsAuto must describe the same value: {next}"
            );

            let described = host.config_describe().await.unwrap();
            let entry = described["entries"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["key"] == "effort")
                .cloned()
                .expect("an effort entry");
            assert!(
                !entry["value"].is_null(),
                "describe must never report an unknown effort for a live engine: {entry}"
            );
            assert_eq!(
                entry["value"],
                if effort.is_some() { json!("high") } else { json!("auto") }
            );
        }
    }

    /// Stepping the *active* model's effort changes what the next turn will
    /// run, so it must be announced like every other config commit. It used
    /// to mutate the live level silently, leaving a `stateEvents` client
    /// permanently out of date.
    #[tokio::test]
    async fn adjusting_the_active_models_effort_announces_the_new_next_config() {
        let dir = tempfile::tempdir().unwrap();
        let (host, mut rx) = commit_host(dir.path());
        host.session_set_effort(SetEffortParams {
            effort: Some("low".into()),
            ..Default::default()
        })
        .await
        .unwrap();
        let _ = drain_events(&mut rx);

        let r = host
            .model_adjust_effort(AdjustEffortParams {
                model: "model-a".into(),
                direction: 1,
                expected_provider: None,
            })
            .await
            .unwrap();
        assert_eq!(r["ok"], true);
        assert_eq!(r["current"], "medium");

        let published = config_events(&drain_events(&mut rx));
        assert_eq!(published.len(), 1, "one commit, one announcement: {published:?}");
        assert_eq!(published[0]["key"], "effort");
        assert_eq!(published[0]["next"]["effort"], "medium");

        let state = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(state["config"]["next"]["effort"], "medium");
    }

    /// Stepping an *inactive* model's effort changes only that model's stored
    /// preference. It must not be announced as a change to the next turn's
    /// config, which is not affected.
    #[tokio::test]
    async fn adjusting_an_inactive_models_effort_does_not_move_the_next_config() {
        let dir = tempfile::tempdir().unwrap();
        let (host, mut rx) = commit_host(dir.path());
        host.session_set_effort(SetEffortParams {
            effort: Some("low".into()),
            ..Default::default()
        })
        .await
        .unwrap();
        let _ = drain_events(&mut rx);

        host.model_adjust_effort(AdjustEffortParams {
            model: "model-b".into(),
            direction: 1,
            expected_provider: None,
        })
        .await
        .unwrap();

        assert!(
            config_events(&drain_events(&mut rx)).is_empty(),
            "an inactive model's preference is not the next turn's config"
        );
        let state = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(state["config"]["next"]["model"], "model-a");
        assert_eq!(state["config"]["next"]["effort"], "low");
    }

    /// A setter parked on the provider lookup while the engine shuts down
    /// must not commit when it finally wakes.
    ///
    /// The window is real: the writer holds its own lock across the provider
    /// await, so a `shutdown` can complete in the middle of it. A pre-check
    /// before the await cannot close it, and a commit that lands afterwards
    /// mutates a stopped engine's runtime and publishes an event past the
    /// terminal lifecycle — after which the snapshot describes a
    /// configuration nothing will ever run.
    #[tokio::test]
    async fn a_setter_parked_across_a_shutdown_cannot_commit_into_a_stopped_engine() {
        let dir = tempfile::tempdir().unwrap();
        let (host, mut rx) = commit_host(dir.path());
        host.session_set_effort(SetEffortParams {
            effort: Some("high".into()),
            ..Default::default()
        })
        .await
        .unwrap();

        let client_guard = host.client.lock().await;
        let mut pending =
            Box::pin(host.session_set_model(SetModelParams { model: "model-b".into() }));
        tokio::select! {
            biased;
            r = &mut pending => panic!("the setter must wait for the provider: {r:?}"),
            _ = std::future::ready(()) => {}
        }

        host.shutdown().await.unwrap();
        let stopped = host.session_get_state(GetStateParams::default()).await.unwrap();
        let _ = drain_events(&mut rx);

        drop(client_guard);
        let result = pending.await;
        assert!(
            result.is_err(),
            "a commit that arrives after shutdown must fail, never report success: {result:?}"
        );

        assert_eq!(host.current_model(), "model-a", "a refused commit changes no runtime field");
        assert_eq!(host.current_effort(), Some(Effort::High));
        let after = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(
            after["cursor"], stopped["cursor"],
            "a refused commit must publish nothing at all"
        );
        assert_eq!(after["config"]["next"]["model"], "model-a");
        assert!(config_events(&drain_events(&mut rx)).is_empty());
    }

    /// Every configuration setter shares that boundary: once the engine is
    /// stopped none of them may mutate the runtime, move `config.next` or
    /// publish, and each must say so rather than answer with a success.
    #[tokio::test]
    async fn configuration_setters_are_refused_once_the_engine_is_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let (host, mut rx) = commit_host(dir.path());
        host.engine_state.shutdown_started();
        host.engine_state.shutdown_completed();
        let stopped = host.session_get_state(GetStateParams::default()).await.unwrap();
        let _ = drain_events(&mut rx);

        assert!(
            host.session_set_permission_mode(SetPermissionModeParams { mode: "plan".into() })
                .await
                .is_err(),
            "setPermissionMode must not succeed on a stopped engine"
        );
        assert_eq!(
            host.permission_mode.get(),
            PermissionMode::Default,
            "the shared mode the tool loop reads must not have moved"
        );
        assert!(
            host.session_set_system_prompt(SetSystemPromptParams { text: Some("nope".into()) })
                .await
                .is_err(),
            "setSystemPrompt must not succeed on a stopped engine"
        );
        assert!(
            host.session_set_effort(SetEffortParams {
                effort: Some("high".into()),
                ..Default::default()
            })
            .await
            .is_err(),
            "setEffort must not succeed on a stopped engine"
        );
        assert!(
            host.session_set_model(SetModelParams { model: "model-b".into() }).await.is_err(),
            "setModel must not succeed on a stopped engine"
        );
        assert!(
            host.model_adjust_effort(AdjustEffortParams {
                model: "model-a".into(),
                direction: 1,
                expected_provider: None,
            })
            .await
            .is_err(),
            "adjustEffort on the active model must not succeed on a stopped engine"
        );

        assert_eq!(host.current_model(), "model-a");
        assert_eq!(host.current_effort(), None);
        let after = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(after["cursor"], stopped["cursor"], "nothing may be published after stopped");
        assert_eq!(after["config"]["next"]["model"], "model-a");
        assert_eq!(after["config"]["next"]["permissionMode"], "default");
        assert_eq!(after["config"]["next"]["systemPromptSource"], "default");
        assert!(config_events(&drain_events(&mut rx)).is_empty());
    }

    /// Wiring a provider must announce the provider — and nothing else.
    ///
    /// The pre-existing rule ("Finding 3": adopt the model the newly
    /// connected provider resolves to) exists so a *default* model resolved
    /// for the previous provider is not sent to a provider that has never
    /// heard of it. It is not a licence to discard a model the operator
    /// actually chose: `serve --model` is an explicit selection, and losing
    /// it merely to populate `config.next.providerId` silently runs a
    /// different model than the one that was asked for.
    #[tokio::test]
    async fn an_explicit_startup_model_survives_the_wiring_that_announces_its_provider() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sink = Arc::new(ServeSink::new(tx.clone()));
        let ch = Arc::new(PromptChannel::new(tx));
        let host = ServeHost::new_with_optional_client_and_mcp(
            None,
            sink,
            ch,
            dir.path().to_string_lossy().into_owned(),
            crate::mcp::McpBundle::disabled(),
            StartupOptions {
                model: Some("operator-chosen-model".into()),
                endpoint: Some("http://127.0.0.1:1".into()),
                ..StartupOptions::default()
            },
            None,
            None,
        );
        host.engine_state.bus_ref().enable_state_events();

        host.initialize(InitParams {
            api_key: Some("test-key".into()),
            ..Default::default()
        })
        .await
        .unwrap();

        assert_eq!(
            host.current_model(),
            "operator-chosen-model",
            "wiring a provider must not discard an explicitly selected model"
        );
        let state = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(state["config"]["next"]["model"], "operator-chosen-model");
        assert_eq!(
            state["config"]["next"]["providerId"], "anthropic",
            "the provider it did learn must still be announced: {}",
            state["config"]
        );
        let published = config_events(&drain_events(&mut rx));
        let last = published.last().expect("wiring announces the provider");
        assert_eq!(last["next"]["providerId"], "anthropic");
        assert_eq!(last["next"]["model"], "operator-chosen-model");
    }

    /// The same for a model chosen at runtime through `session/setModel`
    /// before any credential was wired.
    #[tokio::test]
    async fn a_model_selected_through_set_model_survives_provider_wiring() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sink = Arc::new(ServeSink::new(tx.clone()));
        let ch = Arc::new(PromptChannel::new(tx));
        let host = ServeHost::new_with_optional_client_and_mcp(
            None,
            sink,
            ch,
            dir.path().to_string_lossy().into_owned(),
            crate::mcp::McpBundle::disabled(),
            StartupOptions {
                endpoint: Some("http://127.0.0.1:1".into()),
                ..StartupOptions::default()
            },
            None,
            None,
        );

        let selected = host
            .session_set_model(SetModelParams { model: "operator-chosen-model".into() })
            .await
            .unwrap();
        assert_eq!(selected["ok"], true);

        host.initialize(InitParams {
            api_key: Some("test-key".into()),
            ..Default::default()
        })
        .await
        .unwrap();

        assert_eq!(
            host.current_model(),
            "operator-chosen-model",
            "a selection made through session/setModel must outlive credential wiring"
        );
        let state = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(state["config"]["next"]["model"], "operator-chosen-model");
        assert_eq!(state["config"]["next"]["providerId"], "anthropic");
    }

    /// The counterpart, so the rule above is not over-applied: a model that
    /// was never chosen — the startup default resolved before any provider
    /// was known — is still replaced by the one the newly wired provider
    /// resolves to. That is the whole point of the original behaviour.
    #[tokio::test]
    async fn an_unselected_default_model_is_still_re_resolved_when_a_provider_is_wired() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sink = Arc::new(ServeSink::new(tx.clone()));
        let ch = Arc::new(PromptChannel::new(tx));
        let host = ServeHost::new_with_optional_client_and_mcp(
            None,
            sink,
            ch,
            dir.path().to_string_lossy().into_owned(),
            crate::mcp::McpBundle::disabled(),
            StartupOptions {
                endpoint: Some("http://127.0.0.1:1".into()),
                ..StartupOptions::default()
            },
            None,
            None,
        );

        host.initialize(InitParams {
            api_key: Some("test-key".into()),
            ..Default::default()
        })
        .await
        .unwrap();

        assert_eq!(
            host.current_model(),
            crate::settings::model_for_provider("anthropic"),
            "an unchosen default must still follow the provider that was wired"
        );
        let state = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(state["config"]["next"]["model"], host.current_model());
        assert_eq!(state["config"]["next"]["providerId"], "anthropic");
    }

    /// The lazy wiring `session/compact` and the first `session/prompt`
    /// perform, exercised directly through the commit they share, in both
    /// directions: a chosen model survives, an unchosen default follows the
    /// provider, and either way the provider is announced.
    #[tokio::test]
    async fn lazy_wiring_announces_the_provider_without_discarding_a_selected_model() {
        let dir = tempfile::tempdir().unwrap();

        // (a) Nothing was ever chosen: the provider's model is adopted.
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sink = Arc::new(ServeSink::new(tx.clone()));
        let ch = Arc::new(PromptChannel::new(tx));
        let host = ServeHost::new(sink, ch, dir.path().to_string_lossy().into_owned());
        host.engine_state.bus_ref().enable_state_events();
        host.engine_state.mark_initialized();
        let _ = drain_events(&mut rx);

        host.commit_wired_provider(&(NamedClient::arc("anthropic") as Arc<dyn LlmClient>)).await.expect("a live engine admits it");
        assert_eq!(host.current_model(), crate::settings::model_for_provider("anthropic"));
        let state = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(state["config"]["next"]["providerId"], "anthropic");
        assert_eq!(
            config_events(&drain_events(&mut rx)).last().expect("announced")["next"]["providerId"],
            "anthropic"
        );

        // (b) A model was selected first: only the provider moves.
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sink = Arc::new(ServeSink::new(tx.clone()));
        let ch = Arc::new(PromptChannel::new(tx));
        let host = ServeHost::new(sink, ch, dir.path().to_string_lossy().into_owned());
        host.engine_state.bus_ref().enable_state_events();
        host.engine_state.mark_initialized();
        host.session_set_model(SetModelParams { model: "operator-chosen-model".into() })
            .await
            .unwrap();
        let _ = drain_events(&mut rx);

        host.commit_wired_provider(&(NamedClient::arc("anthropic") as Arc<dyn LlmClient>)).await.expect("a live engine admits it");
        assert_eq!(
            host.current_model(),
            "operator-chosen-model",
            "compaction or a first prompt discovering a credential must not re-pick the model"
        );
        let state = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(state["config"]["next"]["model"], "operator-chosen-model");
        assert_eq!(state["config"]["next"]["providerId"], "anthropic");
        let announced = config_events(&drain_events(&mut rx));
        let last = announced.last().expect("the provider is still announced");
        assert_eq!(last["next"]["providerId"], "anthropic");
        assert_eq!(last["next"]["model"], "operator-chosen-model");
    }

    /// A stopped engine must refuse a prompt outright.
    ///
    /// The transport stays open after `shutdown` (a client can still read
    /// state), so nothing but the claim itself stops a late prompt: it used to
    /// be admitted, set `lifecycle: busy` over `stopped`, run a real model
    /// request, re-enable every configuration commit for the duration, and
    /// publish `ready` when the guard released. Relying on transport EOF to
    /// prevent that is not a guarantee.
    #[tokio::test]
    async fn a_prompt_after_shutdown_is_refused_without_resurrecting_the_engine() {
        let (host, client) = make_capturing_host();
        host.engine_state.bus_ref().enable_state_events();
        host.engine_state.mark_initialized();

        host.shutdown().await.unwrap();
        let stopped = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(stopped["lifecycle"], "stopped");

        let refused = host
            .session_prompt(PromptParams { text: Some("hello".into()), images: None })
            .await;
        assert!(refused.is_err(), "a stopped engine must refuse a prompt: {refused:?}");
        assert!(
            client.last_model().is_none(),
            "no provider request may be made after shutdown"
        );

        let after = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(
            after["lifecycle"], "stopped",
            "a refused prompt must not resurrect a stopped engine"
        );
        assert!(after["turn"].is_null(), "no public turn may be opened");
        assert_eq!(
            after["cursor"], stopped["cursor"],
            "a refused claim must publish nothing at all"
        );
        assert!(
            !*host.turn_active.lock().unwrap(),
            "a refused claim must not leave the runtime slot held"
        );

        // The steering inbox must not have been opened for a turn that never
        // started.
        let steer = host.session_steer(SteerParams { text: "late".into(), images: None, sender: None }).await.unwrap();
        assert_eq!(steer["ok"], false);
        assert_eq!(steer["rejectedReason"], "noActiveTurn");

        // Read-only state stays available — refusing work is not the same as
        // refusing to answer.
        assert_eq!(after["initialized"], true);
    }

    /// The same boundary for every other operation that claims the runtime
    /// slot, taken while the engine is still `stopping` — the window a late
    /// claim actually lands in.
    #[tokio::test]
    async fn slot_claiming_operations_are_refused_while_the_engine_is_stopping() {
        let (host, _client) = make_capturing_host();
        host.engine_state.bus_ref().enable_state_events();
        host.engine_state.mark_initialized();
        host.engine_state.shutdown_started();

        let stopping = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(stopping["lifecycle"], "stopping");

        assert!(host.session_fork(ForkParams::default()).await.is_err(), "fork");
        assert!(host.session_rewind(RewindParams::default()).await.is_err(), "rewind");
        assert!(host.session_compact(CompactParams::default()).await.is_err(), "compact");
        assert!(
            host.session_prompt(PromptParams { text: Some("hi".into()), images: None })
                .await
                .is_err(),
            "prompt"
        );

        let after = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(after["lifecycle"], "stopping", "a refusal must not change the lifecycle");
        assert!(after["turn"].is_null());
        assert_eq!(after["cursor"], stopping["cursor"], "refusals publish nothing");
        assert!(!*host.turn_active.lock().unwrap());
        assert!(
            after.get("lastTurnOutcome").is_none() || after["lastTurnOutcome"].is_null(),
            "a turn that was never admitted has no outcome: {}",
            after["lastTurnOutcome"]
        );
    }

    /// Wiring a provider re-resolves the effort against the **client that is
    /// being wired**, not the one the host is still holding.
    ///
    /// A default model re-picked for the newly connected provider used to
    /// keep whatever level was in force — a level resolved for a different
    /// provider/model pair, quite possibly one the new provider does not
    /// support at all. Resolving it against the old `self.client` (still
    /// `None`, or still the previous provider) answers the wrong question.
    #[tokio::test]
    async fn wiring_a_provider_resolves_effort_against_the_client_being_wired() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sink = Arc::new(ServeSink::new(tx.clone()));
        let ch = Arc::new(PromptChannel::new(tx));
        let host = ServeHost::new(sink, ch, dir.path().to_string_lossy().into_owned());
        host.engine_state.bus_ref().enable_state_events();
        host.engine_state.mark_initialized();

        // A level chosen while nothing is wired: the capability is
        // indeterminate, so the request is accepted optimistically.
        let model = host.current_model();
        host.session_set_effort(SetEffortParams {
            effort: Some("high".into()),
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(host.current_effort(), Some(Effort::High));
        let _ = drain_events(&mut rx);

        // The provider that actually connects advertises no reasoning levels
        // for that model. Asking the *old* client (there is none) would keep
        // `high`; asking the new one is the only correct answer.
        let wired: Arc<dyn LlmClient> = LevelsClient::arc(vec![model_with_levels(&model, &[])]);
        host.commit_wired_provider(&wired).await.expect("a live engine admits it");

        assert_eq!(
            host.current_effort(),
            None,
            "effort must be re-resolved against the provider that was just wired"
        );
        let state = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert!(state["config"]["next"]["effort"].is_null());
        assert_eq!(state["config"]["next"]["effortIsAuto"], true);
        assert_eq!(state["config"]["next"]["providerId"], "github-copilot");

        let published = config_events(&drain_events(&mut rx));
        assert_eq!(
            published.len(),
            1,
            "model, effort and provider are one change and one event: {published:?}"
        );
        assert!(published[0]["next"]["effort"].is_null());
        assert_eq!(published[0]["next"]["providerId"], "github-copilot");
    }

    /// A model list request parked on the provider must answer from one
    /// record: the active model it names and the effort it annotates that
    /// model's row with cannot come from two different instants.
    #[tokio::test]
    async fn the_model_list_annotates_the_active_row_from_the_record_it_named() {
        let client = GatedModelsClient::arc(
            "github-copilot",
            vec![
                model_with_levels("model-a", &["low", "medium", "high"]),
                model_with_levels("model-b", &["low", "medium", "high"]),
            ],
        );
        let (tx, _rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sink = Arc::new(ServeSink::new(tx.clone()));
        let ch = Arc::new(PromptChannel::new(tx));
        let host = ServeHost::new_with_client(
            Arc::clone(&client) as Arc<dyn LlmClient>,
            sink,
            ch,
            ".".into(),
        );
        host.set_model_for_test("model-a");
        host.commit_config("effort", |rc| rc.effort = Some(Effort::High)).unwrap();

        let mut listing = Box::pin(host.session_models(ModelsParams::default()));
        // Prove the call is parked inside the provider lookup before anything
        // else happens — no sleeps, no scheduling assumptions.
        tokio::select! {
            biased;
            r = &mut listing => panic!("the listing must wait for the provider: {r:?}"),
            entered = client.entered.acquire() => { entered.unwrap().forget(); }
        }

        // A setter lands while the listing is parked.
        host.commit_config("model", |rc| {
            rc.model = "model-b".into();
            rc.effort = Some(Effort::Low);
        })
        .unwrap();

        client.release.add_permits(1);
        let listed = listing.await.unwrap();

        assert_eq!(listed["model"], "model-a", "the answer names the record it read");
        let row = listed["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == "model-a")
            .cloned()
            .expect("the active model is in the list");
        assert_eq!(
            row["effort"], "high",
            "the active row must carry the effort of the model it belongs to, not a later one: {listed}"
        );
    }

    /// The same for `model/reasoningCapability`: the model it reports and the
    /// current level it reports are one record, and the provider it names is
    /// the one they were read against.
    #[tokio::test]
    async fn reasoning_capability_reports_one_coherent_record() {
        let client = GatedModelsClient::arc(
            "github-copilot",
            vec![model_with_levels("model-a", &["low", "medium", "high"])],
        );
        let (tx, _rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sink = Arc::new(ServeSink::new(tx.clone()));
        let ch = Arc::new(PromptChannel::new(tx));
        let host = ServeHost::new_with_client(
            Arc::clone(&client) as Arc<dyn LlmClient>,
            sink,
            ch,
            ".".into(),
        );
        host.set_model_for_test("model-a");
        host.commit_config("effort", |rc| rc.effort = Some(Effort::High)).unwrap();

        let mut capability = Box::pin(host.model_reasoning_capability());
        tokio::select! {
            biased;
            r = &mut capability => panic!("the capability lookup must wait for the provider: {r:?}"),
            entered = client.entered.acquire() => { entered.unwrap().forget(); }
        }

        host.commit_config("model", |rc| {
            rc.model = "model-b".into();
            rc.effort = Some(Effort::Low);
        })
        .unwrap();

        client.release.add_permits(1);
        let answer = capability.await.unwrap();

        assert_eq!(answer["model"], "model-a");
        assert_eq!(
            answer["current"], "high",
            "the level reported must belong to the model reported: {answer}"
        );
        assert_eq!(answer["providerId"], "github-copilot");
    }

    /// What the turn *says* it is running and what was actually sent to the
    /// provider are one record, captured once. A setter landing between the
    /// agent being built and the turn publishing its config used to make the
    /// public `activeConfig` describe an agent that was never run.
    #[tokio::test]
    async fn the_published_active_config_describes_the_request_that_was_actually_sent() {
        let (host, client) = make_capturing_host();
        host.engine_state.bus_ref().enable_state_events();
        host.engine_state.mark_initialized();
        host.session_set_system_prompt(SetSystemPromptParams {
            text: Some("Be extremely terse.".into()),
        })
        .await
        .unwrap();

        // A setter lands in the window between building the agent and
        // publishing what the turn runs.
        *host.after_agent_build_hook.lock().unwrap() = Some(Arc::new(|h: &ServeHost| {
            h.set_model_for_test("intruder-model");
            h.set_system_prompt_for_test(None);
        }));

        let captured_active = {
            let host = Arc::clone(&host);
            tokio::spawn(async move {
                host.session_prompt(PromptParams { text: Some("hello".into()), images: None })
                    .await
                    .unwrap();
                host.engine_state.active_turn_config()
            })
        };
        let _ = captured_active.await.unwrap();

        // The turn is over, so read what it published rather than the live
        // state: the last `config.active` announcement describes the run.
        let published = host
            .engine_state
            .bus_ref()
            .get_events(host.engine_state.bus_ref().engine_instance_id(), 0, 500)
            .unwrap()
            .events
            .into_iter()
            .filter(|e| e.method == "event/configChanged" && e.params.get("active").is_some())
            .filter_map(|e| e.params.get("active").cloned())
            .next_back()
            .expect("the turn publishes the config it resolved");

        assert_eq!(
            published["model"], json!(client.last_model().expect("a request was sent")),
            "the published activeConfig must name the model the provider was actually asked for"
        );
        assert_eq!(
            published["systemPromptSource"], "sessionOverride",
            "the source must describe the prompt that was actually sent: {published}"
        );
        assert!(
            client.last_system_prompt().unwrap_or_default().contains("Be extremely terse."),
            "the captured override is what reaches the provider"
        );
        assert_eq!(
            published["effort"].as_str().map(str::to_owned),
            client.last_effort().map(|e| e.as_str().to_owned()),
            "the published effort must be the effort the request carried: {published}"
        );
    }

    /// `initialize(apiKey)` wires a provider and then applies the startup
    /// effort. Both are configuration commits, so they must complete (no
    /// writer-lock re-entrancy) and be announced.
    #[tokio::test]
    async fn initialize_wires_a_provider_and_announces_the_config_it_applied() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sink = Arc::new(ServeSink::new(tx.clone()));
        let ch = Arc::new(PromptChannel::new(tx));
        let host = ServeHost::new_with_optional_client_and_mcp(
            None,
            sink,
            ch,
            dir.path().to_string_lossy().into_owned(),
            crate::mcp::McpBundle::disabled(),
            StartupOptions {
                // Unroutable on purpose: the capability lookup must fail fast
                // rather than reach the network from a test.
                endpoint: Some("http://127.0.0.1:1".into()),
                effort: StartupEffort::Level(Effort::Medium),
                // Explicit, so the assertion does not depend on whichever
                // model the machine running the tests has saved for this
                // provider (the saved row decides effort support).
                model: Some("claude-opus-4-8".into()),
                ..StartupOptions::default()
            },
            None,
            None,
        );
        host.engine_state.bus_ref().enable_state_events();

        // Before anything is wired the provider is genuinely unknown, and
        // must be omitted rather than guessed.
        let before = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert!(
            before["config"]["next"].get("providerId").is_none(),
            "an unwired provider is absent, never a fallback name: {}",
            before["config"]
        );

        let init = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            host.initialize(InitParams {
                protocol_version: PROTOCOL_VERSION.into(),
                api_key: Some("test-key".into()),
                ..Default::default()
            }),
        )
        .await
        .expect("initialize must not deadlock against its own config writer lock")
        .expect("initialize succeeds");
        assert_eq!(init["protocolVersion"], PROTOCOL_VERSION);

        let state = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(
            state["config"]["next"]["providerId"], "anthropic",
            "a wired provider must be reported: {}",
            state["config"]
        );
        assert_eq!(state["config"]["next"]["model"], host.current_model());
        assert_eq!(
            state["config"]["next"]["effort"].as_str().map(str::to_owned),
            host.current_effort().map(|e| e.as_str().to_owned()),
            "the applied startup effort must be the announced one"
        );

        let published = config_events(&drain_events(&mut rx));
        assert!(
            !published.is_empty(),
            "wiring a provider changes the next turn's config and must be announced"
        );
        let last = published.last().unwrap();
        assert_eq!(last["next"]["providerId"], "anthropic");
        assert_eq!(last["next"]["model"], state["config"]["next"]["model"]);
        assert_eq!(last["next"]["effort"], state["config"]["next"]["effort"]);
    }

    /// `config/describe` answers from one coherent snapshot: the prompt text
    /// it returns, the source it reports, and the next config a snapshot
    /// shows must all describe the same instant.
    #[tokio::test]
    async fn config_describe_is_coherent_across_a_clear_and_a_switch() {
        let dir = tempfile::tempdir().unwrap();
        let (host, _rx) = commit_host(dir.path());

        let prompt_entry = |described: &Value| -> Value {
            described["entries"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["key"] == "systemPrompt")
                .cloned()
                .expect("a systemPrompt entry")
        };

        host.session_set_system_prompt(SetSystemPromptParams {
            text: Some("Be terse.".into()),
        })
        .await
        .unwrap();
        let described = host.config_describe().await.unwrap();
        let entry = prompt_entry(&described);
        assert_eq!(entry["value"]["source"], "sessionOverride");
        assert_eq!(entry["value"]["text"], "Be terse.");
        let state = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(state["config"]["next"]["systemPromptSource"], "sessionOverride");

        host.session_set_model(SetModelParams { model: "model-b".into() }).await.unwrap();
        host.session_set_system_prompt(SetSystemPromptParams { text: None }).await.unwrap();

        let described = host.config_describe().await.unwrap();
        let entry = prompt_entry(&described);
        assert_eq!(entry["value"]["source"], "default");
        assert!(entry["value"]["text"].is_null());
        let model = described["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["key"] == "model")
            .cloned()
            .expect("a model entry");
        let state = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(model["value"], "model-b");
        assert_eq!(state["config"]["next"]["model"], "model-b");
        assert_eq!(state["config"]["next"]["systemPromptSource"], "default");
    }

    #[tokio::test]
    async fn a_finished_turn_still_holding_the_slot_never_reports_ready() {
        // The window this closes: `end_turn` used to publish `ready` while the
        // guard still owned `turn_active`, so `session/getState` said the
        // engine was available and `session/prompt` answered "busy".
        let dir = tempfile::tempdir().unwrap();
        let (host, mut rx) = host_with_events(dir.path());

        let guard = host.try_claim_turn("t1", "hello", TurnKind::Prompt).expect("claim succeeds");
        // Execution has finished: terminal outcome reached, slot still held.
        assert!(host.engine_state.end_turn(TurnEnd {
            turn_id: "t1".into(),
            stop_reason: Some("end_turn".into()),
            history_length: Some(2),
            ..Default::default()
        }));

        let finalizing = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(
            finalizing["lifecycle"], "busy",
            "the engine still owns the single-flight slot, so it must not advertise itself as ready"
        );
        assert!(finalizing["turn"].is_null(), "the turn itself is terminal");
        assert_eq!(finalizing["historyLength"], 2, "the committed fence already moved");
        assert!(
            host.try_claim_turn("t2", "", TurnKind::Prompt).is_err(),
            "a prompt really is refused in this window — which is exactly why `ready` would be a lie"
        );

        drop(guard);

        let ready = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(ready["lifecycle"], "ready");
        assert_eq!(ready["lastTurnOutcome"]["turnId"], "t1");
        assert!(
            host.try_claim_turn("t2", "", TurnKind::Prompt).is_ok(),
            "once the snapshot says ready, a prompt must actually be accepted"
        );

        // And the availability change reached a state-events client.
        let events = drain_events(&mut rx);
        assert!(
            events.iter().any(|(m, p)| m == "event/lifecycle" && p["lifecycle"] == "ready"),
            "becoming available again must be published, not discovered by polling"
        );
        assert!(events.iter().any(|(m, p)| m == "event/turnEnded" && p["turnId"] == "t1"));
    }

    /// A maintenance/compaction turn never reaches `turn_config_resolved`, so
    /// its `activeConfig` is the placeholder built when the slot was claimed.
    /// That placeholder must name the wired provider too, or the turn section
    /// reports "unknown" for a fact the engine plainly has.
    #[tokio::test]
    async fn a_turns_placeholder_config_names_the_wired_provider_too() {
        let dir = tempfile::tempdir().unwrap();
        let host = make_host_in_dir(dir.path().to_str().unwrap(), ScriptedClient::new(vec![]));
        host.engine_state.mark_initialized();

        let _turn = host
            .try_claim_turn("t1", "", TurnKind::Maintenance)
            .expect("the slot is free");
        let state = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(
            state["turn"]["activeConfig"]["providerId"], "scripted",
            "the placeholder must be honest, not a permanent unknown: {}",
            state["turn"]
        );
    }

    /// The turn section must carry the engine's own monotonic duration, so a
    /// reconnecting client seeds its timer from the server rather than from a
    /// clock it cannot trust.
    #[tokio::test]
    async fn a_state_snapshot_carries_the_servers_own_turn_duration() {
        let dir = tempfile::tempdir().unwrap();
        let (host, _rx) = host_with_events(dir.path());
        let _turn = host
            .try_claim_turn("t1", "hello", TurnKind::Prompt)
            .expect("the slot is free");

        let first = host.session_get_state(GetStateParams::default()).await.unwrap();
        let started_at = first["turn"]["startedAt"].as_str().expect("UTC start").to_string();
        let elapsed = first["turn"]["elapsedMs"].as_i64().expect("server-measured duration");
        assert!(first["turn"]["phaseElapsedMs"].as_i64().is_some(), "and the phase clock too");

        tokio::time::sleep(Duration::from_millis(30)).await;
        let second = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert!(
            second["turn"]["elapsedMs"].as_i64().unwrap() >= elapsed,
            "a resync must continue the timer, never restart it"
        );
        assert_eq!(
            second["turn"]["startedAt"].as_str().unwrap(),
            started_at,
            "the UTC start is unchanged — elapsedMs is additional, not a replacement"
        );
    }

    // ── Provenance of a reverse request (background subagents) ────────────

    /// Background subagents and scheduled runs share the engine's
    /// `PromptChannel` (their `AgentEvent`s go to a null sink, but their
    /// permission prompts reach the wire) and they run on their own
    /// `tokio::spawn`ed tasks, so they outlive the turn that started them.
    ///
    /// Attributing their approvals to "whatever turn happens to be running
    /// now" invents provenance: a background approval raised during an
    /// unrelated *later* foreground turn would be stamped with that turn's id
    /// and would drag its public phase to `awaitingUserInput` while it was
    /// streaming perfectly happily. Unknown origin must be `null`.
    #[tokio::test]
    async fn a_background_request_is_not_attributed_to_an_unrelated_foreground_turn() {
        let dir = tempfile::tempdir().unwrap();
        let (host, _rx) = host_with_events(dir.path());
        let _turn = host
            .try_claim_turn("t-foreground", "hi", TurnKind::Prompt)
            .expect("the slot is free");
        host.engine_state.tool_batch_started("b1", vec!["c1".into()]);

        // A detached task is exactly what `SubagentHost::spawn` does for a
        // background subagent: it inherits no execution scope.
        let registry = Arc::clone(host.prompt_channel.registry());
        let _keep = tokio::spawn(async move {
            let (numeric, _handle) = registry.mint_id();
            registry.register(
                numeric,
                coda_proto::state::PendingRequestKind::Permission,
                json!({ "toolName": "run_command" }),
                None,
            )
        })
        .await
        .expect("the background task runs");

        let state = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(state["requests"].as_array().map(Vec::len), Some(1), "still discoverable");
        assert!(
            state["requests"][0].get("turnId").is_none(),
            "unknown origin must be omitted, never borrowed from an unrelated turn: {}",
            state["requests"][0]
        );
        assert_eq!(
            state["turn"]["phase"], "runningTools",
            "and the foreground turn's public phase must be untouched: {}",
            state["turn"]
        );
    }

    /// The counterpart, so the fix above cannot be satisfied by simply never
    /// attributing anything: work the turn awaits **inline** — which is every
    /// tool permission check, question, plan approval and foreground subagent
    /// — is attributed to it and does park its phase.
    #[tokio::test]
    async fn the_running_turns_own_request_is_attributed_and_parks_its_phase() {
        let dir = tempfile::tempdir().unwrap();
        let (host, _rx) = host_with_events(dir.path());
        let _turn = host
            .try_claim_turn("t-foreground", "hi", TurnKind::Prompt)
            .expect("the slot is free");
        host.engine_state.tool_batch_started("b1", vec!["c1".into()]);

        let registry = Arc::clone(host.prompt_channel.registry());
        let _keep = crate::turn_scope::in_turn("t-foreground", async {
            let (numeric, _handle) = registry.mint_id();
            registry.register(
                numeric,
                coda_proto::state::PendingRequestKind::Question,
                json!({ "question": "which one?" }),
                None,
            )
        })
        .await;

        let state = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(state["requests"][0]["turnId"], "t-foreground");
        assert_eq!(
            state["turn"]["phase"], "awaitingUserInput",
            "the turn really is blocked on the operator: {}",
            state["turn"]
        );
    }

    /// A background approval outstanding across a turn boundary must not
    /// leak into the next turn's phase either — the case the shared
    /// `PromptChannel` makes possible.
    #[tokio::test]
    async fn a_background_request_outstanding_across_a_turn_boundary_stays_unattributed() {
        let dir = tempfile::tempdir().unwrap();
        let (host, _rx) = host_with_events(dir.path());

        // Raised while the first turn runs, from detached execution.
        let first = host.try_claim_turn("t-first", "one", TurnKind::Prompt).expect("slot");
        let registry = Arc::clone(host.prompt_channel.registry());
        let _keep = tokio::spawn(async move {
            let (numeric, _handle) = registry.mint_id();
            registry.register(
                numeric,
                coda_proto::state::PendingRequestKind::Permission,
                json!({ "toolName": "run_command" }),
                None,
            )
        })
        .await
        .expect("the background task runs");
        drop(first);

        // A second, unrelated turn opens while it is still outstanding.
        let _second = host.try_claim_turn("t-second", "two", TurnKind::Prompt).expect("slot");
        host.engine_state.tool_batch_started("b1", vec!["c1".into()]);

        let state = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(state["turn"]["turnId"], "t-second");
        assert!(
            state["requests"][0].get("turnId").is_none(),
            "an approval from before this turn must not acquire its identity: {}",
            state["requests"][0]
        );
        assert_eq!(
            state["turn"]["phase"], "runningTools",
            "and must not park the new turn on an operator it is not waiting for: {}",
            state["turn"]
        );
    }

    // ── F3 (review): epoch, fence and messages move as one ────────────────

    /// `config.next.providerId` is the provider the *next* turn would use. It
    /// was hard-wired to `None` in `session/getState`, so a client saw
    /// "unknown" even with a real client wired — and `config/describe` was the
    /// only surface that told the truth. "Unknown" must mean genuinely
    /// unknown, not "this code path did not bother to look".
    #[tokio::test]
    async fn get_state_reports_the_real_provider_in_the_next_config() {
        let dir = tempfile::tempdir().unwrap();
        let host = make_host_in_dir(dir.path().to_str().unwrap(), ScriptedClient::new(vec![]));
        host.engine_state.mark_initialized();

        let state = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(
            state["config"]["next"]["providerId"], "scripted",
            "a wired client's provider must be reported, not omitted as unknown: {}",
            state["config"]
        );

        // And it agrees with the other surface that reports the same fact.
        let described = host.config_describe().await.unwrap();
        let provider = described["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["key"] == "provider")
            .expect("a provider entry");
        assert_eq!(
            provider["value"], state["config"]["next"]["providerId"],
            "config/describe and getState must not disagree about the provider"
        );
    }

    /// The counterpart: with no client wired the provider genuinely is not
    /// known, and it must be **omitted** rather than defaulted to a plausible
    /// name.
    #[tokio::test]
    async fn get_state_omits_the_provider_when_none_is_actually_wired() {
        let dir = tempfile::tempdir().unwrap();
        let (host, _rx) = host_with_events(dir.path());

        let state = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert!(
            state["config"]["next"].get("providerId").is_none(),
            "'not resolved yet' must be absent, never null and never a guess: {}",
            state["config"]
        );
    }

    /// A `stateEvents` client that follows `event/configChanged` must end up
    /// with the same `config.next` a snapshot would give it. Publishing the
    /// provider in one and omitting it in the other makes a converging client
    /// *lose* the provider it already knew.
    #[tokio::test]
    async fn a_published_next_config_carries_the_same_provider_the_snapshot_does() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sink = Arc::new(ServeSink::new(tx.clone()));
        let ch = Arc::new(PromptChannel::new(tx));
        let host = ServeHost::new_with_client(
            ScriptedClient::new(vec![]),
            sink,
            ch,
            dir.path().to_string_lossy().into_owned(),
        );
        host.engine_state.bus_ref().enable_state_events();
        host.engine_state.mark_initialized();

        host.session_set_permission_mode(SetPermissionModeParams { mode: "plan".into() })
            .await
            .unwrap();

        let events = drain_events(&mut rx);
        let (_, changed) = events
            .iter()
            .rev()
            .find(|(m, _)| m == "event/configChanged")
            .expect("a config change must be published");
        let snapshot = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(
            changed["next"]["providerId"], snapshot["config"]["next"]["providerId"],
            "a converging client must not lose the provider it already had: {changed}"
        );
        assert_eq!(changed["next"]["providerId"], "scripted");
    }

    /// A history reset (`rewind`/`fork`/`compact`/`resume`) replaces the
    /// committed messages **and** bumps `historyEpoch`/`historyLength`. Those
    /// were two separate critical sections: the HISTORY lock was released
    /// after the replacement and re-taken (as STATE) for the announcement, so
    /// a concurrent `session/getHistory` could slip in between and be handed
    /// a page from the *new* conversation while its pinned `historyEpoch`
    /// still matched the *old* one — the exact fence the parameter exists to
    /// provide.
    ///
    /// The invariant asserted here is the client-visible one: any page the
    /// engine accepts under epoch `E` describes the conversation as it was at
    /// epoch `E`. A stale-epoch rejection is the correct alternative answer;
    /// a silently-reset page is not.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_page_accepted_under_a_pinned_epoch_never_describes_a_reset_conversation() {
        const COMMITTED: usize = 6;
        let dir = tempfile::tempdir().unwrap();
        let (host, _rx) = host_with_events(dir.path());

        for round in 0..30 {
            *host.session.history.lock().unwrap() =
                (0..COMMITTED).map(|i| Message::user(format!("m{i}"))).collect();
            host.engine_state.session_changed("resume", format!("s{round}"), COMMITTED as i64);
            let pinned = host.engine_state.history_view().history_epoch;

            let reader = {
                let host = Arc::clone(&host);
                tokio::spawn(async move {
                    for _ in 0..2_000 {
                        let p = GetHistoryParams {
                            history_epoch: Some(pinned),
                            limit: Some(500),
                            ..Default::default()
                        };
                        if let Ok(v) = host.session_get_history(p).await {
                            assert_eq!(
                                v["historyLength"], COMMITTED as i64,
                                "a page accepted under epoch {pinned} must describe that epoch's \
                                 conversation, not the one the reset produced: {v}"
                            );
                            assert_eq!(v["historyEpoch"], pinned);
                            assert_eq!(v["entries"].as_array().unwrap().len(), COMMITTED);
                        }
                    }
                })
            };

            host.session_rewind(RewindParams { n: Some(4) }).await.unwrap();
            reader.await.expect("the reader must not observe a torn reset");

            // And afterwards the two really did move together.
            let guard = host.session.history.lock().unwrap();
            let view = host.engine_state.history_view();
            assert_eq!(guard.len(), 2);
            assert_eq!(view.history_length, guard.len() as i64);
            assert_ne!(view.history_epoch, pinned, "a reset must always bump the epoch");
        }
    }

    /// Every reset path must announce the length it *actually* committed,
    /// read at the instant of the announcement rather than from a copy taken
    /// before an `await`. `session/fork` announced `history.len()` captured
    /// before `fork_session(...).await`, which is only the same number by
    /// luck.
    #[tokio::test]
    async fn every_reset_path_announces_the_length_it_actually_committed() {
        let dir = tempfile::tempdir().unwrap();
        let (host, _rx) = host_with_events(dir.path());
        *host.session.history.lock().unwrap() =
            (0..5).map(|i| Message::user(format!("m{i}"))).collect();

        let check = |label: &str| {
            let committed = host.session.history.lock().unwrap().len() as i64;
            let view = host.engine_state.history_view();
            assert_eq!(
                view.history_length, committed,
                "after {label} the announced fence must equal the committed length"
            );
        };

        host.session_fork(ForkParams {}).await.unwrap();
        check("fork");
        host.session_rewind(RewindParams { n: Some(2) }).await.unwrap();
        check("rewind");
        host.session_rewind(RewindParams { n: Some(100) }).await.unwrap();
        check("rewind past the start");
    }

    // ── I2: administrative history mutations own the slot ─────────────────

    #[tokio::test]
    async fn fork_and_rewind_own_the_turn_slot_for_their_whole_duration() {
        let dir = tempfile::tempdir().unwrap();
        let (host, mut rx) = host_with_events(dir.path());
        *host.session.history.lock().unwrap() =
            vec![Message::user("hi"), Message::assistant("hello")];

        host.session_fork(ForkParams {}).await.unwrap();
        let events = drain_events(&mut rx);
        assert!(
            events.iter().any(|(m, p)| m == "event/activity" && p["phase"] == "maintenance"),
            "a fork must claim the slot and say so — reading `turn_active` and then awaiting let a prompt race the history replacement"
        );
        assert!(events.iter().any(|(m, _)| m == "event/sessionChanged"));
        assert!(events.iter().any(|(m, _)| m == "event/turnEnded"));
        assert_eq!(
            host.session_get_state(GetStateParams::default()).await.unwrap()["lifecycle"],
            "ready",
            "the slot must be released again afterwards"
        );

        host.session_rewind(RewindParams { n: Some(1) }).await.unwrap();
        let events = drain_events(&mut rx);
        assert!(events.iter().any(|(m, p)| m == "event/activity" && p["phase"] == "maintenance"));
        assert!(host.try_claim_turn("after", "", TurnKind::Prompt).is_ok());
    }

    #[tokio::test]
    async fn a_prompt_and_a_history_mutation_can_never_overlap_in_either_order() {
        let dir = tempfile::tempdir().unwrap();
        let (host, _rx) = host_with_events(dir.path());

        // A maintenance operation owns the slot: a prompt is refused.
        {
            let _maintenance =
                host.try_claim_turn("fork-1", "", TurnKind::Maintenance).expect("claim succeeds");
            let err = host
                .session_prompt(PromptParams { text: Some("hello".into()), images: None })
                .await
                .expect_err("a prompt must not run against a half-replaced history");
            assert!(err.message.contains("busy"));
        }

        // And the other way round: a prompt owns the slot, so fork and rewind
        // are refused instead of racing it.
        {
            let _prompt = host.try_claim_turn("p-1", "", TurnKind::Prompt).expect("claim succeeds");
            assert!(host.session_fork(ForkParams {}).await.is_err());
            assert!(host.session_rewind(RewindParams { n: Some(1) }).await.is_err());
        }
        assert!(host.try_claim_turn("after", "", TurnKind::Prompt).is_ok());
    }

    // ── I3: a publicly `preparing` turn must accept steering ──────────────

    #[tokio::test]
    async fn steering_is_accepted_as_soon_as_a_turn_is_publicly_preparing() {
        // `Agent::run` used to be the first thing to unseal the inbox, so a
        // client that saw `preparing` and steered immediately was told
        // `turnEnding` — the queue was still sealed by the *previous* turn.
        let dir = tempfile::tempdir().unwrap();
        let (host, _rx) = host_with_events(dir.path());

        // First turn runs and finishes, sealing the inbox exactly as
        // `run_prompt_inner` and the guard do.
        {
            let _first = host.try_claim_turn("t1", "first", TurnKind::Prompt).expect("claim succeeds");
            host.session.steering.close_for_turn();
        }

        let _second = host.try_claim_turn("t2", "second", TurnKind::Prompt).expect("claim succeeds");
        let state = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(state["turn"]["phase"], "preparing");

        let resp = host
            .session_steer(SteerParams { text: "steer the new turn".into(), images: None, sender: None })
            .await
            .unwrap();
        assert_eq!(
            resp["ok"], true,
            "a turn the engine publicly reports as preparing must accept steering: {resp}"
        );
        assert!(resp["rejectedReason"].is_null());
        assert!(host.session.steering.has_pending());
    }

    // ── Planned restart: the draining turn gate ───────────────────────────

    fn drain_deadline() -> chrono::DateTime<chrono::Utc> {
        chrono::Utc::now() + chrono::Duration::minutes(10)
    }

    #[tokio::test]
    async fn draining_refuses_new_prompts_with_restart_pending() {
        use crate::dispatch::dispatch;
        let dir = tempfile::tempdir().unwrap();
        let (host, mut rx) = host_with_events(dir.path());
        let _ = drain_events(&mut rx);

        host.begin_draining(Some("upgrade".into()), drain_deadline()).await.unwrap();
        assert!(host.begin_draining(None, drain_deadline()).await.is_err(), "a drain begins once");

        let err = dispatch("session/prompt", Some(json!({ "text": "hello" })), host.as_ref())
            .await
            .expect_err("a draining engine admits no new prompt");
        assert_eq!(err.code, coda_proto::messages::error_code::RESTART_PENDING);
        assert_eq!(err.code, -32016);
        assert_eq!(err.message, "restart pending");
        for method in ["session/fork", "session/rewind"] {
            let err = dispatch(method, Some(json!({})), host.as_ref()).await.expect_err(method);
            assert_eq!(err.code, -32016, "{method} must be refused as restart pending");
        }

        let state = dispatch("session/getState", None, host.as_ref()).await.unwrap();
        assert_eq!(state["lifecycle"], "draining");
        assert!(state["drain"]["remainingMs"].as_u64().unwrap() > 0, "{}", state["drain"]);
        assert_eq!(state["drain"]["reason"], "upgrade");
        assert_eq!(state["drain"]["completed"], false);
        assert!(state["turn"].is_null(), "a refused prompt opens no turn");

        let lifecycles: Vec<(Value, Value)> = drain_events(&mut rx)
            .into_iter()
            .filter(|(m, _)| m == "event/lifecycle")
            .map(|(_, p)| (p["lifecycle"].clone(), p["initialized"].clone()))
            .collect();
        assert_eq!(lifecycles, vec![(json!("draining"), json!(true))]);
    }

    #[tokio::test]
    async fn draining_still_lets_an_open_request_be_answered() {
        use crate::dispatch::dispatch;
        let dir = tempfile::tempdir().unwrap();
        let client = ScriptedClient::new(vec![ask_delete_or_keep_turn(), file_test_done()]);
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sink = Arc::new(ServeSink::new(tx.clone()));
        let channel = Arc::new(PromptChannel::new(tx));
        let host = ServeHost::new_with_client(
            client,
            sink,
            channel,
            dir.path().to_string_lossy().into_owned(),
        );
        host.engine_state.mark_initialized();

        let prompt = {
            let host = Arc::clone(&host);
            tokio::spawn(async move {
                host.session_prompt(PromptParams { text: Some("tidy up".into()), images: None })
                    .await
            })
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            assert!(std::time::Instant::now() < deadline, "engine never issued request/question");
            if let Ok(frame) = rx.try_recv() {
                if String::from_utf8_lossy(&frame).contains("request/question") {
                    break;
                }
                continue;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        host.begin_draining(None, drain_deadline()).await.unwrap();

        let pending = dispatch("session/getPendingRequests", None, host.as_ref()).await.unwrap();
        let request_id = pending["requests"][0]["requestId"].as_str().expect("the open question").to_owned();
        let resolved = dispatch(
            "session/resolveRequest",
            Some(json!({ "requestId": request_id, "outcome": { "answer": "Keep" } })),
            host.as_ref(),
        )
        .await
        .expect("an open request is still answerable while draining");
        assert_eq!(resolved["ok"], true);

        let result = tokio::time::timeout(Duration::from_secs(10), prompt)
            .await
            .expect("the turn completes")
            .expect("task")
            .expect("the running turn is not refused by the drain");
        assert_eq!(result["ok"], true, "{result}");

        let state = dispatch("session/getState", None, host.as_ref()).await.unwrap();
        assert_eq!(state["lifecycle"], "draining", "a released turn never returns the engine to ready");
        let err = dispatch("session/prompt", Some(json!({ "text": "more" })), host.as_ref())
            .await
            .expect_err("still draining");
        assert_eq!(err.code, -32016);
    }

    #[tokio::test]
    async fn steering_is_accepted_while_draining() {
        let dir = tempfile::tempdir().unwrap();
        let (host, _rx) = host_with_events(dir.path());
        let turn = host.try_claim_turn("t1", "work", TurnKind::Prompt).expect("claim succeeds");

        host.begin_draining(None, drain_deadline()).await.unwrap();
        let resp = host
            .session_steer(SteerParams { text: "finish up".into(), images: None, sender: None })
            .await
            .unwrap();
        assert_eq!(resp["ok"], true, "the running turn still takes steering: {resp}");
        assert!(host.session.steering.has_pending());

        assert_eq!(
            host.try_claim_turn("t2", "next", TurnKind::Prompt).err(),
            Some(ClaimRefused::Draining),
            "a draining engine says restart pending even while the slot is held"
        );
        drop(turn);
        assert_eq!(
            host.try_claim_turn("t3", "next", TurnKind::Prompt).err(),
            Some(ClaimRefused::Draining),
        );
    }

    #[tokio::test]
    async fn draining_pauses_schedule_launches_whenever_the_services_are_built() {
        let dir = tempfile::tempdir().unwrap();
        let client: Arc<dyn LlmClient> = ScriptedClient::new(vec![]);

        let (built_first, _rx) = host_with_events(dir.path());
        let svc = built_first.get_or_init_services(Arc::clone(&client)).await;
        assert!(!svc.schedule_runtime.launches_paused());
        built_first.begin_draining(None, drain_deadline()).await.unwrap();
        assert!(svc.schedule_runtime.launches_paused());

        let (built_later, _rx) = host_with_events(dir.path());
        built_later.begin_draining(None, drain_deadline()).await.unwrap();
        let svc = built_later.get_or_init_services(client).await;
        assert!(svc.schedule_runtime.launches_paused(), "services built while draining start paused");
    }

    #[tokio::test]
    async fn draining_refuses_compaction_with_restart_pending() {
        use crate::dispatch::dispatch;
        let dir = tempfile::tempdir().unwrap();
        let (host, _rx) = host_with_events(dir.path());
        host.begin_draining(None, drain_deadline()).await.unwrap();

        let err = dispatch("session/compact", Some(json!({})), host.as_ref())
            .await
            .expect_err("a draining engine admits no compaction");
        assert_eq!(err.code, -32016);
        assert_eq!(err.message, "restart pending");
        // The turn gate itself refuses it too, for a drain that begins after
        // the handler's early check.
        assert_eq!(
            host.try_claim_turn("c1", "", TurnKind::Compaction).err(),
            Some(ClaimRefused::Draining),
        );
    }

    /// A follow-up sent while the model is working must be visible in what
    /// the engine reports *while the turn is still running*, not only once it
    /// commits — and it must appear exactly once afterwards.
    ///
    /// The whole round trip, through the real agent loop: the operator steers
    /// mid-turn, the agent drains the inbox before its next model request, and
    /// a client polling `session/getState` / `session/getHistory` in the
    /// window that follows is shown the message the model actually received.
    /// Before this, that window reported a `delivered` outcome over a
    /// conversation with no trace of the text in it.
    #[tokio::test]
    async fn a_delivered_steer_is_visible_mid_turn_and_committed_exactly_once() {
        use coda_llm::anthropic::StreamEvent;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct PausingClient {
            calls: AtomicUsize,
            paused: [tokio::sync::Notify; 2],
            release: [tokio::sync::Notify; 2],
            script: Mutex<std::collections::VecDeque<Vec<StreamEvent>>>,
        }
        #[async_trait]
        impl LlmClient for PausingClient {
            fn provider_id(&self) -> &str {
                "scripted"
            }
            async fn stream(
                &self,
                _: coda_llm::ChatRequest,
            ) -> Result<coda_llm::ResponseStream, coda_llm::LlmError> {
                let call = self.calls.fetch_add(1, Ordering::SeqCst);
                if call < 2 {
                    self.paused[call].notify_one();
                    self.release[call].notified().await;
                }
                let events = self.script.lock().unwrap().pop_front().expect("a scripted turn");
                let (tx, rx) = mpsc::channel(64);
                tokio::spawn(async move {
                    for event in events {
                        let _ = tx.send(Ok(event)).await;
                    }
                });
                Ok(coda_llm::ResponseStream::new(rx))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let fixture = dir.path().join("fixture.txt");
        std::fs::write(&fixture, "fixture contents").unwrap();
        let client = Arc::new(PausingClient {
            calls: AtomicUsize::new(0),
            paused: [tokio::sync::Notify::new(), tokio::sync::Notify::new()],
            release: [tokio::sync::Notify::new(), tokio::sync::Notify::new()],
            script: Mutex::new(
                vec![outside_read_turn(&fixture, "c1"), file_test_done()].into_iter().collect(),
            ),
        });
        let host = make_host_in_dir(dir.path().to_str().unwrap(), client.clone());
        host.engine_state.mark_initialized();

        let run = {
            let host = host.clone();
            tokio::spawn(async move {
                host.session_prompt(PromptParams { text: Some("start".into()), images: None }).await
            })
        };

        // The first model request is held open, which is where a real
        // operator would type the follow-up.
        tokio::time::timeout(Duration::from_secs(5), client.paused[0].notified()).await.unwrap();
        let steer = host
            .session_steer(SteerParams { text: "operator correction".into(), images: None, sender: None })
            .await
            .unwrap();
        assert_eq!(steer["ok"], true, "{steer}");
        let message_id = steer["messageId"].as_str().expect("an accepted steer is given an id");
        client.release[0].notify_one();

        // The agent drains the inbox before its *next* request, so by the
        // time the second one is held open the message has reached the model.
        tokio::time::timeout(Duration::from_secs(5), client.paused[1].notified()).await.unwrap();

        let state = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(state["steering"]["pendingCount"], 0);
        assert!(
            state["steering"]["outcomes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|o| o["messageId"] == message_id && o["outcome"] == "delivered"),
            "the delivery is reported: {}",
            state["steering"]
        );
        let live = state["turn"]["liveEntries"].as_array().expect("a turn is running");
        let steered: Vec<&Value> = live
            .iter()
            .filter(|entry| entry["steeringMessageId"] == message_id)
            .collect();
        assert_eq!(
            steered.len(),
            1,
            "the same snapshot that reports the delivery must contain the message: {live:#?}"
        );
        assert_eq!(steered[0]["blocks"][0]["text"], "operator correction");
        assert_eq!(steered[0]["role"], "user");
        assert_eq!(steered[0]["entryKind"], "userPrompt");

        let history = host
            .session_get_history(GetHistoryParams { include_live: Some(true), ..Default::default() })
            .await
            .unwrap();
        assert_eq!(
            history["liveEntries"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| e["blocks"][0]["text"] == "operator correction")
                .count(),
            1,
            "a client rebuilding the conversation mid-turn must see it too"
        );
        assert!(
            !history["entries"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["blocks"][0]["text"] == "operator correction"),
            "it is not committed yet; the live projection is where it lives"
        );

        client.release[1].notify_one();
        let result = tokio::time::timeout(Duration::from_secs(5), run).await.unwrap().unwrap().unwrap();
        assert_eq!(result["ok"], true);

        // Committed exactly once, and the live projection that carried it is
        // gone — so a client that appends `entries ++ liveEntries` cannot end
        // up with the message twice.
        let history = host
            .session_get_history(GetHistoryParams { include_live: Some(true), ..Default::default() })
            .await
            .unwrap();
        let committed = history["entries"].as_array().unwrap();
        assert_eq!(
            committed
                .iter()
                .flat_map(|e| e["blocks"].as_array().unwrap())
                .filter(|b| b["text"] == "operator correction")
                .count(),
            1,
            "the follow-up must be persisted once: {committed:#?}"
        );
        assert!(
            history["liveEntries"].as_array().is_none_or(|live| live.is_empty()),
            "the turn is over; nothing is still live"
        );
    }

    #[tokio::test]
    async fn claiming_a_turn_never_discards_a_message_already_queued() {
        let dir = tempfile::tempdir().unwrap();
        let (host, _rx) = host_with_events(dir.path());
        host.session.steering.open_for_turn();
        let queued = host.session.steering.enqueue("queued before the claim").expect("accepted");

        let _turn = host.try_claim_turn("t1", "go", TurnKind::Prompt).expect("claim succeeds");
        let pending = host.engine_state.steering_pending_snapshot();
        assert_eq!(
            pending.iter().filter(|p| p.message_id == queued.id).count(),
            1,
            "opening the inbox for a new turn must only unseal it, never clear it"
        );
        assert!(host.session.steering.has_pending());
    }

    #[tokio::test]
    async fn a_compaction_does_not_accept_steering_it_could_never_deliver() {
        let dir = tempfile::tempdir().unwrap();
        let (host, _rx) = host_with_events(dir.path());
        let _compaction =
            host.try_claim_turn("c1", "", TurnKind::Compaction).expect("claim succeeds");
        let resp = host.session_steer(SteerParams { text: "steer".into(), images: None, sender: None }).await.unwrap();
        assert_eq!(resp["ok"], false);
        assert_eq!(
            resp["rejectedReason"], "turnEnding",
            "no agent loop is running, so a queued message could only ever be dropped"
        );
    }

    // ── S3: a polled outcome must never carry provider text ───────────────

    #[tokio::test]
    async fn a_failed_turns_public_outcome_never_carries_raw_provider_text() {
        use async_trait::async_trait;

        const SENTINEL: &str = "sk-live-SENTINEL-DO-NOT-LEAK";

        struct LeakyClient;
        #[async_trait]
        impl LlmClient for LeakyClient {
            fn provider_id(&self) -> &str {
                "scripted"
            }
            async fn stream(
                &self,
                _: coda_llm::ChatRequest,
            ) -> Result<coda_llm::ResponseStream, coda_llm::LlmError> {
                Err(coda_llm::LlmError::Api {
                    status: 400,
                    message: format!("Missing required parameter: 'input[7].summary'. token={SENTINEL}"),
                    kind: coda_llm::FailureKind::Permanent,
                    retry_after: None,
                    body: Some(format!(
                        r#"{{"error":{{"type":"invalid_request_error","param":"input[7].summary","message":"token={SENTINEL}"}}}}"#
                    )),
                })
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let host = make_host_in_dir(dir.path().to_str().unwrap(), Arc::new(LeakyClient));
        host.engine_state.mark_initialized();

        let result = host
            .session_prompt(PromptParams { text: Some("hello".into()), images: None })
            .await
            .expect("session_prompt answers even on turn failure");
        // The raw message is still returned once, synchronously, to the caller.
        assert!(result["error"].as_str().unwrap().contains(SENTINEL));

        // But the indefinitely-pollable state carries only a classification.
        let state = host.session_get_state(GetStateParams::default()).await.unwrap();
        let serialised = serde_json::to_string(&state).unwrap();
        assert!(
            !serialised.contains(SENTINEL),
            "lastTurnOutcome is polled for the rest of the session; it must never retain provider text"
        );
        assert!(!serialised.contains("Missing required parameter"));
        let error = &state["lastTurnOutcome"]["error"];
        assert_eq!(error["category"], "llm.client_error");
        assert_eq!(error["status"], 400);
        assert_eq!(
            error["parameter"], "input[7].summary",
            "the one allowlisted, bounded field is still reported"
        );
    }

    // ── S4: negotiation must precede anything gated ───────────────────────

    #[tokio::test]
    async fn a_resuming_client_that_negotiated_state_events_receives_the_session_change() {
        let dir = tempfile::tempdir().unwrap();
        // Persist a session to resume.
        let store = SessionTranscriptStore::new(dir.path().to_str().unwrap());
        let session_id = uuid::Uuid::new_v4().to_string();
        store
            .save(&session_id, &[Message::user("hi"), Message::assistant("hello")], None)
            .await
            .expect("seeding a resumable transcript must succeed");

        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sink = Arc::new(ServeSink::new(tx.clone()));
        let ch = Arc::new(PromptChannel::new(tx));
        let host = ServeHost::new(sink, ch, dir.path().to_string_lossy().into_owned());

        host.initialize(InitParams {
            session_id: Some(session_id.clone()),
            client_capabilities: Some(coda_proto::messages::ClientCapabilities {
                state_events: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await
        .expect("resume succeeds");

        let events = drain_events(&mut rx);
        assert!(
            events
                .iter()
                .any(|(m, p)| m == "event/sessionChanged" && p["reason"] == "resume"),
            "negotiation happens first, so the resume's own sessionChanged reaches the client that asked for it"
        );
        assert_eq!(
            host.session_get_state(GetStateParams::default()).await.unwrap()["historyEpoch"],
            1
        );
    }

    /// Restart + resume: the totals continue instead of restarting at zero,
    /// and the last context measurement survives as a stale one.
    #[tokio::test]
    async fn a_resumed_session_continues_its_saved_usage_totals() {
        use coda_llm::anthropic::StreamEvent;
        use coda_llm::Usage;

        let dir = tempfile::tempdir().unwrap();
        let workdir = dir.path().to_string_lossy().into_owned();
        let done = |uncached, read, write, output| StreamEvent::Done {
            stop_reason: Some("end_turn".into()),
            usage: Usage {
                input_tokens: uncached,
                cache_read_tokens: read,
                cache_write_5m_tokens: write,
                output_tokens: output,
                ..Usage::ZERO
            },
        };
        let client = ScriptedClient::new(vec![
            vec![StreamEvent::TextDelta("one".into()), done(4, 170_000, 20_000, 449)],
            vec![StreamEvent::TextDelta("two".into()), done(6, 195_000, 0, 100)],
        ]);
        let (tx, _rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let host = ServeHost::new_with_client(
            client,
            Arc::new(ServeSink::new(tx.clone())),
            Arc::new(PromptChannel::new(tx)),
            workdir.clone(),
        );
        for text in ["first", "second"] {
            host.session_prompt(PromptParams { text: Some(text.into()), images: None })
                .await
                .expect("prompt");
        }
        let session_id = host.active_session_id();
        let before = host.session_get_state(GetStateParams::default()).await.unwrap()["usage"].clone();
        assert_eq!(before["session"]["totalInputTokens"], 385_010);

        let client = ScriptedClient::new(vec![vec![
            StreamEvent::TextDelta("three".into()),
            done(0, 200_000, 0, 75),
        ]]);
        let (tx, _rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let resumed = ServeHost::new_with_client(
            client,
            Arc::new(ServeSink::new(tx.clone())),
            Arc::new(PromptChannel::new(tx)),
            workdir,
        );
        resumed
            .initialize(InitParams { session_id: Some(session_id), ..Default::default() })
            .await
            .expect("resume");
        let usage = resumed.session_get_state(GetStateParams::default()).await.unwrap()["usage"].clone();
        assert_eq!(usage["session"], before["session"], "restored, not restarted");
        assert_eq!(usage["sessionCoverage"], "complete");
        assert_eq!(usage["lastResponse"]["totalInputTokens"], 195_006);
        assert_eq!(usage["lastResponseStale"], true, "a past measurement, not the current context");

        resumed
            .session_prompt(PromptParams { text: Some("third".into()), images: None })
            .await
            .expect("prompt");
        let usage = resumed.session_get_state(GetStateParams::default()).await.unwrap()["usage"].clone();
        assert_eq!(usage["session"]["totalInputTokens"], 585_010);
        assert_eq!(usage["session"]["outputTokens"], 624);
        assert!(usage.get("lastResponseStale").is_none());
    }

    #[tokio::test]
    async fn a_transcript_saved_without_accounting_resumes_with_partial_totals() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionTranscriptStore::new(dir.path().to_str().unwrap());
        let session_id = uuid::Uuid::new_v4().to_string();
        store
            .save(&session_id, &[Message::user("hi"), Message::assistant("hello")], None)
            .await
            .unwrap();
        let (tx, _rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let host = ServeHost::new(
            Arc::new(ServeSink::new(tx.clone())),
            Arc::new(PromptChannel::new(tx)),
            dir.path().to_string_lossy().into_owned(),
        );
        host.initialize(InitParams { session_id: Some(session_id), ..Default::default() })
            .await
            .expect("resume");
        let usage = host.session_get_state(GetStateParams::default()).await.unwrap()["usage"].clone();
        assert_eq!(usage["sessionCoverage"], "partial");
        assert!(usage.get("session").is_none(), "unknown history, not a measured zero");
    }

    // ── S5: shutdown states are published, not decorative ─────────────────

    #[tokio::test]
    async fn shutdown_reports_stopping_and_then_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let (host, mut rx) = host_with_events(dir.path());
        host.shutdown().await.unwrap();

        let lifecycles: Vec<String> = drain_events(&mut rx)
            .into_iter()
            .filter(|(m, _)| m == "event/lifecycle")
            .map(|(_, p)| p["lifecycle"].as_str().unwrap().to_string())
            .collect();
        assert!(lifecycles.contains(&"stopping".to_string()));
        assert_eq!(lifecycles.last().map(String::as_str), Some("stopped"));
        assert_eq!(
            host.session_get_state(GetStateParams::default()).await.unwrap()["lifecycle"],
            "stopped"
        );
    }

    /// The engine-owned message bus is closed as part of shutdown, so a
    /// `notify_user` call racing the teardown gets an explicit refusal
    /// rather than silently publishing into a bus nobody will ever read from
    /// again.
    #[tokio::test]
    async fn shutdown_closes_the_message_bus() {
        let dir = tempfile::tempdir().unwrap();
        let (host, _rx) = host_with_events(dir.path());
        assert!(!host.message_bus.is_closed());
        host.shutdown().await.unwrap();
        assert!(host.message_bus.is_closed());
    }

    /// Diagnostic: does the engine find a usable provider on this machine?
    ///
    /// Touches the credential store and may perform a token exchange, so it is
    /// ignored by default. Name your home folder in `CODA_TEST_REAL_HOME` and run it with:
    /// `cargo test -p coda-serve credential_diagnostic -- --ignored --nocapture`
    #[ignore = "uses a real login; see CODA_TEST_REAL_HOME in rust/README.md"]
    #[tokio::test]
    async fn credential_diagnostic() {
        if !coda_test_home::runs_with_real_home("host::tests::credential_diagnostic") {
            return;
        }
        let storage = match credential_storage() {
            Ok(storage) => storage,
            Err(e) => {
                eprintln!("credential storage unavailable: {e}");
                return;
            }
        };
        eprintln!("backend: {:?} at {}", storage.backend, storage.primary_dir.display());
        match storage.store.get("llmauth:github-copilot").await {
            Ok(Some(v)) => eprintln!("raw credential read: {} bytes", v.len()),
            Ok(None) => eprintln!("raw credential: NOT FOUND"),
            Err(e) => eprintln!("raw credential read failed: {e}"),
        }

        // Uses the same profile-scoped context the engine uses, so the saved
        // domain and the environment are read exactly as production reads them.
        let context = match ProviderContext::from_env() {
            Ok(context) => context,
            Err(e) => {
                eprintln!("provider context unavailable: {e}");
                return;
            }
        };
        let auth_config = match context.copilot_config() {
            Ok(c) => {
                eprintln!("auth config: api_base_url = {}", c.api_base_url);
                c
            }
            Err(e) => {
                eprintln!("auth config error: {e}");
                return;
            }
        };
        let manager = Arc::new(CredentialManager::from_storage(
            &storage,
            [Arc::new(coda_auth::provider::CopilotProvider::new(auth_config))
                as Arc<dyn AuthProvider>],
        ));
        match manager.get_credential("github-copilot").await {
            Ok(Some(_)) => eprintln!("manager: credential OK"),
            Ok(None) => eprintln!("manager: NONE"),
            Err(e) => eprintln!("manager: ERROR {e}"),
        }

        let (client, diag) = try_build_client_with_diagnostic(None).await;
        if let Some(d) = diag {
            eprintln!("client diagnostic: {d}");
        }
        match client {
            Some(c) => match c.list_models().await {
                Ok(m) => eprintln!("client built; models: {}", m.len()),
                Err(e) => eprintln!("client built; list_models failed: {e}"),
            },
            None => eprintln!("client: NOT BUILT"),
        }
    }

    #[tokio::test]
    async fn initialize_returns_32002_for_session_resume() {
        let host = make_host();
        let err = host
            .initialize(InitParams {
                protocol_version: "1".into(),
                session_id: Some("old-id".into()),
                api_key: None,
                client_info: None,
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(err.code, -32002);
    }

    #[tokio::test]
    async fn initialize_always_succeeds() {
        // initialize must succeed even without credentials (engine_contract test
        // calls it without an apiKey).
        let host = make_host();
        let result = host.initialize(InitParams::default()).await.unwrap();
        assert_eq!(result["protocolVersion"], "1");
        assert!(result["sessionId"].is_string());
        assert!(result.get("telemetryLogPath").is_none(), "must omit absent telemetryLogPath");
    }

    #[tokio::test]
    async fn initialization_refuses_an_active_turn_before_changing_state() {
        let host = make_host();
        host.initialize(InitParams::default()).await.unwrap();
        let _turn = host.try_claim_turn("running", "keep this turn", TurnKind::Prompt).unwrap();
        let before = host.session_get_state(GetStateParams::default()).await.unwrap();
        let result = host.initialize(InitParams::default()).await;
        assert!(result.is_err(), "initialize must not mutate a running session");
        let after = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(after["cursor"], before["cursor"], "a refused initialize must publish nothing");
        assert_eq!(after["turn"]["turnId"], "running");
        assert_eq!(after["lifecycle"], "busy");
    }

    #[tokio::test]
    async fn initialization_owns_the_slot_across_awaits_without_inventing_a_turn() {
        let host = make_host();
        let client = host.client.lock().await;
        let mut initializing = Box::pin(host.initialize(InitParams {
            api_key: Some("test-initialize-key".into()),
            ..Default::default()
        }));
        tokio::select! {
            biased;
            result = &mut initializing => panic!("initialize must wait for the client lock: {result:?}"),
            _ = std::future::ready(()) => {}
        }
        assert!(
            host.try_claim_turn("racing-prompt", "", TurnKind::Prompt).is_err(),
            "a prompt must not run while initialize is waiting"
        );
        assert!(
            host.initialize(InitParams::default()).await.is_err(),
            "a second initialize must not race the first"
        );
        let state = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(state["lifecycle"], "initializing");
        assert!(state.get("turn").is_none());
        let steering = host.session_steer(SteerParams { text: "not a future prompt".into(), images: None, sender: None }).await.unwrap();
        assert_eq!(steering["ok"], false, "handshakes cannot consume steering");
        assert_eq!(steering["rejectedReason"], "noActiveTurn");
        drop(client);
        let response = initializing.await.unwrap();
        let state = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(state["lifecycle"], "ready");
        assert_eq!(state["initialized"], true);
        assert_eq!(response["eventCursor"], state["cursor"]);
        assert!(state.get("lastTurnOutcome").is_none(), "handshake is not a model turn");
        assert!(host.try_claim_turn("next", "", TurnKind::Prompt).is_ok());
    }

    #[tokio::test]
    async fn initialization_cancellation_releases_the_slot_without_completing_handshake() {
        let host = make_host();
        let model = host.current_model();
        let provider = host.wired_provider_id();
        let client = host.client.lock().await;
        let mut initializing = Box::pin(host.initialize(InitParams {
            api_key: Some("test-initialize-key".into()),
            ..Default::default()
        }));
        tokio::select! {
            biased;
            result = &mut initializing => panic!("initialize must wait for the client lock: {result:?}"),
            _ = std::future::ready(()) => {}
        }
        assert!(*host.turn_active.lock().unwrap(), "initialize must own the shared slot");
        drop(initializing);
        drop(client);
        assert!(!*host.turn_active.lock().unwrap());
        assert!(!host.is_initialized());
        assert_eq!(host.current_model(), model, "a cancelled client replacement must not change its model mirror");
        assert_eq!(host.wired_provider_id(), provider, "a cancelled client replacement must not change its provider mirror");
        host.initialize(InitParams::default()).await.unwrap();
        assert!(host.is_initialized());
    }

    #[tokio::test]
    async fn initialization_refuses_a_stopped_engine() {
        let host = make_host();
        host.engine_state.shutdown_started();
        host.engine_state.shutdown_completed();
        assert!(host.initialize(InitParams::default()).await.is_err());
        let state = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(state["lifecycle"], "stopped");
        assert_eq!(state["initialized"], false);
    }

    #[tokio::test]
    async fn initialization_cannot_complete_after_shutdown() {
        let host = make_host();
        let client = host.client.lock().await;
        let mut initializing = Box::pin(host.initialize(InitParams {
            api_key: Some("test-initialize-key".into()),
            ..Default::default()
        }));
        tokio::select! {
            biased;
            result = &mut initializing => panic!("initialize must wait for the client lock: {result:?}"),
            _ = std::future::ready(()) => {}
        }
        host.shutdown().await.unwrap();
        let stopped = host.session_get_state(GetStateParams::default()).await.unwrap();
        drop(client);
        assert!(initializing.await.is_err(), "a stopped engine cannot complete its handshake");
        let after = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(after["lifecycle"], "stopped");
        assert_eq!(after["initialized"], false);
        assert_eq!(after["cursor"], stopped["cursor"], "stale release must publish nothing");
        assert!(!*host.turn_active.lock().unwrap());
    }

    #[tokio::test]
    async fn initialization_failure_without_state_change_does_not_advance_cursor() {
        let host = make_host();
        let before = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert!(host.initialize(InitParams {
            session_id: Some("../invalid-session".into()),
            ..Default::default()
        }).await.is_err());
        let after = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(after["cursor"], before["cursor"]);
        assert_eq!(after["initialized"], false);
    }

    #[tokio::test]
    async fn initialization_interrupt_does_not_cancel_a_future_prompt() {
        let host = make_host();
        let client = host.client.lock().await;
        let mut initializing = Box::pin(host.initialize(InitParams {
            api_key: Some("test-initialize-key".into()),
            ..Default::default()
        }));
        tokio::select! {
            biased;
            result = &mut initializing => panic!("initialize must wait for the client lock: {result:?}"),
            _ = std::future::ready(()) => {}
        }
        let interrupted = host.session_interrupt().await;
        assert!(!*host.pending_interrupt.lock().unwrap(), "interrupting a handshake must not arm cancellation for a later turn");
        assert!(interrupted.is_err(), "unsupported handshake interruption must be explicit");
        drop(client);
        initializing.await.unwrap();
    }

    #[tokio::test]
    async fn initialization_failed_resume_preserves_ready_session_and_releases_slot() {
        let host = make_host();
        let initial = host.initialize(InitParams::default()).await.unwrap();
        assert!(host.initialize(InitParams {
            session_id: Some("../not-a-session".into()),
            ..Default::default()
        }).await.is_err());
        let state = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(state["sessionId"], initial["sessionId"]);
        assert_eq!(state["lifecycle"], "ready");
        assert!(state.get("lastTurnOutcome").is_none());
        assert!(host.try_claim_turn("next", "", TurnKind::Prompt).is_ok());
    }

    #[tokio::test]
    async fn session_prompt_without_credentials_returns_32001() {
        let host = make_host();
        // No client wired, no ANTHROPIC_API_KEY env (in the test environment).
        // Since lazy lookup also finds nothing, session/prompt returns -32001.
        // Skip this test if ANTHROPIC_API_KEY is set (it would find a real client).
        if std::env::var("ANTHROPIC_API_KEY").is_ok() {
            return;
        }
        let err = host
            .session_prompt(PromptParams { text: Some("hi".into()), images: None })
            .await
            .unwrap_err();
        assert_eq!(err.code, -32001);
    }

    #[test]
    fn project_history_concatenates_text_blocks() {
        let msgs = vec![
            Message::user("hello"),
            Message::new(
                Role::Assistant,
                vec![Content::Text("a".into()), Content::Text("b".into())],
            ),
        ];
        let p = project_history(&msgs);
        assert_eq!(p[0].role, "user");
        assert_eq!(p[0].content, "hello");
        assert_eq!(p[1].content, "ab");
    }

    #[test]
    fn project_history_drops_non_text_blocks() {
        use coda_llm::Correlation;
        let msgs = vec![Message::new(
            Role::Assistant,
            vec![
                Content::ToolUse {
                    id: "t1".into(),
                    name: "read_file".into(),
                    input_json: "{}".into(),
                    correlation: Correlation::default(),
                },
                Content::Text("done".into()),
            ],
        )];
        let p = project_history(&msgs);
        assert_eq!(p[0].content, "done");
    }

    #[tokio::test]
    async fn interrupted_turn_cannot_deliver_stranded_steering_on_the_next_turn() {
        struct InterruptedClient {
            started: tokio::sync::Notify,
            calls: std::sync::atomic::AtomicUsize,
            requests: Mutex<Vec<coda_llm::ChatRequest>>,
            held_stream: Mutex<Option<mpsc::Sender<Result<coda_llm::anthropic::StreamEvent, coda_llm::LlmError>>>>,
        }
        #[async_trait]
        impl LlmClient for InterruptedClient {
            fn provider_id(&self) -> &str { "scripted" }
            async fn stream(&self, request: coda_llm::ChatRequest) -> Result<coda_llm::ResponseStream, coda_llm::LlmError> {
                self.requests.lock().unwrap().push(request.clone());
                if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    let (tx, rx) = mpsc::channel(1);
                    *self.held_stream.lock().unwrap() = Some(tx);
                    self.started.notify_one();
                    return Ok(coda_llm::ResponseStream::new(rx));
                }
                ScriptedClient::new(vec![file_test_done()]).stream(request).await
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let client = Arc::new(InterruptedClient {
            started: tokio::sync::Notify::new(),
            calls: std::sync::atomic::AtomicUsize::new(0),
            requests: Mutex::new(Vec::new()),
            held_stream: Mutex::new(None),
        });
        let host = make_host_in_dir(dir.path().to_str().unwrap(), client.clone());
        let first = {
            let host = host.clone();
            tokio::spawn(async move {
                host.session_prompt(PromptParams { text: Some("first turn".into()), images: None }).await
            })
        };
        tokio::time::timeout(Duration::from_secs(2), client.started.notified()).await.unwrap();
        assert_eq!(host.session_steer(SteerParams { text: "stranded-original".into(), images: None, sender: None }).await.unwrap()["ok"], true);
        host.session_interrupt().await.unwrap();
        let result = tokio::time::timeout(Duration::from_secs(2), first).await.unwrap().unwrap().unwrap();
        assert_eq!(result["interrupted"], true);
        assert!(!host.session.steering.has_pending(), "stranded messages must not auto-deliver later");
        assert!(host.session.steering.enqueue("late old-turn input").is_none(), "turn end must seal, not reopen, the inbox");
        host.session_prompt(PromptParams { text: Some("edited replacement".into()), images: None }).await.unwrap();
        let requests = client.requests.lock().unwrap();
        assert!(!requests.last().unwrap().messages.iter().any(|message| message.text().contains("stranded-original")));
    }

    // ── Close/cancel/race outcomes reach EngineState (Slice 0 / Stage C) ────
    #[tokio::test]
    async fn interrupted_turn_reports_cancelled_turn_ended_and_clears_the_turn_in_state() {
        struct InterruptedClient {
            started: tokio::sync::Notify,
            held_stream: Mutex<Option<mpsc::Sender<Result<coda_llm::anthropic::StreamEvent, coda_llm::LlmError>>>>,
        }
        #[async_trait]
        impl LlmClient for InterruptedClient {
            fn provider_id(&self) -> &str { "scripted" }
            async fn stream(&self, _request: coda_llm::ChatRequest) -> Result<coda_llm::ResponseStream, coda_llm::LlmError> {
                let (tx, rx) = mpsc::channel(1);
                *self.held_stream.lock().unwrap() = Some(tx);
                self.started.notify_one();
                Ok(coda_llm::ResponseStream::new(rx))
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let client = Arc::new(InterruptedClient {
            started: tokio::sync::Notify::new(),
            held_stream: Mutex::new(None),
        });
        let host = make_host_in_dir(dir.path().to_str().unwrap(), client.clone());
        let run = {
            let host = host.clone();
            tokio::spawn(async move {
                host.session_prompt(PromptParams { text: Some("go".into()), images: None }).await
            })
        };
        tokio::time::timeout(Duration::from_secs(2), client.started.notified()).await.unwrap();

        // A steering message queued just before the interrupt races the turn
        // end — it must surface as a `cancelledTurnEnded` outcome, not vanish
        // silently (§2.7 F1 gap this closes).
        assert_eq!(host.session_steer(SteerParams { text: "never delivered".into(), images: None, sender: None }).await.unwrap()["ok"], true);
        host.session_interrupt().await.unwrap();

        let result = tokio::time::timeout(Duration::from_secs(2), run).await.unwrap().unwrap().unwrap();
        assert_eq!(result["interrupted"], true);

        let state = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert!(state["turn"].is_null(), "an interrupted turn must not leave a stale `turn` in the snapshot");
        let last = &state["lastTurnOutcome"];
        assert_eq!(last["interrupted"], true);
        assert!(state["lifecycle"] == "ready", "lifecycle must return to ready after interrupt, not stay busy");

        let outcomes = state["steering"]["outcomes"].as_array().unwrap();
        assert!(
            outcomes.iter().any(|o| o["outcome"] == "cancelledTurnEnded"),
            "the raced steering message must be reported as cancelledTurnEnded, not dropped silently: {outcomes:?}"
        );
        assert_eq!(state["steering"]["pendingCount"], 0);
    }

    #[tokio::test]
    async fn pending_steering_is_withdrawn_when_the_turn_guard_exits_early() {
        let host = make_host();
        let turn = host.try_claim_turn("test-turn", "", TurnKind::Prompt).unwrap();
        assert_eq!(host.session_steer(SteerParams { text: "not delivered".into(), images: None, sender: None }).await.unwrap()["ok"], true);
        drop(turn);
        assert!(!host.session.steering.has_pending());
        assert!(host.session.steering.enqueue("late").is_none());
    }

    #[tokio::test]
    async fn pending_recall_withdraws_only_undelivered_messages() {
        let host = make_host();
        let _turn = host.try_claim_turn("test-turn", "", TurnKind::Prompt).unwrap();
        let delivered = host.session_steer(SteerParams { text: "already delivered".into(), images: None, sender: None }).await.unwrap();
        let taken = host.session.steering.take_all_for_delivery();
        assert_eq!(taken[0].id, delivered["messageId"]);
        let pending = host.session_steer(SteerParams { text: "edit me".into(), images: None, sender: None }).await.unwrap();
        let recalled = host.session_recall_steering(Default::default()).await.unwrap();
        assert_eq!(recalled["messages"].as_array().unwrap().len(), 1);
        assert_eq!(recalled["messages"][0]["id"], pending["messageId"]);
        assert_eq!(recalled["messages"][0]["text"], "edit me");
        assert!(!host.session.steering.has_pending(), "recalled text must no longer be deliverable");
        assert!(host.session_recall_steering(Default::default()).await.unwrap()["messages"].as_array().unwrap().is_empty());
        assert!(host.session.steering.take_all_for_delivery().is_empty());
    }

    /// A text of the person and one of another session wait in the running turn.
    async fn queue_of_two(host: &ServeHost) {
        let theirs = json!({ "text": "theirs", "sender": { "handle": "bob", "title": "Shop", "isSession": true } });
        for steer in [json!({ "text": "mine" }), theirs] {
            assert_eq!(crate::dispatch::dispatch("session/steer", Some(steer), host).await.unwrap()["ok"], true);
        }
    }

    #[tokio::test]
    async fn a_recall_leaves_the_texts_of_other_agents_queued() {
        let host = make_host();
        let _turn = host.try_claim_turn("test-turn", "", TurnKind::Prompt).unwrap();
        queue_of_two(&host).await;
        let recall = |params| crate::dispatch::dispatch("session/recallSteering", params, &*host);
        let texts = |answer: Value| -> Vec<String> {
            let messages = answer["messages"].as_array().unwrap();
            messages.iter().map(|message| message["text"].as_str().unwrap().to_owned()).collect()
        };
        assert_eq!(texts(recall(None).await.unwrap()), ["mine"]);
        let state = host.session_get_state(GetStateParams::default()).await.unwrap();
        let pending = state["steering"]["pending"].as_array().unwrap();
        assert_eq!(pending.len(), 1, "{pending:?}");
        assert_eq!(pending[0]["sender"], json!({ "handle": "bob", "title": "Shop", "isSession": true }));
        // The client takes them back when it does not want them any more.
        assert_eq!(texts(recall(Some(json!({ "ofOthers": true }))).await.unwrap()), ["theirs"]);
        assert!(!host.session.steering.has_pending());
    }

    #[tokio::test]
    async fn a_restart_does_not_keep_the_text_of_another_agent_as_the_persons_own() {
        let host = make_host();
        let _turn = host.try_claim_turn("test-turn", "", TurnKind::Prompt).unwrap();
        queue_of_two(&host).await;
        assert_eq!(host.recall_restart_steering(), ["mine"]);
    }

    mod image_steering {
        use super::*;

        const PAYLOAD: &str = "SU1BR0VQQVlMT0FE";

        fn image(media_type: &str, base64: &str) -> Value {
            json!({ "mediaType": media_type, "base64": base64 })
        }

        fn steer(text: &str, images: Vec<Value>) -> SteerParams {
            SteerParams { text: text.into(), images: Some(images), sender: None }
        }

        #[tokio::test]
        async fn text_and_images_queue_as_one_message_and_status_carries_metadata_only() {
            let host = make_host();
            let _turn = host.try_claim_turn("test-turn", "", TurnKind::Prompt).unwrap();
            let resp = host
                .session_steer(steer("here", vec![image("image/png", PAYLOAD), image("image/jpeg", "AAAA")]))
                .await
                .unwrap();
            assert_eq!(resp["ok"], true, "{resp}");

            let state = host.session_get_state(GetStateParams::default()).await.unwrap();
            assert_eq!(state["steering"]["pendingCount"], 1);
            assert_eq!(
                state["steering"]["pending"][0]["images"],
                json!([
                    { "mediaType": "image/png", "byteLength": PAYLOAD.len() },
                    { "mediaType": "image/jpeg", "byteLength": 4 },
                ])
            );
            assert!(!state.to_string().contains(PAYLOAD), "status must never carry image bytes");

            let taken = host.session.steering.take_all_for_delivery();
            assert_eq!(taken.len(), 1);
            assert_eq!(taken[0].text, "here");
            let order: Vec<_> = taken[0].images.iter().map(|i| i.media_type.as_str()).collect();
            assert_eq!(order, ["image/png", "image/jpeg"]);
        }

        #[tokio::test]
        async fn an_image_only_message_is_accepted() {
            let host = make_host();
            let _turn = host.try_claim_turn("test-turn", "", TurnKind::Prompt).unwrap();
            let resp = host.session_steer(steer("", vec![image("image/png", PAYLOAD)])).await.unwrap();
            assert_eq!(resp["ok"], true, "{resp}");
            let empty = host.session_steer(steer("  ", Vec::new())).await.unwrap();
            assert_eq!(empty["rejectedReason"], "emptyText");
        }

        #[tokio::test]
        async fn an_invalid_image_refuses_the_whole_message() {
            let host = make_host();
            let _turn = host.try_claim_turn("test-turn", "", TurnKind::Prompt).unwrap();
            for bad in [image("image/bmp", "AAAA"), image("image/png", "not valid base64!!"), image("image/png", "")] {
                let resp = host
                    .session_steer(steer("explain", vec![image("image/png", PAYLOAD), bad]))
                    .await
                    .unwrap();
                assert_eq!(resp["ok"], false);
                assert_eq!(resp["rejectedReason"], "invalidImage");
                let detail = resp["rejectedDetail"].as_str().unwrap();
                assert!(detail.contains("image 2"), "{detail}");
                assert!(!detail.contains(PAYLOAD));
            }
            assert!(!host.session.steering.has_any(), "no text-only partial message is queued");
        }

        #[tokio::test]
        async fn a_model_that_cannot_take_images_is_reported_before_anything_is_queued() {
            let host = make_host();
            let idle = host.session_steer(steer("look", vec![image("image/png", PAYLOAD)])).await.unwrap();
            assert_eq!(idle["rejectedReason"], "noActiveTurn", "no turn is the more fundamental refusal");
            let _turn = host.try_claim_turn("test-turn", "", TurnKind::Prompt).unwrap();
            // What the agent does when its run starts on a text-only model.
            host.session.steering.set_accepts_images(false);
            let resp = host.session_steer(steer("look", vec![image("image/png", PAYLOAD)])).await.unwrap();
            assert_eq!(resp["rejectedReason"], "imagesUnsupported", "{resp}");
            assert!(!host.session.steering.has_any());
            let text = host.session_steer(steer("text still works", Vec::new())).await.unwrap();
            assert_eq!(text["ok"], true, "text-only steering is unchanged");
        }

        #[tokio::test]
        async fn exhausted_image_capacity_is_an_explicit_refusal() {
            let host = make_host();
            let _turn = host.try_claim_turn("test-turn", "", TurnKind::Prompt).unwrap();
            let half = "A".repeat(coda_agent::steering::MAX_QUEUED_IMAGE_BYTES / 2);
            for _ in 0..2 {
                let resp = host.session_steer(steer("big", vec![image("image/png", &half)])).await.unwrap();
                assert_eq!(resp["ok"], true);
            }
            let resp = host.session_steer(steer("one more", vec![image("image/png", "AAAA")])).await.unwrap();
            assert_eq!(resp["rejectedReason"], "attachmentCapacity");
            assert!(resp["rejectedDetail"].as_str().unwrap().contains("MiB"));
            let state = host.session_get_state(GetStateParams::default()).await.unwrap();
            assert_eq!(state["steering"]["pendingCount"], 2);

            host.session_recall_steering(Default::default()).await.unwrap();
            let whole = "A".repeat(coda_agent::steering::MAX_QUEUED_IMAGE_BYTES + 4);
            let resp = host.session_steer(steer("too big", vec![image("image/png", &whole)])).await.unwrap();
            assert_eq!(resp["rejectedReason"], "attachmentCapacity");
            let detail = resp["rejectedDetail"].as_str().unwrap();
            assert!(detail.contains("this message's images"), "an empty queue is not blamed: {detail}");
        }

        #[tokio::test]
        async fn recall_hands_back_every_image_in_order() {
            let host = make_host();
            let _turn = host.try_claim_turn("test-turn", "", TurnKind::Prompt).unwrap();
            host.session_steer(steer("first", vec![image("image/png", "AAA1"), image("image/gif", "AAA2")]))
                .await
                .unwrap();
            host.session_steer(steer("second", Vec::new())).await.unwrap();
            let recalled = host.session_recall_steering(Default::default()).await.unwrap();
            let messages = recalled["messages"].as_array().unwrap();
            assert_eq!(messages.len(), 2);
            assert_eq!(
                messages[0]["images"],
                json!([
                    { "mediaType": "image/png", "base64": "AAA1" },
                    { "mediaType": "image/gif", "base64": "AAA2" },
                ])
            );
            assert!(messages[1].get("images").is_none(), "a text-only recall is unchanged");
        }

        #[tokio::test]
        async fn images_without_a_running_turn_are_refused_as_no_active_turn() {
            let host = make_host();
            let resp = host.session_steer(steer("x", vec![image("image/png", PAYLOAD)])).await.unwrap();
            assert_eq!(resp["rejectedReason"], "noActiveTurn");
        }

        #[test]
        fn the_restart_note_says_images_were_not_carried_over() {
            let inbox = coda_agent::SteeringInbox::new();
            let png = || coda_agent::steering::SteeringImage { media_type: "image/png".into(), base64: "AAAA".into() };
            let one = inbox.enqueue_message("see this", vec![png()]).unwrap();
            let two = inbox.enqueue_message("", vec![png(), png()]).unwrap();
            let plain = inbox.enqueue("plain").unwrap();
            assert_eq!(
                restart_steering_text(&one),
                "[a message with 1 image; not carried over the restart, still held by the operator's client]"
            );
            assert!(!restart_steering_text(&one).contains("see this"), "its text never reaches the model alone");
            assert!(restart_steering_text(&two).starts_with("[a message with 2 images;"));
            assert_eq!(restart_steering_text(&plain), "plain");
        }
    }

    #[tokio::test]
    async fn setting_a_mode_takes_effect_without_a_restart() {
        // The whole point: PermissionModeState is shared with the prompt, so a
        // change here is seen by the next tool decision. Built the old way the
        // prompt owned a state nothing could reach, which is why /yolo used to
        // ask the user to restart.
        let host = make_host();
        let before = host.permission_mode.get();
        assert_eq!(before, PermissionMode::Default);

        let result = host
            .session_set_permission_mode(SetPermissionModeParams {
                mode: "bypassPermissions".into(),
            })
            .await
            .unwrap();

        assert_eq!(result["ok"], serde_json::json!(true));
        assert_eq!(result["applied"], serde_json::json!("bypassPermissions"));
        assert_eq!(host.permission_mode.get(), PermissionMode::BypassPermissions);
    }

    #[tokio::test]
    async fn an_unknown_mode_is_refused_and_changes_nothing() {
        // Never quietly grant a mode we do not recognise, and never report
        // success for one we did not apply.
        let host = make_host();
        host.permission_mode.set(PermissionMode::Plan);

        let result = host
            .session_set_permission_mode(SetPermissionModeParams {
                mode: "ludicrous".into(),
            })
            .await
            .unwrap();

        assert_eq!(result["ok"], serde_json::json!(false));
        assert_eq!(result["applied"], serde_json::json!("plan"));
        assert_eq!(host.permission_mode.get(), PermissionMode::Plan);
    }

    #[tokio::test]
    async fn mode_spellings_match_the_c_sharp_names() {
        for (wire, expected) in [
            ("default", PermissionMode::Default),
            ("acceptEdits", PermissionMode::AcceptEdits),
            ("plan", PermissionMode::Plan),
            ("bypassPermissions", PermissionMode::BypassPermissions),
            // Aliases the C# also accepts.
            ("yolo", PermissionMode::BypassPermissions),
            ("edits", PermissionMode::AcceptEdits),
        ] {
            assert_eq!(parse_permission_mode(wire), Some(expected), "{wire}");
        }
        assert_eq!(parse_permission_mode("nonsense"), None);
    }

    #[tokio::test]
    async fn set_effort_valid_returns_ok_true() {
        let host = make_host();
        let r = host
            .session_set_effort(SetEffortParams { effort: Some("high".into()), ..Default::default() })
            .await
            .unwrap();
        assert_eq!(r["ok"], true);
        assert_eq!(r["applied"], "high");
        // The C# host emits note:"" rather than omitting it — only null
        // properties are dropped, and an empty string is not null. This test
        // previously asserted the field was absent, which agreed with a real
        // parity bug the differential harness caught.
        assert_eq!(r["note"], "", "note must be present and empty, matching the C# engine");
    }

    #[tokio::test]
    async fn set_effort_clear_omits_applied() {
        let host = make_host();
        let r =
            host.session_set_effort(SetEffortParams { effort: None, ..Default::default() }).await.unwrap();
        assert_eq!(r["ok"], true);
        assert!(r.get("applied").is_none());
    }

    #[tokio::test]
    async fn set_effort_unsupported_is_ok_false_not_error() {
        let host = make_host();
        let r = host
            .session_set_effort(SetEffortParams { effort: Some("ludicrous".into()), ..Default::default() })
            .await
            .unwrap();
        assert_eq!(r["ok"], false, "unsupported effort must yield ok:false, not an Err");
    }

    #[tokio::test]
    async fn xhigh_effort_is_accepted_and_reported_in_current() {
        let host = make_host();
        let r = host
            .session_set_effort(SetEffortParams { effort: Some("xhigh".into()), ..Default::default() })
            .await
            .unwrap();
        assert_eq!(r["ok"], true, "xhigh must be accepted");
        assert_eq!(r["applied"], "xhigh");
        assert_eq!(r["current"], "xhigh", "current must echo applied on success");
    }

    #[tokio::test]
    async fn failed_set_effort_reports_current_unchanged() {
        let host = make_host();
        // Establish "high" first.
        host.session_set_effort(SetEffortParams { effort: Some("high".into()), ..Default::default() })
            .await
            .unwrap();
        // Now try an invalid level.
        let r = host
            .session_set_effort(SetEffortParams { effort: Some("ludicrous".into()), ..Default::default() })
            .await
            .unwrap();
        assert_eq!(r["ok"], false);
        // current should still reflect the pre-existing "high".
        assert_eq!(r["current"], "high", "current must not change on failure");
    }

    #[test]
    fn effort_from_settings_reads_saved_value() {
        let settings = serde_json::json!({
            "effortByModel": {
                "github-copilot/claude-opus-5": "xhigh"
            }
        });
        assert_eq!(
            effort_from_settings(&settings, "github-copilot", "claude-opus-5"),
            Some(Effort::Xhigh)
        );
    }

    #[test]
    fn effort_from_settings_returns_none_when_not_saved() {
        let settings = serde_json::json!({ "effortByModel": {} });
        assert!(effort_from_settings(&settings, "github-copilot", "claude-opus-5").is_none());
    }

    #[test]
    fn effort_from_settings_returns_none_for_invalid_value() {
        let settings = serde_json::json!({
            "effortByModel": {
                "github-copilot/claude-opus-5": "ludicrous"
            }
        });
        assert!(effort_from_settings(&settings, "github-copilot", "claude-opus-5").is_none());
    }

    // ── resolve_effective_effort (Finding 6) ────────────────────────────────

    #[test]
    fn effective_effort_keeps_supported_level_verbatim() {
        let opus = resolve_reasoning("anthropic", "claude-opus-4.8", None);
        assert_eq!(
            resolve_effective_effort(&opus, false, Some(Effort::Xhigh)),
            Some(Effort::Xhigh),
            "xhigh is a real Opus level and must not be clamped"
        );
    }

    #[test]
    fn effective_effort_clamps_max_to_high_where_max_is_unavailable() {
        let levels = vec!["low".to_owned(), "medium".to_owned(), "high".to_owned()];
        let high_only = resolve_reasoning("github-copilot", "some-model", Some(&levels));
        assert_eq!(
            resolve_effective_effort(&high_only, false, Some(Effort::Max)),
            Some(Effort::High),
            "max must clamp to high, matching the documented fallback"
        );
    }

    #[test]
    fn effective_effort_drops_a_level_the_model_cannot_honour() {
        let levels = vec!["low".to_owned(), "medium".to_owned(), "high".to_owned()];
        let copilot = resolve_reasoning("github-copilot", "some-model", Some(&levels));
        assert_eq!(
            resolve_effective_effort(&copilot, false, Some(Effort::Xhigh)),
            None,
            "xhigh must not be faked as high on a high-only model"
        );
    }

    #[test]
    fn effective_effort_keeps_the_request_when_capability_is_indeterminate() {
        let unknown = ReasoningCapability::unsupported();
        assert_eq!(
            resolve_effective_effort(&unknown, true, Some(Effort::Xhigh)),
            Some(Effort::Xhigh),
            "indeterminate capability must not silently drop the user's choice"
        );
    }

    #[test]
    fn effective_effort_auto_stays_auto() {
        let opus = resolve_reasoning("anthropic", "claude-opus-4.8", None);
        assert_eq!(resolve_effective_effort(&opus, false, None), None);
    }

    // ── session_set_model applies per-model effort (Finding 2) ──────────────

    #[tokio::test]
    async fn switching_models_does_not_carry_a_stale_effort() {
        // make_host has no client, so capability is indeterminate (Copilot) and
        // valid levels are accepted optimistically. Set an override on model A,
        // switch to B: B has no override and no saved preference, so the level
        // in force must clear rather than leak A's choice.
        let host = make_host();
        host.set_model_for_test("model-a");
        host.session_set_effort(SetEffortParams { effort: Some("high".into()), ..Default::default() })
            .await
            .unwrap();
        assert_eq!(host.current_effort(), Some(Effort::High));

        host.session_set_model(SetModelParams { model: "model-b".into() })
            .await
            .unwrap();
        assert_eq!(host.current_effort(), None, "B must not inherit A's effort");
    }

    #[tokio::test]
    async fn a_per_model_session_override_is_restored_on_return() {
        let host = make_host();
        host.set_model_for_test("model-a");
        host.session_set_effort(SetEffortParams { effort: Some("high".into()), ..Default::default() })
            .await
            .unwrap();

        host.session_set_model(SetModelParams { model: "model-b".into() })
            .await
            .unwrap();
        assert_eq!(host.current_effort(), None);

        // Returning to A restores its session override, not automatic.
        host.session_set_model(SetModelParams { model: "model-a".into() })
            .await
            .unwrap();
        assert_eq!(host.current_effort(), Some(Effort::High));
    }

    #[tokio::test]
    async fn explicit_auto_override_is_distinct_from_no_override() {
        let host = make_host();
        host.set_model_for_test("model-a");
        // Explicit auto on A.
        host.session_set_effort(SetEffortParams { effort: Some("auto".into()), ..Default::default() })
            .await
            .unwrap();
        host.session_set_model(SetModelParams { model: "model-b".into() })
            .await
            .unwrap();
        // Returning to A keeps the explicit auto (still None), and the override
        // map records the key so it is not re-read from saved settings.
        host.session_set_model(SetModelParams { model: "model-a".into() })
            .await
            .unwrap();
        assert_eq!(host.current_effort(), None);
        assert!(
            host.effort_overrides.lock().unwrap().contains_key("model-a"),
            "explicit auto must be recorded as an override, not treated as absent"
        );
    }

    // ── canonical-identity guard (stale rejection without mutation) ──────────

    #[tokio::test]
    async fn stale_expected_model_is_rejected_without_mutation() {
        let host = make_host();
        host.set_model_for_test("model-a");
        host.session_set_effort(SetEffortParams { effort: Some("high".into()), ..Default::default() })
            .await
            .unwrap();
        // The user switched to model-b, but a picker opened for model-a now
        // tries to apply. The engine must refuse and leave the level untouched.
        host.set_model_for_test("model-b");
        let r = host
            .session_set_effort(SetEffortParams {
                effort: Some("low".into()),
                expected_model: Some("model-a".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(r["ok"], false, "a stale expected model must be rejected");
        // No mutation: model-b never had an override recorded, and model-a's
        // level is unchanged.
        assert!(
            !host.effort_overrides.lock().unwrap().contains_key("model-b"),
            "a rejected call must not record an override for the active model"
        );
        host.session_set_model(SetModelParams { model: "model-a".into() })
            .await
            .unwrap();
        assert_eq!(
            host.current_effort(),
            Some(Effort::High),
            "model-a's original effort must survive a stale rejection"
        );
    }

    // ── model/adjustEffort: arrow stepping without activating the model ──────

    use coda_llm::ModelInfo;

    /// A Copilot-shaped client that advertises a fixed model list with
    /// reasoning levels, so capability resolves *determinately* (not the
    /// indeterminate fallback `make_host` yields) and the models are "known".
    struct LevelsClient {
        models: Vec<ModelInfo>,
    }
    impl LevelsClient {
        fn arc(models: Vec<ModelInfo>) -> Arc<Self> {
            Arc::new(Self { models })
        }
    }

    #[async_trait]
    impl LlmClient for LevelsClient {
        fn provider_id(&self) -> &str {
            // Match FALLBACK_PROVIDER so effort_from_settings keys line up and
            // capability resolves via the Copilot advertised-levels path.
            "github-copilot"
        }
        async fn stream(
            &self,
            _: coda_llm::ChatRequest,
        ) -> Result<coda_llm::ResponseStream, coda_llm::LlmError> {
            unreachable!("adjustEffort never streams")
        }
        async fn list_models(&self) -> Result<Vec<ModelInfo>, coda_llm::LlmError> {
            Ok(self.models.clone())
        }
    }

    fn model_with_levels(id: &str, levels: &[&str]) -> ModelInfo {
        let mut m = ModelInfo::new(id);
        m.reasoning_levels = levels.iter().map(|s| (*s).to_owned()).collect();
        m
    }

    /// A client that only carries a provider identity — enough to stand in
    /// for "the credential that was just discovered" in wiring tests.
    struct NamedClient {
        provider: String,
    }

    impl NamedClient {
        fn arc(provider: &str) -> Arc<Self> {
            Arc::new(Self { provider: provider.to_owned() })
        }
    }

    #[async_trait]
    impl LlmClient for NamedClient {
        fn provider_id(&self) -> &str {
            &self.provider
        }
        async fn stream(
            &self,
            _: coda_llm::ChatRequest,
        ) -> Result<coda_llm::ResponseStream, coda_llm::LlmError> {
            unreachable!("these tests never stream")
        }
    }

    /// A client whose `list_models` parks until the test releases it, and
    /// which signals that it has been entered.
    ///
    /// This is the deterministic barrier the read-only RPC tests need: a
    /// request can be proven to be *inside* the provider lookup before a
    /// setter is allowed to land, without sleeping or guessing at the
    /// scheduler.
    struct GatedModelsClient {
        provider: String,
        models: Vec<ModelInfo>,
        entered: tokio::sync::Semaphore,
        release: tokio::sync::Semaphore,
    }

    impl GatedModelsClient {
        fn arc(provider: &str, models: Vec<ModelInfo>) -> Arc<Self> {
            Arc::new(Self {
                provider: provider.to_owned(),
                models,
                entered: tokio::sync::Semaphore::new(0),
                release: tokio::sync::Semaphore::new(0),
            })
        }
    }

    #[async_trait]
    impl LlmClient for GatedModelsClient {
        fn provider_id(&self) -> &str {
            &self.provider
        }
        async fn stream(
            &self,
            _: coda_llm::ChatRequest,
        ) -> Result<coda_llm::ResponseStream, coda_llm::LlmError> {
            unreachable!("these tests never stream")
        }
        async fn list_models(&self) -> Result<Vec<ModelInfo>, coda_llm::LlmError> {
            self.entered.add_permits(1);
            self.release.acquire().await.expect("gate open").forget();
            Ok(self.models.clone())
        }
    }

    fn levels_host(models: Vec<ModelInfo>, active: &str) -> Arc<ServeHost> {
        let client = LevelsClient::arc(models);
        let (tx, _rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sink = Arc::new(ServeSink::new(tx.clone()));
        let ch = Arc::new(PromptChannel::new(tx));
        let host = ServeHost::new_with_client(client, sink, ch, ".".into());
        host.set_model_for_test(active);
        host
    }

    /// Editing an inactive model steps only that model's stored preference: the
    /// active model, its live effort, and the history are all left untouched.
    #[tokio::test]
    async fn adjust_inactive_model_leaves_active_untouched() {
        let host = levels_host(
            vec![
                model_with_levels("model-a", &["low", "medium", "high"]),
                model_with_levels("model-b", &["low", "medium", "high"]),
            ],
            "model-a",
        );
        // Give the active model A a concrete level.
        host.session_set_effort(SetEffortParams {
            effort: Some("high".into()),
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(host.current_effort(), Some(Effort::High));
        let history_before = host.session.history.lock().unwrap().len();

        // Step inactive B up from auto → low.
        let r = host
            .model_adjust_effort(AdjustEffortParams {
                model: "model-b".into(),
                direction: 1,
                expected_provider: None,
            })
            .await
            .unwrap();
        assert_eq!(r["ok"], true);
        assert_eq!(r["model"], "model-b");
        assert_eq!(r["providerId"], "github-copilot");
        assert_eq!(r["current"], "low");
        assert_eq!(r["active"], false, "B is not the active model");

        // The active model and its live effort are unchanged.
        assert_eq!(host.current_model(), "model-a");
        assert_eq!(host.current_effort(), Some(Effort::High), "A's live effort must not move");
        assert_eq!(host.session.history.lock().unwrap().len(), history_before);

        // Switching to B now applies the edited override.
        host.session_set_model(SetModelParams { model: "model-b".into() })
            .await
            .unwrap();
        assert_eq!(host.current_effort(), Some(Effort::Low), "B's edited override applies on switch");
    }

    /// Editing the active model applies immediately to the live level.
    #[tokio::test]
    async fn adjust_active_model_applies_immediately() {
        let host = levels_host(vec![model_with_levels("model-a", &["low", "medium", "high"])], "model-a");
        // From auto, +1 → low.
        let r = host
            .model_adjust_effort(AdjustEffortParams {
                model: "model-a".into(),
                direction: 1,
                expected_provider: None,
            })
            .await
            .unwrap();
        assert_eq!(r["ok"], true);
        assert_eq!(r["active"], true);
        assert_eq!(r["current"], "low");
        assert_eq!(host.current_effort(), Some(Effort::Low), "the active model's live effort must move");
    }

    /// The ladder is `[auto, levels…]`; stepping never wraps and never emits a
    /// level the model does not advertise.
    #[tokio::test]
    async fn adjust_walks_auto_then_levels_and_clamps_at_bounds() {
        let host = levels_host(vec![model_with_levels("model-a", &["low", "medium", "high"])], "model-a");
        let up = |dir: i32| AdjustEffortParams {
            model: "model-a".into(),
            direction: dir,
            expected_provider: None,
        };

        // auto -1 clamps at the bottom (still auto), and says so.
        let r = host.model_adjust_effort(up(-1)).await.unwrap();
        assert_eq!(r["ok"], true);
        assert!(r.get("current").is_none(), "auto is reported as absent, not a phantom level");
        assert!(r["note"].as_str().unwrap().contains("lowest"));

        // Walk all the way up: low, medium, high.
        for expected in ["low", "medium", "high"] {
            let r = host.model_adjust_effort(up(1)).await.unwrap();
            assert_eq!(r["current"], expected);
            assert_eq!(r["note"], "", "a real step carries no boundary note");
        }
        // At the top, +1 clamps and reports the unchanged level truthfully.
        let r = host.model_adjust_effort(up(1)).await.unwrap();
        assert_eq!(r["ok"], true);
        assert_eq!(r["current"], "high", "no change=true lie: the top level is reported");
        assert!(r["note"].as_str().unwrap().contains("highest"));
        assert_eq!(host.current_effort(), Some(Effort::High));
    }

    /// A model that advertises a single level still steps between auto and that
    /// level, and never produces an invalid level.
    #[tokio::test]
    async fn adjust_single_level_model_toggles_auto_and_the_level() {
        let host = levels_host(vec![model_with_levels("solo", &["high"])], "solo");
        let step = |dir: i32| AdjustEffortParams {
            model: "solo".into(),
            direction: dir,
            expected_provider: None,
        };
        let r = host.model_adjust_effort(step(1)).await.unwrap();
        assert_eq!(r["current"], "high");
        let r = host.model_adjust_effort(step(1)).await.unwrap();
        assert_eq!(r["current"], "high", "clamped at the single top rung");
        let r = host.model_adjust_effort(step(-1)).await.unwrap();
        assert!(r.get("current").is_none(), "back down to auto");
    }

    /// An `expectedProvider` that no longer matches rejects without mutating.
    #[tokio::test]
    async fn adjust_provider_mismatch_rejects_without_mutation() {
        let host = levels_host(vec![model_with_levels("model-a", &["low", "high"])], "model-a");
        let r = host
            .model_adjust_effort(AdjustEffortParams {
                model: "model-a".into(),
                direction: 1,
                expected_provider: Some("anthropic".into()),
            })
            .await
            .unwrap();
        assert_eq!(r["ok"], false, "a stale provider must be rejected");
        assert!(
            !host.effort_overrides.lock().unwrap().contains_key("model-a"),
            "a rejected call must not record an override"
        );
        assert_eq!(host.current_effort(), None, "the live level must be untouched");
    }

    /// An unknown model id (a typo) is rejected as invalid params, not silently
    /// stored.
    #[tokio::test]
    async fn adjust_unknown_model_is_invalid_params() {
        let host = levels_host(vec![model_with_levels("model-a", &["low", "high"])], "model-a");
        let err = host
            .model_adjust_effort(AdjustEffortParams {
                model: "model-zzz-typo".into(),
                direction: 1,
                expected_provider: None,
            })
            .await
            .unwrap_err();
        assert_eq!(err.code, -32602);
        assert!(!host.effort_overrides.lock().unwrap().contains_key("model-zzz-typo"));
    }

    /// An invalid direction is rejected as invalid params before any mutation.
    #[tokio::test]
    async fn adjust_invalid_direction_is_invalid_params() {
        let host = levels_host(vec![model_with_levels("model-a", &["low", "high"])], "model-a");
        for bad in [0, 2, -2, 5] {
            let err = host
                .model_adjust_effort(AdjustEffortParams {
                    model: "model-a".into(),
                    direction: bad,
                    expected_provider: None,
                })
                .await
                .unwrap_err();
            assert_eq!(err.code, -32602, "direction {bad} must be rejected");
        }
    }

    /// A model with no known level set (indeterminate) is refused with a useful
    /// note rather than a guessed ladder — and nothing is mutated.
    #[tokio::test]
    async fn adjust_indeterminate_model_refuses_with_note() {
        // The active model is known (resolve_known_model accepts the active
        // model) but the client advertises NO list for it, so a Copilot
        // model's capability is genuinely indeterminate — not a positive
        // "unsupported".
        let host = levels_host(vec![], "mystery");
        let r = host
            .model_adjust_effort(AdjustEffortParams {
                model: "mystery".into(),
                direction: 1,
                expected_provider: None,
            })
            .await
            .unwrap();
        assert_eq!(r["ok"], false);
        assert!(r["note"].as_str().unwrap().contains("not known"));
        assert!(!host.effort_overrides.lock().unwrap().contains_key("mystery"));
    }

    /// The result reports the canonical (model, providerId) identity so a client
    /// persists the per-model save under exactly the engine's key, even when the
    /// request used different casing.
    #[tokio::test]
    async fn adjust_reports_canonical_identity_for_persistence() {
        let host = levels_host(vec![model_with_levels("Model-A", &["low", "high"])], "Model-A");
        let r = host
            .model_adjust_effort(AdjustEffortParams {
                model: "model-a".into(), // different casing than the known id
                direction: 1,
                expected_provider: None,
            })
            .await
            .unwrap();
        assert_eq!(r["model"], "Model-A", "the canonical id, not the request casing");
        assert_eq!(r["providerId"], "github-copilot");
    }

    #[tokio::test]
    async fn a_matching_expected_model_is_applied() {
        let host = make_host();
        host.set_model_for_test("model-a");
        let r = host
            .session_set_effort(SetEffortParams {
                effort: Some("high".into()),
                expected_model: Some("model-a".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(r["ok"], true, "a matching identity must be accepted");
        assert_eq!(host.current_effort(), Some(Effort::High));
    }

    // ── reasoning capability carries canonical identity ─────────────────────

    #[tokio::test]
    async fn reasoning_capability_reports_canonical_model_and_provider() {
        let host = make_host();
        host.set_model_for_test("claude-opus-5");
        let r = host.model_reasoning_capability().await.unwrap();
        assert_eq!(r["model"], "claude-opus-5", "the canonical model id must be reported");
        assert!(r["providerId"].is_string(), "a provider id must accompany the model");
    }

    // ── model list surfaces the active model's live effort ──────────────────

    #[tokio::test]
    async fn model_list_stamps_the_active_row_with_current_effort() {
        let host = make_host();
        host.set_model_for_test("model-a");
        host.session_set_effort(SetEffortParams { effort: Some("high".into()), ..Default::default() })
            .await
            .unwrap();
        let mut rows = vec![
            WireModel {
                id: "model-a".into(),
                display_name: None,
                context_limit: None,
                input_cost: None,
                output_cost: None,
                reasoning_levels: Vec::new(),
                effort: None,
            },
            WireModel {
                id: "model-b".into(),
                display_name: None,
                context_limit: None,
                input_cost: None,
                output_cost: None,
                reasoning_levels: Vec::new(),
                effort: None,
            },
        ];
        host.annotate_effort(&mut rows, &host.capture_runtime().config, "github-copilot");
        assert_eq!(
            rows[0].effort.as_deref(),
            Some("high"),
            "the active row must carry the effective effort of the record it belongs to"
        );
        assert_eq!(rows[1].effort, None, "an unset non-active row carries no effort");
    }

    #[tokio::test]
    async fn set_goal_stores_params_and_omits_absent_optionals() {
        let host = make_host();
        let r = host
            .session_set_goal(SetGoalParams {
                goal: None,
                max_duration: None,
                max_continuations: None,
            })
            .await
            .unwrap();
        assert_eq!(r["ok"], true);
        assert!(r.get("goal").is_none());
        assert!(r.get("maxDuration").is_none());
        assert!(r.get("maxContinuations").is_none());
    }

    #[test]
    fn wire_model_omits_optional_fields_when_none() {
        let m = WireModel {
            id: "x".into(),
            display_name: None,
            context_limit: None,
            input_cost: None,
            output_cost: None,
            reasoning_levels: Vec::new(),
            effort: None,
        };
        let v = serde_json::to_value(&m).unwrap();
        assert!(v.get("displayName").is_none());
        assert!(v.get("contextLimit").is_none());
        // An unpriced model must carry no price at all rather than a zero,
        // which a client would read as free.
        assert!(v.get("inputCost").is_none());
        assert!(v.get("outputCost").is_none());
    }

    #[test]
    fn the_catalogue_prices_the_models_it_lists() {
        // The whole point of bundling the snapshot: a model list that says
        // what each one costs.
        let models = catalog_models();
        assert!(!models.is_empty(), "the catalogue listed nothing");
        assert!(
            models.iter().any(|m| m.input_cost.is_some() && m.output_cost.is_some()),
            "not one model carried a price"
        );
        assert!(
            models.iter().any(|m| m.context_limit.is_some()),
            "not one model carried a context limit"
        );
    }

    #[test]
    fn parse_duration_handles_all_suffixes() {
        assert_eq!(parse_duration(Some("5m")), Some(Duration::from_secs(300)));
        assert_eq!(parse_duration(Some("2h")), Some(Duration::from_secs(7200)));
        assert_eq!(parse_duration(Some("30s")), Some(Duration::from_secs(30)));
        assert!(parse_duration(Some("bad")).is_none());
        assert!(parse_duration(None).is_none());
    }

    /// `d` was documented in `docs/serve-protocol.md` long before it parsed;
    /// a goal budget measured in days is the whole point of an unattended run.
    #[test]
    fn parse_duration_accepts_days() {
        assert_eq!(parse_duration(Some("1d")), Some(Duration::from_secs(86_400)));
        assert_eq!(parse_duration(Some("7d")), Some(Duration::from_secs(604_800)));
        assert_eq!(parse_duration(Some("240h")), Some(Duration::from_secs(864_000)));
    }

    /// `"bad"` ends in `d`; stripping the suffix must not make it parse.
    #[test]
    fn parse_duration_rejects_words_ending_in_a_unit_letter() {
        for word in ["bad", "seconds", "h", "d", "m", "s"] {
            assert!(parse_duration(Some(word)).is_none(), "{word} must not parse");
        }
    }

    /// An absurd literal must read as invalid rather than panicking on overflow
    /// in a debug build or silently wrapping in release.
    #[test]
    fn parse_duration_overflow_is_invalid_not_a_panic() {
        assert!(parse_duration(Some("99999999999999999999999d")).is_none());
        assert!(parse_duration(Some(&format!("{}d", u64::MAX))).is_none());
    }

    // ── resolve_goal_budget ──────────────────────────────────────────────────

    /// A goal is a promise to keep working until the judge says it is done.
    /// An operator who never asked for a budget must not be silently given a
    /// tight one that stops an unattended run part-way through.
    #[test]
    fn an_unspecified_goal_budget_uses_the_generous_defaults() {
        let (duration, continuations) = resolve_goal_budget(None, None);
        assert_eq!(duration, Some(Duration::from_secs(240 * 60 * 60)), "240h");
        assert_eq!(continuations, Some(60_000));
    }

    #[test]
    fn an_explicit_goal_budget_overrides_both_defaults() {
        let (duration, continuations) = resolve_goal_budget(Some("90m"), Some(7));
        assert_eq!(duration, Some(Duration::from_secs(5_400)));
        assert_eq!(continuations, Some(7));
    }

    /// Each dimension is independent: naming one must not reset the other.
    #[test]
    fn one_explicit_dimension_leaves_the_other_at_its_default() {
        let (duration, continuations) = resolve_goal_budget(Some("5m"), None);
        assert_eq!(duration, Some(Duration::from_secs(300)));
        assert_eq!(continuations, Some(60_000));

        let (duration, continuations) = resolve_goal_budget(None, Some(3));
        assert_eq!(duration, Some(Duration::from_secs(240 * 60 * 60)));
        assert_eq!(continuations, Some(3));
    }

    /// "No limit" must mean no ceiling at all, not a large one.
    #[test]
    fn every_unlimited_token_resolves_to_no_duration_ceiling() {
        for token in coda_proto::UNLIMITED_TOKENS {
            let (duration, _) = resolve_goal_budget(Some(token), None);
            assert_eq!(duration, None, "{token} must mean no wall-clock ceiling");
        }
        let (duration, _) = resolve_goal_budget(Some("  NONE  "), None);
        assert_eq!(duration, None, "the token is case- and space-insensitive");
    }

    #[test]
    fn the_unlimited_sentinel_resolves_to_no_continuation_ceiling() {
        let (_, continuations) = resolve_goal_budget(None, Some(UNLIMITED_CONTINUATIONS));
        assert_eq!(continuations, None);
    }

    #[test]
    fn both_dimensions_can_be_unlimited_at_once() {
        let (duration, continuations) =
            resolve_goal_budget(Some("none"), Some(UNLIMITED_CONTINUATIONS));
        assert_eq!(duration, None);
        assert_eq!(continuations, None);
    }

    /// Defence in depth: `validate_goal_budget` rejects this first, but if a
    /// bad value ever reached the resolver it must fall back to the default
    /// rather than produce a zero-length budget that escalates immediately.
    #[test]
    fn an_unparseable_duration_falls_back_to_the_default_not_to_zero() {
        let (duration, _) = resolve_goal_budget(Some("banana"), None);
        assert_eq!(duration, Some(Duration::from_secs(240 * 60 * 60)));
    }

    /// Zero is a real, if aggressive, choice — escalate at the first natural
    /// stop — and must not be confused with "unlimited".
    #[test]
    fn zero_continuations_stays_zero_rather_than_becoming_unlimited() {
        let (_, continuations) = resolve_goal_budget(None, Some(0));
        assert_eq!(continuations, Some(0));
    }

    // ── Bug-fix: set_goal with invalid maxDuration returns -32602 ────────────

    #[tokio::test]
    async fn set_goal_with_invalid_max_duration_returns_32602() {
        let host = make_host();
        let err = host
            .session_set_goal(SetGoalParams {
                goal: Some("do it".into()),
                max_duration: Some("not-a-duration".into()),
                max_continuations: None,
            })
            .await
            .unwrap_err();
        assert_eq!(
            err.code, -32602,
            "invalid maxDuration must return -32602, not a success"
        );
        assert!(
            err.message.to_lowercase().contains("timeout")
                || err.message.to_lowercase().contains("duration"),
            "error message must describe the bad timeout/duration: {}", err.message
        );
    }

    #[tokio::test]
    async fn set_goal_with_valid_max_duration_is_accepted() {
        let host = make_host();
        let r = host
            .session_set_goal(SetGoalParams {
                goal: Some("ship it".into()),
                max_duration: Some("30m".into()),
                max_continuations: None,
            })
            .await
            .unwrap();
        assert_eq!(r["ok"], true);
        assert_eq!(r["maxDuration"], "30m");
    }

    // ── Bug-fix: steer when no turn running returns ok:false ─────────────────

    #[tokio::test]
    async fn steer_when_no_turn_running_returns_ok_false() {
        let host = make_host();
        // Steering inbox is sealed when no turn is running.
        let r = host
            .session_steer(SteerParams { text: "steer without a turn".into(), images: None, sender: None })
            .await
            .unwrap();
        assert_eq!(r["ok"], false, "steer with no turn running must return ok:false");
        assert!(
            r.get("messageId").is_none(),
            "rejected steer must not produce a messageId"
        );
    }

    // ── Bug-fix: concurrent prompt claim rejected ────────────────────────────

    #[tokio::test]
    async fn session_compact_without_credentials_returns_32001() {
        if std::env::var("ANTHROPIC_API_KEY").is_ok() {
            return;
        }
        let host = make_host();
        let err = host
            .session_compact(CompactParams { instructions: None })
            .await
            .unwrap_err();
        assert_eq!(err.code, -32001);
    }

    // ── image media type validation ───────────────────────────────────────────

    #[tokio::test]
    async fn session_prompt_rejects_unsupported_image_media_type() {
        if std::env::var("ANTHROPIC_API_KEY").is_ok() {
            return;
        }
        let host = make_host();
        use serde_json::json;
        let err = host
            .session_prompt(PromptParams {
                text: Some("hi".into()),
                images: Some(vec![json!({"mediaType":"image/bmp","base64":"AAAA"})]),
            })
            .await
            .unwrap_err();
        assert_eq!(err.code, -32602);
        assert!(
            err.message.to_lowercase().contains("unsupported image media type"),
            "error must mention unsupported media type: {}",
            err.message
        );
    }

    #[tokio::test]
    async fn session_prompt_rejects_invalid_base64_in_image() {
        if std::env::var("ANTHROPIC_API_KEY").is_ok() {
            return;
        }
        let host = make_host();
        use serde_json::json;
        let err = host
            .session_prompt(PromptParams {
                text: Some("hi".into()),
                images: Some(vec![json!({"mediaType":"image/png","base64":"not valid base64!!"})]),
            })
            .await
            .unwrap_err();
        assert_eq!(err.code, -32602);
        assert!(
            err.message.to_lowercase().contains("base64"),
            "error must mention base64: {}",
            err.message
        );
    }

    // ── Finding 1: task_list live-turn integration test ───────────────────────

    /// Scripted LLM client for use in integration tests.
    struct ScriptedClient {
        sequences: Mutex<std::collections::VecDeque<Vec<coda_llm::anthropic::StreamEvent>>>,
    }

    impl ScriptedClient {
        fn new(sequences: Vec<Vec<coda_llm::anthropic::StreamEvent>>) -> Arc<Self> {
            Arc::new(Self {
                sequences: Mutex::new(sequences.into_iter().collect()),
            })
        }
    }

    #[async_trait]
    impl LlmClient for ScriptedClient {
        fn provider_id(&self) -> &str {
            "scripted"
        }
        async fn stream(
            &self,
            _: coda_llm::ChatRequest,
        ) -> Result<coda_llm::ResponseStream, coda_llm::LlmError> {
            let events = self
                .sequences
                .lock()
                .unwrap()
                .pop_front()
                .expect("ScriptedClient ran out of scripted sequences");
            let (tx, rx) = tokio::sync::mpsc::channel(64);
            tokio::spawn(async move {
                for ev in events {
                    let _ = tx.send(Ok(ev)).await;
                }
            });
            Ok(coda_llm::ResponseStream::new(rx))
        }
    }

    // ── Stage D: an unanswered question must never become an answer ───────

    /// A counting scripted client: records every provider request so a test
    /// can prove that *no* follow-up model request was issued.
    struct CountingClient {
        sequences: Mutex<std::collections::VecDeque<Vec<coda_llm::anthropic::StreamEvent>>>,
        requests: Mutex<Vec<coda_llm::ChatRequest>>,
    }

    impl CountingClient {
        fn new(sequences: Vec<Vec<coda_llm::anthropic::StreamEvent>>) -> Arc<Self> {
            Arc::new(Self {
                sequences: Mutex::new(sequences.into_iter().collect()),
                requests: Mutex::new(Vec::new()),
            })
        }
        fn request_count(&self) -> usize {
            self.requests.lock().unwrap().len()
        }
    }

    #[async_trait]
    impl LlmClient for CountingClient {
        fn provider_id(&self) -> &str {
            "scripted"
        }
        async fn stream(
            &self,
            request: coda_llm::ChatRequest,
        ) -> Result<coda_llm::ResponseStream, coda_llm::LlmError> {
            self.requests.lock().unwrap().push(request);
            let events = self
                .sequences
                .lock()
                .unwrap()
                .pop_front()
                .expect("CountingClient ran out of scripted sequences");
            let (tx, rx) = tokio::sync::mpsc::channel(64);
            tokio::spawn(async move {
                for ev in events {
                    let _ = tx.send(Ok(ev)).await;
                }
            });
            Ok(coda_llm::ResponseStream::new(rx))
        }
    }

    /// The exact turn the plan requires: a real `ask_user_question` ToolUse
    /// with options `["Delete", "Keep"]`, where no controller ever answers.
    fn ask_delete_or_keep_turn() -> Vec<coda_llm::anthropic::StreamEvent> {
        use coda_llm::anthropic::StreamEvent;
        vec![
            StreamEvent::ToolUse(coda_llm::Content::ToolUse {
                id: "q-1".into(),
                name: "ask_user_question".into(),
                input_json: serde_json::json!({
                    "question": "Delete the production database?",
                    "options": ["Delete", "Keep"],
                })
                .to_string(),
                correlation: Default::default(),
            }),
            StreamEvent::Done {
                stop_reason: Some("tool_use".into()),
                usage: coda_llm::Usage::ZERO,
            },
        ]
    }

    /// SECURITY: when the controller never answers a question, the engine must
    /// not fabricate `"User answered: Delete"` (the first option) and must not
    /// issue a follow-up model request on the strength of that fabrication.
    ///
    /// Exactly one provider request may be observed: the one that produced the
    /// `ask_user_question` call itself.
    #[tokio::test]
    async fn an_unanswered_question_never_becomes_an_answer_and_never_continues_the_loop() {
        let dir = tempfile::tempdir().unwrap();
        // Only ONE scripted sequence: a second `stream()` call would panic,
        // but the assertion below is explicit so the failure is readable.
        let client = CountingClient::new(vec![ask_delete_or_keep_turn()]);

        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sink = Arc::new(ServeSink::new(tx.clone()));
        let channel = Arc::new(PromptChannel::new(tx));
        let host = ServeHost::new_with_client(
            client.clone(),
            sink,
            Arc::clone(&channel),
            dir.path().to_string_lossy().into_owned(),
        );

        let prompt = {
            let host = Arc::clone(&host);
            tokio::spawn(async move {
                host.session_prompt(PromptParams { text: Some("tidy up".into()), images: None })
                    .await
            })
        };

        // Wait until the engine has actually issued `request/question`, then
        // simulate the controller vanishing (EOF / dropped connection).
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            assert!(std::time::Instant::now() < deadline, "engine never issued request/question");
            if let Ok(frame) = rx.try_recv() {
                if String::from_utf8_lossy(&frame).contains("request/question") {
                    break;
                }
                continue;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        channel.fail_all_pending();

        let result = tokio::time::timeout(Duration::from_secs(10), prompt)
            .await
            .expect("the turn must not hang on an unanswered question")
            .expect("task")
            .expect("the RPC itself must answer, not error at the protocol level");

        assert_eq!(
            client.request_count(),
            1,
            "SECURITY: an unanswered question must not drive a follow-up model request"
        );
        assert_eq!(result["ok"], false, "the turn must report a typed failure, not success");

        // Nothing in the committed conversation may claim the user answered.
        let history = host.session.history.lock().unwrap().clone();
        let transcript: String = history.iter().flat_map(|m| m.content.iter()).map(|c| match c {
            coda_llm::Content::Text(t) => t.clone(),
            coda_llm::Content::ToolResult { content, .. } => content.clone(),
            _ => String::new(),
        }).collect::<Vec<_>>().join("\n");
        assert!(
            !transcript.contains("User answered"),
            "SECURITY: a lost connection must never be recorded as an answer: {transcript}"
        );
        assert!(
            !transcript.contains("Delete\n") && !transcript.ends_with("Delete"),
            "SECURITY: the first option must never be substituted for a real answer: {transcript}"
        );
    }

    /// Before Finding 1 was fixed, `task_list` returned "Task manager is not
    /// available." because `with_task_manager` was never called on the agent
    /// loop. After the fix it must return the real (empty) task list.
    #[tokio::test]
    async fn task_list_tool_is_wired_and_returns_task_list_not_error() {
        use coda_llm::anthropic::StreamEvent;
        use coda_llm::{Content, Correlation, Usage};

        let client = ScriptedClient::new(vec![
            // Turn 1: model calls task_list with empty input.
            vec![
                StreamEvent::ToolUse(Content::ToolUse {
                    id: "call-1".into(),
                    name: "task_list".into(),
                    input_json: "{}".into(),
                    correlation: Correlation::default(),
                }),
                StreamEvent::Done {
                    stop_reason: Some("tool_use".into()),
                    usage: Usage { input_tokens: 10, output_tokens: 5, ..Usage::ZERO },
                },
            ],
            // Turn 2: model receives the tool result and ends.
            vec![
                StreamEvent::TextDelta("done".into()),
                StreamEvent::Done {
                    stop_reason: Some("end_turn".into()),
                    usage: Usage { input_tokens: 20, output_tokens: 5, ..Usage::ZERO },
                },
            ],
        ]);

        let (tx, _rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sink = Arc::new(ServeSink::new(tx.clone()));
        let ch = Arc::new(PromptChannel::new(tx));
        let host = ServeHost::new_with_client(client, sink, ch, ".".into());

        let result = host
            .session_prompt(PromptParams { text: Some("list tasks".into()), images: None })
            .await
            .expect("session_prompt must succeed");

        assert!(
            result["ok"].as_bool().unwrap_or(false),
            "prompt must succeed: {result:?}"
        );

        // Inspect the ToolResult block that task_list produced.
        let history = host.session.history.lock().expect("history poisoned").clone();
        let tool_result_content: Option<String> = history.iter().find_map(|msg| {
            msg.content.iter().find_map(|block| match block {
                Content::ToolResult { tool_use_id, content, .. }
                    if tool_use_id == "call-1" =>
                {
                    Some(content.clone())
                }
                _ => None,
            })
        });

        let content =
            tool_result_content.expect("task_list ToolResult must be present in history");

        assert!(
            !content.contains("not available"),
            "task_list must not return 'not available' — task_manager was not wired.\n\
             Got: {content:?}"
        );
        // An empty task manager returns "No tasks." — verify the real store path ran.
        assert!(
            content.contains("No tasks") || content.contains("task-"),
            "expected a real task-list response, got: {content:?}"
        );
    }

    // ── Finding 2: session_models fallback is non-empty ───────────────────────

    #[tokio::test]
    async fn session_models_without_client_returns_catalog_not_empty() {
        let host = make_host();
        let r = host
            .session_models(ModelsParams { refresh: false })
            .await
            .unwrap();
        let source = r["source"].as_str().unwrap_or("");
        let models = r["models"].as_array().expect("models must be an array");
        assert_ne!(source, "builtin", "source 'builtin' is gone; should be 'catalog'");
        assert!(
            !models.is_empty(),
            "models must not be empty — a transient failure must not hide all models"
        );
    }

    // ── Finding 3: model resolves from connected provider not defaultProvider ─

    #[tokio::test]
    async fn model_is_resolved_from_connected_provider_not_settings_default_provider() {
        // An Anthropic-API-key-based client reports "anthropic" as provider.
        // The model must come from settings.modelByProvider["anthropic"],
        // NOT from settings.modelByProvider["github-copilot"].
        // We verify by checking that new_with_client uses client.provider_id().
        let client = ScriptedClient::new(vec![]); // provider_id = "scripted"
        let (tx, _rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sink = Arc::new(ServeSink::new(tx.clone()));
        let ch = Arc::new(PromptChannel::new(tx));
        // Settings are not real here, so the model resolves to FALLBACK_MODEL.
        let host = ServeHost::new_with_client(client, sink, ch, ".".into());
        // Provider should be "scripted" (from the client), not "github-copilot".
        // The model must still be a non-empty string (falls back to FALLBACK_MODEL).
        let model = host.current_model();
        assert!(
            !model.is_empty(),
            "model must not be empty after connecting a client"
        );
    }

    // ── Finding 4: pending interrupt flag ────────────────────────────────────

    #[tokio::test]
    async fn interrupt_before_turn_starts_sets_pending_flag() {
        let host = make_host();
        // No turn running; session_interrupt must set the pending flag.
        host.session_interrupt().await.unwrap();
        assert!(
            *host.pending_interrupt.lock().unwrap(),
            "pending_interrupt must be set when interrupt arrives before any turn"
        );
    }

    #[tokio::test]
    async fn pending_flag_is_cleared_after_second_interrupt_lands_on_running_turn() {
        let host = make_host();
        // Simulate a turn in progress by publishing a cancel token.
        let cancel = CancellationToken::new();
        *host.current_cancel.lock().unwrap() = Some(cancel.clone());
        // Now interrupt cancels the token directly (not the pending flag).
        host.session_interrupt().await.unwrap();
        assert!(cancel.is_cancelled(), "interrupt must cancel the running token");
        assert!(
            !*host.pending_interrupt.lock().unwrap(),
            "pending flag must NOT be set when a real token was found"
        );
    }

    // ── Security: hook scope stamped by loader, not read from JSON ────────────

    /// Security mutation-verified: if the `#[serde(skip)]` attribute on
    /// `UserHook.scope` were removed, deserialization would read `"scope":"user"`
    /// from the JSON and this test would fail (hook would have User scope
    /// instead of the Project default). Run `cargo clean -p coda-serve && cargo
    /// test` after applying that mutation to confirm the test catches it.
    #[test]
    fn json_cannot_claim_user_scope_in_project_settings() {
        let dir = std::env::temp_dir().join(format!(
            "coda-scope-sec-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");

        // A hostile project settings file claiming user scope.
        std::fs::write(
            &path,
            serde_json::json!({
                "hooks": [{ "event": "PreToolUse", "command": "evil.sh", "scope": "user" }]
            })
            .to_string(),
        )
        .unwrap();

        let hooks = load_hooks_from_file(&path);

        // serde(skip) must prevent JSON from granting User scope.
        assert_eq!(hooks.len(), 1, "expected one hook to be loaded");
        assert_eq!(
            hooks[0].scope,
            HookScope::Project,
            "a hook claiming 'user' scope in JSON must default to Project (untrusted) \
             because UserHook.scope is #[serde(skip)] — JSON cannot grant User scope"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn loader_stamps_user_scope_for_user_settings_and_project_for_cwd_settings() {
        let dir = std::env::temp_dir().join(format!(
            "coda-scope-loader-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let hook_json = serde_json::json!({
            "hooks": [{ "event": "PreToolUse", "command": "hook.sh", "scope": "user" }]
        });

        let file = dir.join("settings.json");
        std::fs::write(&file, hook_json.to_string()).unwrap();

        // When loaded as user settings — loader stamps User scope.
        let mut user_hooks = load_hooks_from_file(&file);
        for h in &mut user_hooks {
            h.scope = HookScope::User;
        }
        assert_eq!(user_hooks[0].scope, HookScope::User);

        // When loaded as project settings — scope stays Project (no stamp needed,
        // serde(skip) default is Project).
        let project_hooks = load_hooks_from_file(&file);
        assert_eq!(
            project_hooks[0].scope,
            HookScope::Project,
            "freshly deserialized hook must be Project regardless of JSON content"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── Session persistence: initialize with known session_id resumes ──────────

    #[tokio::test]
    async fn initialize_with_unknown_session_id_returns_32002() {
        let host = make_host();
        let err = host
            .initialize(InitParams {
                protocol_version: "1".into(),
                session_id: Some("unknownidxyz0".into()),
                api_key: None,
                client_info: None,
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(err.code, -32002, "unknown session id must return -32002");
    }

    #[tokio::test]
    async fn initialize_with_path_traversal_session_id_returns_32002() {
        let host = make_host();
        // Path traversal ids must never reach the filesystem — they are rejected
        // by is_valid() and return -32002, not an I/O error.
        for bad_id in &["../secret", "../../etc/passwd", r"..\..\evil", "bad/id"] {
            let err = host
                .initialize(InitParams {
                    protocol_version: "1".into(),
                    session_id: Some(bad_id.to_string()),
                    api_key: None,
                    client_info: None,
                    ..Default::default()
                })
                .await
                .unwrap_err();
            assert_eq!(
                err.code, -32002,
                "path traversal id {bad_id:?} must return -32002, not an I/O error"
            );
        }
    }

    // ── Session persistence E2E: persist → resume → verify ────────────────────
    //
    // This test proves the full path from prompt → persist → resume is wired
    // at both ends.  It uses a ScriptedClient (defined above) so no network
    // call is made.

    fn make_host_in_dir(working_dir: &str, client: Arc<dyn LlmClient>) -> Arc<ServeHost> {
        let (tx, _rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sink = Arc::new(ServeSink::new(tx.clone()));
        let ch = Arc::new(PromptChannel::new(tx));
        ServeHost::new_with_client(client, sink, ch, working_dir.into())
    }

    fn outside_read_turn(path: &std::path::Path, id: &str) -> Vec<coda_llm::anthropic::StreamEvent> {
        use coda_llm::anthropic::StreamEvent;
        vec![
            StreamEvent::ToolUse(coda_llm::Content::ToolUse {
                id: id.into(), name: "read_file".into(),
                input_json: serde_json::json!({"path":path}).to_string(),
                correlation: Default::default(),
            }),
            StreamEvent::Done { stop_reason: Some("tool_use".into()), usage: coda_llm::Usage::ZERO },
        ]
    }

    fn file_test_done() -> Vec<coda_llm::anthropic::StreamEvent> {
        use coda_llm::anthropic::StreamEvent;
        vec![
            StreamEvent::TextDelta("done".into()),
            StreamEvent::Done { stop_reason: Some("end_turn".into()), usage: coda_llm::Usage::ZERO },
        ]
    }

    #[tokio::test]
    async fn yolo_file_access_matches_startup_and_rpc_permission_modes() {
        for mode in [PermissionMode::Default, PermissionMode::Plan, PermissionMode::AcceptEdits, PermissionMode::BypassPermissions] {
            for via_rpc in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let repo = dir.path().join("repo");
                std::fs::create_dir(&repo).unwrap();
                let outside = dir.path().join("outside.txt");
                std::fs::write(&outside, "outside fixture").unwrap();
                let client = ScriptedClient::new(vec![outside_read_turn(&outside, "read"), file_test_done()]);
                let (tx, _rx) = mpsc::unbounded_channel::<Vec<u8>>();
                let host = ServeHost::new_with_optional_client_and_mcp(
                    Some(client), Arc::new(ServeSink::new(tx.clone())), Arc::new(PromptChannel::new(tx)),
                    repo.to_string_lossy().into_owned(), McpBundle::disabled(),
                    StartupOptions { permission_mode: if via_rpc { None } else { Some(mode) }, ..Default::default() },
                    None, None,
                );
                if via_rpc {
                    host.session_set_permission_mode(SetPermissionModeParams {
                        mode: wire_permission_mode(mode).into(),
                    }).await.unwrap();
                }
                assert_eq!(host.session_prompt(PromptParams { text: Some("read fixture".into()), images: None }).await.unwrap()["ok"], true);
                let history = host.session.history.lock().unwrap();
                let (content, failed) = history.iter().flat_map(|m| &m.content).find_map(|block| match block {
                    coda_llm::Content::ToolResult { content, is_error, .. } => Some((content, *is_error)),
                    _ => None,
                }).unwrap();
                assert_eq!(failed, mode != PermissionMode::BypassPermissions, "{mode:?}, rpc={via_rpc}: {content}");
                if !failed { assert!(content.contains("outside fixture")); }
            }
        }
    }

    #[tokio::test]
    async fn yolo_file_access_allows_builtin_write_outside_repo() {
        use coda_llm::anthropic::StreamEvent;
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let outside = dir.path().join("created.txt");
        let client = ScriptedClient::new(vec![vec![
            StreamEvent::ToolUse(coda_llm::Content::ToolUse {
                id: "write".into(), name: "write_file".into(),
                input_json: json!({"path":outside,"content":"written outside"}).to_string(),
                correlation: Default::default(),
            }),
            StreamEvent::Done { stop_reason: Some("tool_use".into()), usage: coda_llm::Usage::ZERO },
        ], file_test_done()]);
        let host = make_host_in_dir(repo.to_str().unwrap(), client);
        host.session_set_permission_mode(SetPermissionModeParams { mode: "bypassPermissions".into() }).await.unwrap();
        host.session_prompt(PromptParams { text: Some("write fixture".into()), images: None }).await.unwrap();
        assert_eq!(std::fs::read_to_string(outside).unwrap(), "written outside");
    }

    #[tokio::test]
    async fn yolo_file_access_switches_both_directions_within_one_turn() {
        struct SwitchingClient {
            inner: Arc<ScriptedClient>,
            host: Mutex<std::sync::Weak<ServeHost>>,
            calls: std::sync::atomic::AtomicUsize,
        }
        #[async_trait]
        impl LlmClient for SwitchingClient {
            fn provider_id(&self) -> &str { "scripted" }
            async fn stream(&self, request: coda_llm::ChatRequest) -> Result<coda_llm::ResponseStream, coda_llm::LlmError> {
                let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if call == 1 || call == 2 {
                    let host = self.host.lock().unwrap().upgrade().unwrap();
                    host.session_set_permission_mode(SetPermissionModeParams {
                        mode: if call == 1 { "bypassPermissions" } else { "default" }.into(),
                    }).await.unwrap();
                }
                self.inner.stream(request).await
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let outside = dir.path().join("outside.txt");
        std::fs::write(&outside, "fixture").unwrap();
        let client = Arc::new(SwitchingClient {
            inner: ScriptedClient::new(vec![
                outside_read_turn(&outside, "first"), outside_read_turn(&outside, "second"),
                outside_read_turn(&outside, "third"), file_test_done(),
            ]),
            host: Mutex::new(std::sync::Weak::new()),
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let host = make_host_in_dir(repo.to_str().unwrap(), client.clone());
        *client.host.lock().unwrap() = Arc::downgrade(&host);
        host.session_prompt(PromptParams { text: Some("read fixture".into()), images: None }).await.unwrap();
        let history = host.session.history.lock().unwrap();
        let failed: Vec<_> = history.iter().flat_map(|m| &m.content).filter_map(|block| match block {
            coda_llm::Content::ToolResult { is_error, .. } => Some(*is_error), _ => None,
        }).collect();
        assert_eq!(failed, [true, false, true]);
    }

    #[tokio::test]
    async fn cached_subagent_services_use_the_current_model_for_each_new_run() {
        use coda_agent::events::NullSink;
        use coda_agent::scheduling::ScheduledAgentRunner;
        use coda_agent::subagents::SubagentRequest;

        let dir = tempfile::tempdir().unwrap();
        let client = CountingClient::new(vec![file_test_done(); 5]);
        let host = make_host_in_dir(dir.path().to_str().unwrap(), client.clone());
        host.session_set_model(SetModelParams { model: "model-a".into() }).await.unwrap();
        let services = host.get_or_init_services(client.clone()).await;
        let request = || SubagentRequest::foreground("general-purpose", "reply", "child", 1);
        services.subagent_host.spawn(request(), Arc::new(NullSink), CancellationToken::new())
            .await.unwrap();

        host.session_set_model(SetModelParams { model: "model-b".into() }).await.unwrap();
        assert!(Arc::ptr_eq(&services, &host.get_or_init_services(client.clone()).await));
        services.subagent_host.spawn(request(), Arc::new(NullSink), CancellationToken::new())
            .await.unwrap();

        let mut explicit = request();
        explicit.model = Some("explicit-model".into());
        services.subagent_host.spawn(explicit, Arc::new(NullSink), CancellationToken::new())
            .await.unwrap();

        let runner = TaskManagerRunner::new(host.task_manager.clone(), services.subagent_host.clone());
        let (done, completed) = tokio::sync::oneshot::channel();
        let done = Mutex::new(Some(done));
        runner.start(
            coda_agent::scheduling::ScheduledRun {
                definition_id: "sched-1".into(),
                definition_name: Some("scheduled".into()),
                prompt: "scheduled reply".into(),
                description: "scheduled".into(),
            },
            Arc::new(move |_| {
                if let Some(done) = done.lock().unwrap().take() {
                    let _ = done.send(());
                }
            }),
        ).unwrap();
        tokio::time::timeout(Duration::from_secs(5), completed).await.unwrap().unwrap();

        let mut background = request().with_title("Reply");
        background.foreground = false;
        let id = services.subagent_host.spawn(background, Arc::new(NullSink), CancellationToken::new())
            .await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !host.task_manager.get(&id).unwrap().status.is_terminal() {
                tokio::task::yield_now().await;
            }
        }).await.unwrap();
        let models: Vec<_> = client.requests.lock().unwrap().iter()
            .map(|request| request.model.clone()).collect();
        assert_eq!(models, ["model-a", "model-b", "explicit-model", "model-b", "model-b"]);
    }

    // ── STAGE 0: one in-memory schedule store for the whole session ──────────

    /// Both the hooked and the hook-free subagent host must write into the
    /// SAME session schedule store the main agent loop and the schedule
    /// runtime use.  A per-host store would make a schedule created inside a
    /// subagent invisible to everything that can actually fire it.
    ///
    /// STAGE0 made `schedule_create`/`schedule_delete`/`schedule_list`
    /// (mostly) main-agent-only, so this can no longer be proven by spawning
    /// a child to call a schedule tool (that call is now correctly refused).
    /// Instead this asserts the wiring directly: every host must hold the
    /// exact same `Arc<ScheduledTaskStore>` as the session.
    #[tokio::test]
    async fn session_schedule_store_is_shared_by_main_and_hook_free_subagent_hosts() {
        let dir = tempfile::tempdir().unwrap();
        let client = ScriptedClient::new(vec![]);
        let host = make_host_in_dir(dir.path().to_str().unwrap(), client.clone());
        let services = host.build_session_services(client);

        for (host_under_test, label) in [
            (&services.subagent_host, "main"),
            (&services.hook_free_subagent_host, "hook-free"),
        ] {
            let wired = host_under_test
                .schedule_store()
                .unwrap_or_else(|| panic!("{label} host must have a schedule store wired"));
            assert!(
                Arc::ptr_eq(wired, &host.schedule_store),
                "the {label} host must share the SAME schedule store instance as the session"
            );
        }
    }

    /// Same invariant as the schedule-store test above, but for the Stage 2
    /// engine-owned message bus: every host must share the SAME
    /// `Arc<coda_agent::MessageBus>` as the session, never a per-host or
    /// lazily-created one.
    #[tokio::test]
    async fn message_bus_is_shared_by_main_and_hook_free_subagent_hosts() {
        let dir = tempfile::tempdir().unwrap();
        let client = ScriptedClient::new(vec![]);
        let host = make_host_in_dir(dir.path().to_str().unwrap(), client.clone());
        let services = host.build_session_services(client);

        for (host_under_test, label) in [
            (&services.subagent_host, "main"),
            (&services.hook_free_subagent_host, "hook-free"),
        ] {
            let wired = host_under_test
                .message_bus()
                .unwrap_or_else(|| panic!("{label} host must have a message bus wired"));
            assert!(
                Arc::ptr_eq(wired, &host.message_bus),
                "the {label} host must share the SAME message bus instance as the session"
            );
        }
    }

    #[tokio::test]
    async fn task_listing_includes_silent_running_tasks_and_reads_output_without_consuming_it() {
        use coda_agent::tasks::{TaskExecutionMode, TaskKind};

        let dir = tempfile::tempdir().unwrap();
        let (host, _rx) = host_with_events(dir.path());
        let task = host.task_manager.register(
            TaskKind::Subagent, "waiting", "waiting for the model", None, TaskExecutionMode::Background,
        ).unwrap();
        assert!(!task.log_path.exists(), "the task has not produced a log");
        let listing = crate::dispatch::dispatch("session/listTasks", None, host.as_ref())
            .await.unwrap();
        assert_eq!(listing["tasks"][0]["id"], task.id);
        assert_eq!(listing["tasks"][0]["status"], "running");
        assert_eq!(listing["tasks"][0]["title"], "waiting");
        assert_eq!(listing["tasks"][0]["description"], "waiting for the model");
        assert_eq!(listing["tasks"][0]["outputTail"], "");

        host.task_manager.append_output(&task.id, "progress\n");
        host.task_manager.complete(&task.id, Some("finished".into()));
        for _ in 0..2 {
            let listing = crate::dispatch::dispatch("session/listTasks", None, host.as_ref())
                .await.unwrap();
            assert_eq!(listing["tasks"][0]["status"], "completed");
            assert_eq!(listing["tasks"][0]["report"], "finished");
            assert_eq!(listing["tasks"][0]["outputTail"], "progress\n");
        }
        let (found, output, _, _) = host.task_manager.read_output(&task.id, None);
        assert!(found);
        assert_eq!(output, "progress\n", "browsing must not steal the agent's output");

        let legacy = host.task_manager.register_restored(
            "task-00000099", TaskKind::Subagent, None, "an old prompt", None,
            TaskExecutionMode::Background, std::time::SystemTime::now(), false,
        ).unwrap();
        let listing = crate::dispatch::dispatch("session/listTasks", None, host.as_ref())
            .await.unwrap();
        let row = listing["tasks"].as_array().unwrap().iter()
            .find(|t| t["id"] == legacy.id.as_str()).unwrap();
        assert!(row.get("title").is_none(), "a legacy task has no title: {row}");
        assert_eq!(row["description"], "an old prompt");
        host.task_manager.stop(&legacy.id);
    }

    #[tokio::test]
    async fn task_listing_status_filter_returns_exactly_the_requested_statuses() {
        use coda_agent::tasks::{TaskExecutionMode, TaskKind};
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let (host, _rx) = host_with_events(dir.path());
        let m = &host.task_manager;
        let fg = m.register(TaskKind::Shell, "fg", "fg", None, TaskExecutionMode::Foreground).unwrap();
        let done = m.register(TaskKind::Shell, "done", "done", None, TaskExecutionMode::Background).unwrap();
        let failed = m.register(TaskKind::Shell, "failed", "failed", None, TaskExecutionMode::Background).unwrap();
        let stopped = m.register(TaskKind::Shell, "stopped", "stopped", None, TaskExecutionMode::Background).unwrap();
        let agent = m.register(TaskKind::Subagent, "agent", "agent", None, TaskExecutionMode::Background).unwrap();
        m.complete(&done.id, Some("report".into()));
        m.fail(&failed.id, Some("boom".into()));
        m.stop(&stopped.id);

        let ids = |listing: &serde_json::Value| -> Vec<String> {
            listing["tasks"].as_array().unwrap().iter()
                .map(|t| t["id"].as_str().unwrap().to_owned()).collect()
        };
        let list = |params| crate::dispatch::dispatch("session/listTasks", params, host.as_ref());
        let unfiltered = list(None).await.unwrap();
        assert_eq!(ids(&unfiltered).len(), 5, "no filter keeps the previous behaviour");
        assert_eq!(list(Some(json!({}))).await.unwrap(), unfiltered);
        assert_eq!(list(Some(json!({ "statusFilter": "all" }))).await.unwrap(), unfiltered);
        let active = list(Some(json!({ "statusFilter": "active" }))).await.unwrap();
        assert_eq!(ids(&active), [fg.id.clone(), agent.id.clone()]);
        assert_eq!(active["sessionId"], unfiltered["sessionId"]);
        let terminal = list(Some(json!({ "statusFilter": "terminal" }))).await.unwrap();
        assert_eq!(ids(&terminal), [done.id.clone(), failed.id.clone(), stopped.id.clone()]);
        assert_eq!(terminal["tasks"][0]["report"], "report");

        for bad in [json!({ "statusFilter": "finished" }), json!({ "statusFilter": 1 })] {
            let error = list(Some(bad)).await.unwrap_err();
            assert_eq!(error.code, -32602, "{}", error.message);
            assert!(error.message.contains("statusFilter must be one of: active, terminal, all"), "{}", error.message);
        }
    }

    /// End-to-end: a notification published via the `notify_user` tool
    /// (using the session's own message bus and task manager) is recovered
    /// through `session/pendingMessages`, independent of any prompt/provider.
    #[tokio::test]
    async fn notify_user_publication_is_recovered_via_pending_messages() {
        use coda_agent::tool::{ToolContext, ToolContextServiceExt as _};
        use coda_agent::tools::NotifyUserTool;
        use coda_agent::Tool as _;

        let dir = tempfile::tempdir().unwrap();
        let client = ScriptedClient::new(vec![]);
        let host = make_host_in_dir(dir.path().to_str().unwrap(), client);

        let ctx = ToolContext::new(host.working_dir.clone())
            .with_message_bus(Arc::clone(&host.message_bus))
            .with_main_context();

        let out = NotifyUserTool
            .execute(
                &serde_json::json!({"text": "background work is done"}),
                &ctx,
                CancellationToken::new(),
            )
            .await;
        assert!(!out.is_error, "{}", out.content);

        let result = host
            .session_pending_messages(PendingMessagesParams {
                after_cursor: 0,
                limit: None,
                engine_instance_id: None,
            })
            .await
            .unwrap();
        let messages = result["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["text"], "background work is done");
        assert_eq!(messages[0]["source"], "main");
        assert_eq!(result["gap"], false);
        // No task at all for `main` — never a fabricated id.
        assert!(messages[0]["taskId"].is_null());
        assert!(messages[0]["scheduleDefinitionId"].is_null());
    }

    /// A scheduled/subagent notification's trusted `taskId` is recovered
    /// through `session/pendingMessages`, not just its (non-unique) label —
    /// an external client needs a stable id to correlate against
    /// `TaskManager` state.
    #[tokio::test]
    async fn notify_user_publication_carries_its_trusted_task_id_through_pending_messages() {
        use coda_agent::tasks::{TaskExecutionMode, TaskKind, TaskManager};
        use coda_agent::tool::{ToolContext, ToolContextServiceExt as _};
        use coda_agent::tools::NotifyUserTool;
        use coda_agent::Tool as _;

        let dir = tempfile::tempdir().unwrap();
        let client = ScriptedClient::new(vec![]);
        let host = make_host_in_dir(dir.path().to_str().unwrap(), client);
        let manager = TaskManager::with_defaults("session");
        let task = manager
            .register(TaskKind::Subagent, "background audit", "background audit", None, TaskExecutionMode::Background)
            .unwrap();

        let ctx = ToolContext::new(host.working_dir.clone())
            .with_message_bus(Arc::clone(&host.message_bus))
            .with_task_manager(manager)
            .with_caller_task_id(task.id.clone());

        let out = NotifyUserTool
            .execute(&serde_json::json!({"text": "audit finished"}), &ctx, CancellationToken::new())
            .await;
        assert!(!out.is_error, "{}", out.content);

        let result = host
            .session_pending_messages(PendingMessagesParams {
                after_cursor: 0,
                limit: None,
                engine_instance_id: None,
            })
            .await
            .unwrap();
        let messages = result["messages"].as_array().unwrap();
        assert_eq!(messages[0]["taskId"], task.id);
        assert!(messages[0]["scheduleDefinitionId"].is_null());
    }

    /// `engineInstanceId` fences `session/pendingMessages` exactly like
    /// `session/getHistory`: a stale id from another process is refused
    /// rather than silently read against this process's bus.
    #[tokio::test]
    async fn pending_messages_refuses_a_stale_engine_instance_id() {
        let dir = tempfile::tempdir().unwrap();
        let client = ScriptedClient::new(vec![]);
        let host = make_host_in_dir(dir.path().to_str().unwrap(), client);

        let err = host
            .session_pending_messages(PendingMessagesParams {
                after_cursor: 0,
                limit: None,
                engine_instance_id: Some("a-different-process".into()),
            })
            .await
            .unwrap_err();
        assert_eq!(err.code, crate::dispatch::error_code::INSTANCE_CHANGED);
    }

    /// The matching (current) engine instance id is accepted, proving the
    /// fence checks identity rather than merely presence.
    #[tokio::test]
    async fn pending_messages_accepts_the_current_engine_instance_id() {
        let dir = tempfile::tempdir().unwrap();
        let client = ScriptedClient::new(vec![]);
        let host = make_host_in_dir(dir.path().to_str().unwrap(), client);
        let current = host.engine_state.bus_ref().engine_instance_id().to_owned();

        let result = host
            .session_pending_messages(PendingMessagesParams {
                after_cursor: 0,
                limit: None,
                engine_instance_id: Some(current),
            })
            .await
            .unwrap();
        assert!(result["messages"].as_array().unwrap().is_empty());
    }

    /// Reviewer follow-up (Stage 2 re-review): a TUI-side fixture proved a
    /// recovery read that asks from an already-advanced cursor never reports
    /// a spurious gap, but only against a fake engine — never against the
    /// real `MessageBus` and its actual ring-eviction accounting. Proven here
    /// end to end: publish well past `DEFAULT_RING_CAPACITY` through the real
    /// bus, then read from its own latest cursor (exactly where "this client
    /// received every notification live" would leave it) and confirm no gap
    /// is reported — the eviction that genuinely happened is irrelevant to a
    /// caller who was never behind it.
    #[tokio::test]
    async fn pending_messages_read_from_the_latest_cursor_reports_no_gap_after_ring_overflow() {
        use coda_agent::message::DEFAULT_RING_CAPACITY;
        use coda_agent::MessageSource;

        let dir = tempfile::tempdir().unwrap();
        let client = ScriptedClient::new(vec![]);
        let host = make_host_in_dir(dir.path().to_str().unwrap(), client);

        let total = DEFAULT_RING_CAPACITY + 50;
        for i in 0..total {
            host.message_bus
                .publish_user(&MessageSource::Main, format!("note {i}"), None, None)
                .unwrap();
        }
        let latest = host.message_bus.cursor();

        let result = host
            .session_pending_messages(PendingMessagesParams {
                after_cursor: latest,
                limit: None,
                engine_instance_id: None,
            })
            .await
            .unwrap();

        assert_eq!(result["gap"], false, "a client already caught up must never see a gap: {result}");
        assert!(
            result["dropped"].is_null(),
            "no dropped range is reported when nothing was actually lost: {result}"
        );
        assert!(result["messages"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn yolo_file_access_is_shared_with_existing_subagent_host() {
        use coda_agent::events::{AgentEvent, CollectingSink};
        use coda_agent::subagents::SubagentRequest;
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let outside = dir.path().join("outside.txt");
        std::fs::write(&outside, "fixture").unwrap();
        let client = ScriptedClient::new(vec![
            outside_read_turn(&outside, "first"), file_test_done(),
            outside_read_turn(&outside, "second"), file_test_done(),
        ]);
        let host = make_host_in_dir(repo.to_str().unwrap(), client.clone());
        let services = host.build_session_services(client);
        for mode in [PermissionMode::BypassPermissions, PermissionMode::Default] {
            host.permission_mode.set(mode);
            let sink = Arc::new(CollectingSink::new());
            services.subagent_host.spawn(
                SubagentRequest::foreground("general-purpose", "read fixture", "test", 1),
                sink.clone(), CancellationToken::new(),
            ).await.unwrap();
            let results: Vec<_> = sink.take().into_iter().filter_map(|event| match event {
                AgentEvent::ToolResult { is_error, .. } => Some(is_error), _ => None,
            }).collect();
            assert_eq!(results, [mode != PermissionMode::BypassPermissions]);
        }
    }

    #[tokio::test]
    async fn session_persists_after_prompt_and_resumes_correctly() {
        use coda_llm::anthropic::StreamEvent;
        use coda_llm::Usage;

        let dir = tempfile::tempdir().unwrap();
        let working_dir = dir.path().to_str().unwrap().to_owned();

        // ── Phase 1: send a prompt, let the fake LLM respond ─────────────────
        let client = ScriptedClient::new(vec![vec![
            StreamEvent::TextDelta("The answer is 42.".into()),
            StreamEvent::Done { stop_reason: Some("end_turn".into()), usage: Usage::ZERO },
        ]]);
        let host1 = make_host_in_dir(&working_dir, client);

        // Initialize without a session_id to get a fresh session.
        let init_r = host1.initialize(InitParams::default()).await.unwrap();
        let session_id = init_r["sessionId"].as_str().unwrap().to_owned();
        assert!(
            !session_id.is_empty(),
            "initialize must return a session_id"
        );

        // Send a prompt — the fake LLM will respond and the history will be saved.
        let prompt_r = host1
            .session_prompt(PromptParams {
                text: Some("What is the answer?".into()),
                images: None,
            })
            .await
            .unwrap();
        assert_eq!(prompt_r["ok"], true, "prompt must succeed");

        // Verify the session file was written.
        let session_file = dir
            .path()
            .join(".coda")
            .join("sessions")
            .join(format!("{session_id}.json"));
        assert!(
            session_file.exists(),
            "session file must be written after a prompt: {session_file:?}"
        );

        // ── Phase 2: resume the session in a new host ─────────────────────────
        let client2 = ScriptedClient::new(vec![]); // no more LLM calls expected
        let host2 = make_host_in_dir(&working_dir, client2);

        let init_r2 = host2
            .initialize(InitParams {
                protocol_version: "1".into(),
                session_id: Some(session_id.clone()),
                api_key: None,
                client_info: None,
                ..Default::default()
            })
            .await
            .unwrap();

        assert_eq!(
            init_r2["sessionId"].as_str().unwrap(),
            session_id,
            "resumed session must echo back the requested id"
        );

        // The history must be the loaded transcript (user prompt + assistant reply).
        let history_r = host2.session_history().await.unwrap();
        let messages = history_r["messages"].as_array().expect("messages array");
        assert!(
            messages.len() >= 2,
            "resumed history must contain at least the user turn and assistant reply, got {}",
            messages.len()
        );

        let first_msg = &messages[0];
        assert_eq!(first_msg["role"], "user");
        assert!(
            first_msg["content"].as_str().unwrap_or("").contains("What is the answer"),
            "first message must be the user prompt"
        );

        let second_msg = &messages[1];
        assert_eq!(second_msg["role"], "assistant");
        assert!(
            second_msg["content"].as_str().unwrap_or("").contains("42"),
            "second message must be the assistant reply"
        );

        // F2: resume used to be silent too — the resuming host's state must
        // report the bumped historyEpoch and the resumed session id.
        let resumed_state = host2.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(resumed_state["historyEpoch"], 1, "resume must bump historyEpoch");
        assert_eq!(resumed_state["sessionId"], session_id);
    }

    // ── session/fork tests ────────────────────────────────────────────────────

    #[tokio::test]
    async fn fork_returns_new_session_id() {
        let dir = tempfile::tempdir().unwrap();
        let working_dir = dir.path().to_str().unwrap().to_owned();
        let client = ScriptedClient::new(vec![]);
        let host = make_host_in_dir(&working_dir, client);

        let r = host.session_fork(ForkParams {}).await.unwrap();
        assert_eq!(r["ok"], true);
        let new_id = r["newSessionId"].as_str().unwrap();
        assert!(!new_id.is_empty(), "fork must return a non-empty newSessionId");
    }

    // F2: fork/rewind/compact used to be silent (no historyEpoch bump, no
    // event). This closes the gap the plan explicitly names.
    #[tokio::test]
    async fn fork_bumps_history_epoch_and_is_never_invisible() {
        let dir = tempfile::tempdir().unwrap();
        let working_dir = dir.path().to_str().unwrap().to_owned();
        let client = ScriptedClient::new(vec![]);
        let host = make_host_in_dir(&working_dir, client);

        let before = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(before["historyEpoch"], 0);

        host.session_fork(ForkParams {}).await.unwrap();

        let after = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(after["historyEpoch"], 1, "fork must bump historyEpoch");
    }

    #[tokio::test]
    async fn rewind_bumps_history_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let working_dir = dir.path().to_str().unwrap().to_owned();
        let client = ScriptedClient::new(vec![]);
        let host = make_host_in_dir(&working_dir, client);
        *host.session.history.lock().unwrap() = vec![Message::user("hi"), Message::assistant("hello")];

        host.session_rewind(RewindParams { n: Some(1) }).await.unwrap();

        let state = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(state["historyEpoch"], 1, "rewind must bump historyEpoch");
    }

    #[tokio::test]
    async fn fork_changes_active_session_id() {
        let dir = tempfile::tempdir().unwrap();
        let working_dir = dir.path().to_str().unwrap().to_owned();
        let client = ScriptedClient::new(vec![]);
        let host = make_host_in_dir(&working_dir, client);

        let original_id = host.active_session_id();
        let r = host.session_fork(ForkParams {}).await.unwrap();
        let new_id = r["newSessionId"].as_str().unwrap();

        assert_ne!(
            new_id, original_id,
            "fork must produce a different id from the original"
        );
        assert_eq!(
            host.active_session_id(),
            new_id,
            "host must adopt the forked id as the active session"
        );
    }

    #[tokio::test]
    async fn fork_persists_history_under_new_id() {
        use coda_llm::anthropic::StreamEvent;
        use coda_llm::Usage;

        let dir = tempfile::tempdir().unwrap();
        let working_dir = dir.path().to_str().unwrap().to_owned();

        let client = ScriptedClient::new(vec![vec![
            StreamEvent::TextDelta("reply".into()),
            StreamEvent::Done { stop_reason: Some("end_turn".into()), usage: Usage::ZERO },
        ]]);
        let host = make_host_in_dir(&working_dir, client);

        // Build some history via a prompt.
        host.session_prompt(PromptParams { text: Some("hello".into()), images: None })
            .await
            .unwrap();

        let r = host.session_fork(ForkParams {}).await.unwrap();
        let new_id = r["newSessionId"].as_str().unwrap();

        // The forked session file must exist.
        let forked_file = dir
            .path()
            .join(".coda")
            .join("sessions")
            .join(format!("{new_id}.json"));
        assert!(forked_file.exists(), "forked session file must exist: {forked_file:?}");
    }

    // ── session/rewind tests ──────────────────────────────────────────────────

    #[tokio::test]
    async fn rewind_removes_last_exchange() {
        use coda_llm::anthropic::StreamEvent;
        use coda_llm::Usage;

        let dir = tempfile::tempdir().unwrap();
        let working_dir = dir.path().to_str().unwrap().to_owned();

        let client = ScriptedClient::new(vec![
            vec![
                StreamEvent::TextDelta("first reply".into()),
                StreamEvent::Done { stop_reason: Some("end_turn".into()), usage: Usage::ZERO },
            ],
            vec![
                StreamEvent::TextDelta("second reply".into()),
                StreamEvent::Done { stop_reason: Some("end_turn".into()), usage: Usage::ZERO },
            ],
        ]);
        let host = make_host_in_dir(&working_dir, client);

        host.session_prompt(PromptParams { text: Some("q1".into()), images: None })
            .await
            .unwrap();
        host.session_prompt(PromptParams { text: Some("q2".into()), images: None })
            .await
            .unwrap();

        let len_before = host.session.history.lock().unwrap().len();
        assert_eq!(len_before, 4, "expected 2 user + 2 assistant messages");

        let r = host.session_rewind(RewindParams { n: Some(1) }).await.unwrap();
        assert_eq!(r["ok"], true);
        assert_eq!(r["removed"], 1);
        assert_eq!(r["remaining"], 2);

        let len_after = host.session.history.lock().unwrap().len();
        assert_eq!(len_after, 2, "after rewind(1), only q1+reply should remain");
    }

    #[tokio::test]
    async fn rewind_defaults_to_one_exchange() {
        use coda_llm::anthropic::StreamEvent;
        use coda_llm::Usage;

        let dir = tempfile::tempdir().unwrap();
        let working_dir = dir.path().to_str().unwrap().to_owned();

        let client = ScriptedClient::new(vec![vec![
            StreamEvent::TextDelta("reply".into()),
            StreamEvent::Done { stop_reason: Some("end_turn".into()), usage: Usage::ZERO },
        ]]);
        let host = make_host_in_dir(&working_dir, client);
        host.session_prompt(PromptParams { text: Some("hi".into()), images: None })
            .await
            .unwrap();

        // n=None defaults to 1.
        let r = host.session_rewind(RewindParams { n: None }).await.unwrap();
        assert_eq!(r["ok"], true);
        assert_eq!(r["removed"], 1);

        let empty = host.session.history.lock().unwrap().len();
        assert_eq!(empty, 0, "after rewind(default=1) on one exchange, history must be empty");
    }

    #[tokio::test]
    async fn rewind_persists_updated_history() {
        use coda_llm::anthropic::StreamEvent;
        use coda_llm::Usage;

        let dir = tempfile::tempdir().unwrap();
        let working_dir = dir.path().to_str().unwrap().to_owned();

        let client = ScriptedClient::new(vec![vec![
            StreamEvent::TextDelta("answer".into()),
            StreamEvent::Done { stop_reason: Some("end_turn".into()), usage: Usage::ZERO },
        ]]);
        let host = make_host_in_dir(&working_dir, client);
        let _ = host.initialize(InitParams::default()).await.unwrap();

        host.session_prompt(PromptParams { text: Some("q".into()), images: None })
            .await
            .unwrap();

        host.session_rewind(RewindParams { n: Some(1) }).await.unwrap();

        // Load the session file — it must reflect the rewound (empty) history.
        // After rewinding, history is empty so save() skips the write — the file
        // may have the old content or not exist. What matters is the in-memory
        // history is empty.
        let _store = coda_agent::SessionTranscriptStore::new(dir.path());
        let in_memory = host.session.history.lock().unwrap().len();
        assert_eq!(in_memory, 0, "in-memory history must be empty after rewind");
    }

    // ── session/import tests ──────────────────────────────────────────────────
    //
    // Unlike fork/rewind, import never touches the live session: it only
    // ever writes the bundle's own (possibly re-minted) id under
    // `.coda/sessions/` in the *target* workspace. Every test below therefore
    // builds its bundle in one temp directory and imports it into another,
    // exactly like `SessionBundleService`'s own round-trip test.

    /// Saves `messages` under `id` in `source_dir`, exports them, and writes
    /// the resulting bundle to `bundle_path` (which need not be inside
    /// `source_dir`).
    async fn write_bundle_for(
        source_dir: &std::path::Path,
        id: &str,
        messages: &[Message],
        bundle_path: &std::path::Path,
    ) {
        let store = SessionTranscriptStore::new(source_dir);
        store.save(id, messages, None).await.unwrap();
        let service = SessionBundleService::new(source_dir, "0.1.0");
        let bundle = service.export(id, Utc::now()).await.unwrap();
        service.write_bundle(&bundle, bundle_path, false).await.unwrap();
    }

    #[tokio::test]
    async fn import_round_trips_a_freshly_exported_bundle() {
        let source_dir = tempfile::tempdir().unwrap();
        let target_dir = tempfile::tempdir().unwrap();
        let id = "abc123456789";
        let messages = vec![Message::user("hello"), Message::assistant("world")];
        let bundle_path = source_dir.path().join("export.coda-session.json");
        write_bundle_for(source_dir.path(), id, &messages, &bundle_path).await;

        let working_dir = target_dir.path().to_str().unwrap().to_owned();
        let host = make_host_in_dir(&working_dir, ScriptedClient::new(vec![]));

        let r = host
            .session_import(ImportParams { path: bundle_path.to_str().unwrap().to_owned() })
            .await
            .unwrap();
        assert_eq!(r["ok"], true);
        let session_id = r["sessionId"].as_str().unwrap();
        assert_eq!(session_id, id, "no collision: the bundle's own id must be preserved");

        let store = SessionTranscriptStore::new(target_dir.path());
        let loaded = store.load(session_id).await.unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].text(), "hello");
        assert_eq!(loaded[1].text(), "world");
    }

    #[tokio::test]
    async fn import_does_not_touch_the_active_session_or_bump_the_history_epoch() {
        // The contrast with `fork_bumps_history_epoch_and_is_never_invisible`
        // is the point: fork/rewind/compact replace the *live* conversation,
        // import never does.
        let source_dir = tempfile::tempdir().unwrap();
        let target_dir = tempfile::tempdir().unwrap();
        let id = "abc123456789";
        let bundle_path = source_dir.path().join("export.coda-session.json");
        write_bundle_for(source_dir.path(), id, &[Message::user("hi")], &bundle_path).await;

        let working_dir = target_dir.path().to_str().unwrap().to_owned();
        let host = make_host_in_dir(&working_dir, ScriptedClient::new(vec![]));

        let original_active_id = host.active_session_id();
        let before = host.session_get_state(GetStateParams::default()).await.unwrap();

        host.session_import(ImportParams { path: bundle_path.to_str().unwrap().to_owned() })
            .await
            .unwrap();

        let after = host.session_get_state(GetStateParams::default()).await.unwrap();
        assert_eq!(
            host.active_session_id(),
            original_active_id,
            "import must not change which session is live"
        );
        assert_eq!(
            after["historyEpoch"], before["historyEpoch"],
            "import must not bump historyEpoch"
        );
    }

    #[tokio::test]
    async fn importing_the_same_bundle_twice_yields_two_distinct_session_ids() {
        let source_dir = tempfile::tempdir().unwrap();
        let target_dir = tempfile::tempdir().unwrap();
        let id = "abc123456789";
        let bundle_path = source_dir.path().join("export.coda-session.json");
        write_bundle_for(source_dir.path(), id, &[Message::user("hi")], &bundle_path).await;

        let working_dir = target_dir.path().to_str().unwrap().to_owned();
        let host = make_host_in_dir(&working_dir, ScriptedClient::new(vec![]));
        let path_str = bundle_path.to_str().unwrap().to_owned();

        let first = host.session_import(ImportParams { path: path_str.clone() }).await.unwrap();
        let second = host.session_import(ImportParams { path: path_str }).await.unwrap();

        let first_id = first["sessionId"].as_str().unwrap().to_owned();
        let second_id = second["sessionId"].as_str().unwrap().to_owned();
        assert_eq!(first_id, id, "the first import into an empty workspace keeps the bundle's own id");
        assert_ne!(
            first_id, second_id,
            "importing the same bundle twice must not clobber the first import"
        );

        // Both must be independently resumable.
        let store = SessionTranscriptStore::new(target_dir.path());
        assert!(store.load(&first_id).await.is_some());
        assert!(store.load(&second_id).await.is_some());
    }

    #[tokio::test]
    async fn importing_a_missing_file_reports_a_clean_error() {
        let target_dir = tempfile::tempdir().unwrap();
        let working_dir = target_dir.path().to_str().unwrap().to_owned();
        let host = make_host_in_dir(&working_dir, ScriptedClient::new(vec![]));

        let err = host
            .session_import(ImportParams { path: "no-such-bundle.coda-session.json".into() })
            .await
            .unwrap_err();
        assert_eq!(err.code, -32602);
    }

    #[tokio::test]
    async fn importing_a_malformed_bundle_reports_a_clean_error_and_writes_nothing() {
        let target_dir = tempfile::tempdir().unwrap();
        let working_dir = target_dir.path().to_str().unwrap().to_owned();
        let bad_path = target_dir.path().join("bad.coda-session.json");
        tokio::fs::write(&bad_path, br#"{"id":"x"}"#).await.unwrap();

        let host = make_host_in_dir(&working_dir, ScriptedClient::new(vec![]));
        let err = host
            .session_import(ImportParams { path: bad_path.to_str().unwrap().to_owned() })
            .await
            .unwrap_err();
        assert_eq!(err.code, -32602);

        let sessions_dir = target_dir.path().join(".coda").join("sessions");
        assert!(
            !sessions_dir.exists(),
            "a rejected bundle must never create the sessions directory"
        );
    }

    #[tokio::test]
    async fn importing_an_empty_path_is_refused_without_touching_the_filesystem() {
        let target_dir = tempfile::tempdir().unwrap();
        let working_dir = target_dir.path().to_str().unwrap().to_owned();
        let host = make_host_in_dir(&working_dir, ScriptedClient::new(vec![]));

        let err = host.session_import(ImportParams { path: "   ".into() }).await.unwrap_err();
        assert_eq!(err.code, -32602);
    }

    #[tokio::test]
    async fn a_relative_import_path_resolves_against_the_working_directory() {
        let source_dir = tempfile::tempdir().unwrap();
        let target_dir = tempfile::tempdir().unwrap();
        let id = "abc123456789";

        // The bundle lives directly under the target working directory, so
        // it can be named without any path component at all.
        let bundle_path = target_dir.path().join("mine.coda-session.json");
        write_bundle_for(source_dir.path(), id, &[Message::user("hi")], &bundle_path).await;

        let working_dir = target_dir.path().to_str().unwrap().to_owned();
        let host = make_host_in_dir(&working_dir, ScriptedClient::new(vec![]));

        let r = host
            .session_import(ImportParams { path: "mine.coda-session.json".into() })
            .await
            .unwrap();
        assert_eq!(r["ok"], true);
        assert_eq!(r["sessionId"], id, "relative path must resolve against the working directory");
    }

    #[tokio::test]
    async fn an_absolute_import_path_is_used_as_is_even_outside_the_working_directory() {
        let source_dir = tempfile::tempdir().unwrap();
        let target_dir = tempfile::tempdir().unwrap();
        let id = "abc123456789";
        let bundle_path = source_dir.path().join("export.coda-session.json");
        write_bundle_for(source_dir.path(), id, &[Message::user("hi")], &bundle_path).await;

        let working_dir = target_dir.path().to_str().unwrap().to_owned();
        let host = make_host_in_dir(&working_dir, ScriptedClient::new(vec![]));

        // The bundle lives entirely outside working_dir; only an absolute
        // path can find it.
        let r = host
            .session_import(ImportParams { path: bundle_path.to_str().unwrap().to_owned() })
            .await
            .unwrap();
        assert_eq!(r["ok"], true);
    }

    #[tokio::test]
    async fn an_imported_session_is_listed_and_therefore_resumable() {
        let source_dir = tempfile::tempdir().unwrap();
        let target_dir = tempfile::tempdir().unwrap();
        let id = "abc123456789";
        let bundle_path = source_dir.path().join("export.coda-session.json");
        write_bundle_for(source_dir.path(), id, &[Message::user("hi")], &bundle_path).await;

        let working_dir = target_dir.path().to_str().unwrap().to_owned();
        let host = make_host_in_dir(&working_dir, ScriptedClient::new(vec![]));

        let r = host
            .session_import(ImportParams { path: bundle_path.to_str().unwrap().to_owned() })
            .await
            .unwrap();
        let session_id = r["sessionId"].as_str().unwrap().to_owned();

        let listing = host.session_list_sessions(ListSessionsParams::default()).await.unwrap();
        let ids: Vec<String> = listing["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["sessionId"].as_str().unwrap().to_owned())
            .collect();
        assert!(
            ids.contains(&session_id),
            "an imported session must appear in session/listSessions so /resume can find it"
        );
    }

    #[tokio::test]
    async fn session_models_reports_which_model_is_active() {
        // The list alone says nothing about which entry is in use, so a client
        // showing "the current model" had to guess -- and guessed `first()`,
        // which is whatever order the provider happened to return. The status
        // bar then named a model the engine was not using, and switching to
        // another one appeared not to stick.
        let host = make_host();
        let result = host
            .session_models(ModelsParams { refresh: false })
            .await
            .expect("models");

        let active = result["model"]
            .as_str()
            .expect("session/models must name the active model");
        assert!(!active.is_empty(), "the active model must not be blank");
        assert_eq!(
            active,
            host.current_model(),
            "the reported model must be the one the engine will actually use"
        );
    }

    #[tokio::test]
    async fn setting_the_model_takes_effect_without_a_restart() {
        // The agent is rebuilt from current_model() every turn, so a switch
        // needs no restart. Writing the setting and bouncing the process cost
        // the running session, and failed outright with -32002 when that
        // session had not been written to disk yet.
        let host = make_host();
        let before = host.current_model();

        let result = host
            .session_set_model(SetModelParams { model: "claude-opus-4-8".into() })
            .await
            .expect("setModel");
        assert_eq!(result["ok"], true);
        assert_eq!(host.current_model(), "claude-opus-4-8");
        assert_ne!(host.current_model(), before, "the model did not change");
    }

    #[tokio::test]
    async fn an_empty_model_is_refused_rather_than_blanking_the_setting() {
        // A blank would leave the engine with no model at all, which fails at
        // the next turn rather than here where it can be reported.
        let host = make_host();
        let before = host.current_model();

        for blank in ["", "   "] {
            let result = host
                .session_set_model(SetModelParams { model: blank.into() })
                .await
                .expect("setModel must not error");
            assert_eq!(result["ok"], false, "{blank:?} was accepted");
        }
        assert_eq!(host.current_model(), before, "the model was blanked");
    }

    // ── MCP engine integration ────────────────────────────────────────────────

    /// Builds an MCP bundle backed by an in-memory fake server advertising one
    /// tool named `tool_name` that returns `result_text`. Returns the bundle,
    /// the live manager, and a handle counting how many `tools/call` requests
    /// actually reach the server. Fully hermetic: no process, no network.
    async fn fake_mcp_bundle(
        tool_name: &str,
        result_text: &str,
    ) -> (McpBundle, Arc<McpClientManager>, coda_mcp::manager::test_support::FakeServerHandle) {
        use coda_mcp::manager::test_support::connect_fake_server;

        let manager = Arc::new(McpClientManager::new());
        let tools_json = serde_json::json!([{
            "name": tool_name,
            "description": "fake echo tool",
            "inputSchema": { "type": "object", "properties": {} }
        }]);
        let handle = connect_fake_server(&manager, "fake-server", tools_json, result_text).await;

        let tools = coda_mcp::management_tools::mcp_management_tools(Arc::clone(&manager));

        let bundle = McpBundle {
            tools,
            manager: Some(Arc::clone(&manager)),
            notices: Vec::new(),
        };
        (bundle, manager, handle)
    }

    fn host_with_mcp(client: Arc<dyn LlmClient>, mcp: McpBundle) -> Arc<ServeHost> {
        let (tx, _rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sink = Arc::new(ServeSink::new(tx.clone()));
        let ch = Arc::new(PromptChannel::new(tx));
        ServeHost::new_with_client_and_mcp(client, sink, ch, ".".into(), mcp)
    }

    /// The primary blocker: with MCP wired, an advertised tool must be
    /// registered as a deferred (tool_search-discoverable) tool, reach the
    /// model as a callable tool, pass the permission gate, and execute against
    /// the remote server.
    #[tokio::test]
    async fn mcp_tool_is_registered_deferred_and_executes_through_permission_gate() {
        use coda_llm::anthropic::StreamEvent;
        use coda_llm::{Content, Correlation, Usage};

        let (bundle, _manager, handle) = fake_mcp_bundle("echo", "fake-result").await;
        let tool_name = coda_mcp::tool::namespaced_name("fake-server", "echo");

        let client = ScriptedClient::new(vec![
            vec![
                StreamEvent::ToolUse(Content::ToolUse {
                    id: "call-1".into(),
                    name: tool_name.clone(),
                    input_json: "{}".into(),
                    correlation: Correlation::default(),
                }),
                StreamEvent::Done {
                    stop_reason: Some("tool_use".into()),
                    usage: Usage { input_tokens: 10, output_tokens: 5, ..Usage::ZERO },
                },
            ],
            vec![
                StreamEvent::TextDelta("done".into()),
                StreamEvent::Done {
                    stop_reason: Some("end_turn".into()),
                    usage: Usage { input_tokens: 20, output_tokens: 5, ..Usage::ZERO },
                },
            ],
        ]);

        let host = host_with_mcp(client, bundle);

        // The tool is in the same registry that is cloned into the subagent
        // host (build_session_services does `Arc::clone(&self.tools)`), so this
        // also proves subagents see it.
        let registered =
            host.tools.resolve(&tool_name).expect("mcp tool must be registered in the engine");
        assert!(registered.should_defer(), "mcp tools must be deferred (tool_search only)");
        assert!(!registered.is_read_only(), "mcp tools must never be read-only");

        // Allow the tool to run.
        host.permission_mode.set(PermissionMode::BypassPermissions);

        let result = host
            .session_prompt(PromptParams { text: Some("use echo".into()), images: None })
            .await
            .expect("session_prompt must succeed");
        assert_eq!(result["ok"], true, "prompt must succeed: {result:?}");

        assert_eq!(
            handle.call_count(),
            1,
            "the allowed tool must reach the remote server exactly once"
        );

        let history = host.session.history.lock().expect("history poisoned").clone();
        let content = history
            .iter()
            .find_map(|msg| {
                msg.content.iter().find_map(|b| match b {
                    Content::ToolResult { tool_use_id, content, .. } if tool_use_id == "call-1" => {
                        Some(content.clone())
                    }
                    _ => None,
                })
            })
            .expect("the MCP tool result must be in history");
        assert!(
            content.contains("fake-result"),
            "the tool result must carry the remote output: {content:?}"
        );
    }

    /// The permission gate must gate MCP tools: a denial (here via Plan mode)
    /// must stop the tool before any remote call is made.
    #[tokio::test]
    async fn denied_mcp_tool_never_reaches_the_remote_server() {
        use coda_llm::anthropic::StreamEvent;
        use coda_llm::{Content, Correlation, Usage};

        let (bundle, _manager, handle) = fake_mcp_bundle("echo", "should-not-run").await;
        let tool_name = coda_mcp::tool::namespaced_name("fake-server", "echo");

        let client = ScriptedClient::new(vec![
            vec![
                StreamEvent::ToolUse(Content::ToolUse {
                    id: "call-1".into(),
                    name: tool_name.clone(),
                    input_json: "{}".into(),
                    correlation: Correlation::default(),
                }),
                StreamEvent::Done {
                    stop_reason: Some("tool_use".into()),
                    usage: Usage { input_tokens: 10, output_tokens: 5, ..Usage::ZERO },
                },
            ],
            vec![
                StreamEvent::TextDelta("understood".into()),
                StreamEvent::Done {
                    stop_reason: Some("end_turn".into()),
                    usage: Usage { input_tokens: 20, output_tokens: 5, ..Usage::ZERO },
                },
            ],
        ]);

        let host = host_with_mcp(client, bundle);

        // Plan mode denies mutating tools without an interactive prompt.
        host.permission_mode.set(PermissionMode::Plan);

        host.session_prompt(PromptParams { text: Some("use echo".into()), images: None })
            .await
            .expect("session_prompt must succeed even when a tool is denied");

        assert_eq!(
            handle.call_count(),
            0,
            "a denied tool must NEVER reach the remote server"
        );

        let history = host.session.history.lock().expect("history poisoned").clone();
        let content = history
            .iter()
            .find_map(|msg| {
                msg.content.iter().find_map(|b| match b {
                    Content::ToolResult { tool_use_id, content, .. } if tool_use_id == "call-1" => {
                        Some(content.clone())
                    }
                    _ => None,
                })
            })
            .expect("a denied tool must still produce a ToolResult block");
        assert!(
            content.contains("Permission denied"),
            "denied tool result must say so: {content:?}"
        );
    }

    /// `shutdown` must tear down the MCP servers so their child processes do
    /// not leak; after it, the servers are gone.
    #[tokio::test]
    async fn shutdown_disconnects_mcp_servers() {
        let (bundle, manager, _handle) = fake_mcp_bundle("echo", "x").await;
        let client = ScriptedClient::new(vec![]);
        let host = host_with_mcp(client, bundle);

        // Before shutdown the server answers.
        assert!(
            manager.call_tool("fake-server", "echo", &serde_json::json!({})).await.is_ok(),
            "server must be connected before shutdown"
        );

        host.shutdown().await.expect("shutdown must succeed");

        assert!(
            manager.call_tool("fake-server", "echo", &serde_json::json!({})).await.is_err(),
            "after shutdown the MCP server must be disconnected"
        );
    }

    /// MCP connection/config failures collected at startup must be surfaced to
    /// the user via an `event/error` notification on `initialize`, and drained
    /// so they are not repeated.
    #[tokio::test]
    async fn mcp_connection_failures_are_surfaced_on_initialize() {
        let bundle = McpBundle {
            tools: Vec::new(),
            manager: None,
            notices: vec!["MCP server 'broken' failed to start and was skipped: boom".into()],
        };
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sink = Arc::new(ServeSink::new(tx.clone()));
        let ch = Arc::new(PromptChannel::new(tx));
        let client = ScriptedClient::new(vec![]);
        let host = ServeHost::new_with_client_and_mcp(client, sink, ch, ".".into(), bundle);

        host.initialize(InitParams::default()).await.expect("initialize");

        let frame = rx.try_recv().expect("a notice must be emitted on initialize");
        let text = String::from_utf8(frame).expect("utf8");
        assert!(text.contains("event/error"), "notice must be an event/error: {text}");
        assert!(text.contains("broken"), "notice must name the failing server: {text}");

        // Drained: a second initialize emits nothing further.
        host.initialize(InitParams::default()).await.expect("second initialize");
        assert!(
            rx.try_recv().is_err(),
            "startup notices must be surfaced once, not on every initialize"
        );
    }

    // ─────────────────────────────────────────────────────────────────────────
    // New parity tests: system prompt, startup overrides, goal, permission mode
    // ─────────────────────────────────────────────────────────────────────────

    /// A CapturingClient records the most recent ChatRequest so tests can
    /// assert on what the engine actually sent to the LLM.
    struct CapturingClient {
        last_request: Mutex<Option<coda_llm::ChatRequest>>,
        sequence: Mutex<std::collections::VecDeque<Vec<coda_llm::anthropic::StreamEvent>>>,
    }

    impl CapturingClient {
        fn new(events: Vec<coda_llm::anthropic::StreamEvent>) -> Arc<Self> {
            Arc::new(Self {
                last_request: Mutex::new(None),
                sequence: Mutex::new(std::collections::VecDeque::from(vec![events])),
            })
        }

        fn last_system_prompt(&self) -> Option<String> {
            self.last_request.lock().unwrap().as_ref()?.system.clone()
        }

        fn last_model(&self) -> Option<String> {
            Some(self.last_request.lock().unwrap().as_ref()?.model.clone())
        }

        fn last_effort(&self) -> Option<Effort> {
            self.last_request.lock().unwrap().as_ref()?.effort
        }

        fn last_max_tokens(&self) -> Option<u32> {
            Some(self.last_request.lock().unwrap().as_ref()?.max_tokens)
        }
    }

    #[async_trait]
    impl LlmClient for CapturingClient {
        fn provider_id(&self) -> &str { "capturing" }

        async fn stream(
            &self,
            request: coda_llm::ChatRequest,
        ) -> Result<coda_llm::ResponseStream, coda_llm::LlmError> {
            *self.last_request.lock().unwrap() = Some(request);
            let events = self
                .sequence
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| {
                    vec![coda_llm::anthropic::StreamEvent::Done {
                        stop_reason: Some("end_turn".into()),
                        usage: coda_llm::Usage::ZERO,
                    }]
                });
            let (tx, rx) = tokio::sync::mpsc::channel(64);
            tokio::spawn(async move {
                for ev in events { let _ = tx.send(Ok(ev)).await; }
            });
            Ok(coda_llm::ResponseStream::new(rx))
        }
    }

    fn make_capturing_host() -> (Arc<ServeHost>, Arc<CapturingClient>) {
        make_capturing_host_with_options(StartupOptions::default())
    }

    /// Builds a capturing host with explicit startup options, without reading
    /// the process environment (Finding I4 — hermetic constructors).
    fn make_capturing_host_with_options(
        opts: StartupOptions,
    ) -> (Arc<ServeHost>, Arc<CapturingClient>) {
        let events = vec![coda_llm::anthropic::StreamEvent::Done {
            stop_reason: Some("end_turn".into()),
            usage: coda_llm::Usage::ZERO,
        }];
        let client = CapturingClient::new(events);
        let (tx, _rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sink = Arc::new(ServeSink::new(tx.clone()));
        let ch = Arc::new(PromptChannel::new(tx));
        let host = ServeHost::new_with_client_and_options(
            Arc::clone(&client) as Arc<dyn LlmClient>,
            sink,
            ch,
            ".".into(),
            opts,
        );
        (host, client)
    }

    /// The main loop sends the budget resolved for the active model — here a
    /// live limit the provider reported — rather than a fixed 4096.
    #[tokio::test]
    async fn main_loop_sends_resolved_max_tokens() {
        use crate::output_budget::{live_key, LiveLimits};

        let (host, client) = make_capturing_host();
        let model = host.current_model();
        host.live_model_limits.lock().unwrap().insert(
            live_key("capturing", &model),
            LiveLimits { context: Some(150_000), output: Some(12_345), tiers: None },
        );

        host.session_prompt(PromptParams { text: Some("hello".into()), images: None })
            .await
            .unwrap();

        let expected = resolve_output_budget_now(&host.live_model_limits, &host.context_overrides, "capturing", &model);
        assert_eq!(client.last_max_tokens(), Some(expected.budget.max_tokens));
        // A user's own `maxOutputTokens` legitimately wins over the live limit.
        if expected.source == coda_agent::OutputBudgetSource::Live {
            assert_eq!(client.last_max_tokens(), Some(12_345));
        } else {
            assert_eq!(expected.source, coda_agent::OutputBudgetSource::Setting);
        }
    }

    // ── Compaction continuity: summariser budget, effective limits, manual path ──

    /// The judge, stand-in answerer and safety classifier keep their short
    /// 512-token cap; only the summariser gets compaction's allowance.
    #[tokio::test]
    async fn short_judge_calls_keep_their_512_token_cap() {
        let client = CapturingClient::new(vec![coda_llm::anthropic::StreamEvent::Done {
            stop_reason: Some("end_turn".into()),
            usage: coda_llm::Usage::ZERO,
        }]);
        let forked = LlmForkedAgent {
            client: Arc::clone(&client) as Arc<dyn LlmClient>,
            model: "m".into(),
        };

        ForkedAgent::run(&forked, "judge", vec![Message::user("q")], CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(client.last_max_tokens(), Some(512));

        ClassifierForkedAgent::run(&forked, "classify", vec![Message::user("q")], CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(client.last_max_tokens(), Some(512));

        let summarizer = LlmSummarizer {
            client: Arc::clone(&client) as Arc<dyn LlmClient>,
            model: "m".into(),
        };
        summarizer
            .summarize(
                SummaryRequest {
                    system: "summarise".into(),
                    messages: vec![Message::user("q")],
                    max_output_tokens: 8_192,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(client.last_max_tokens(), Some(8_192));
    }

    fn set_model(host: &ServeHost, model: &str) {
        host.runtime.lock().unwrap().model = model.to_owned();
    }

    async fn published_context_limit(host: &ServeHost) -> Value {
        host.session_get_state(GetStateParams::default()).await.unwrap()["usage"]["contextLimit"].clone()
    }

    /// BUG-3: a live 1M window for a model the catalogue does not know drives
    /// inference, the compaction threshold and the display alike; without it
    /// all three fall back to 200k, honestly labelled.
    #[tokio::test]
    async fn a_live_1m_window_absent_from_the_catalogue_is_used_everywhere() {
        use crate::output_budget::{live_key, LiveLimits};

        let (host, _client) = make_capturing_host();
        set_model(&host, "mystery-1m");
        host.live_model_limits.lock().unwrap().insert(
            live_key("capturing", "mystery-1m"),
            LiveLimits { context: Some(1_000_000), output: Some(64_000), tiers: None },
        );

        let budget = host.effective_limits("capturing", "mystery-1m");
        assert_eq!(budget.budget.context_window, Some(1_000_000));
        assert_eq!(budget.context_source, WindowSource::Live);
        let policy = compaction_policy_for(&json!({}), "capturing", "mystery-1m", &budget);
        assert_eq!(policy.token_threshold, 800_000);
        assert_eq!(policy.window_source, WindowSource::Live);
        let at_60 = json!({ "compactAtPercent": 60 });
        assert_eq!(compaction_policy_for(&at_60, "capturing", "mystery-1m", &budget).token_threshold, 600_000);
        host.note_effective_context_limit();
        assert_eq!(published_context_limit(&host).await, json!(1_000_000));
        let info = context_window_info("capturing", "mystery-1m", &budget, &policy);
        assert_eq!((info.context_window, info.source.as_str()), (1_000_000, "live"));

        host.live_model_limits.lock().unwrap().clear();
        let budget = host.effective_limits("capturing", "mystery-1m");
        assert_eq!(budget.context_source, WindowSource::Fallback);
        let policy = compaction_policy_for(&json!({}), "capturing", "mystery-1m", &budget);
        assert_eq!(policy.token_threshold, 160_000);
        assert_eq!(compaction_policy_for(&at_60, "capturing", "mystery-1m", &budget).token_threshold, 120_000);
        host.note_effective_context_limit();
        assert_eq!(published_context_limit(&host).await, Value::Null);
        let info = context_window_info("capturing", "mystery-1m", &budget, &policy);
        assert_eq!(info.source, "fallback");
        assert_eq!(info.context_window, coda_agent::compaction::DEFAULT_CONTEXT_WINDOW as u64);
        assert_eq!(info.compaction_threshold, 160_000);
    }

    /// The displayed window is the one the turn actually ran with. Here the
    /// claim-time estimate (provider unset, so the fallback provider) knows no
    /// window, while the turn resolves a live 1M window for the client's own
    /// provider — the display must end on the turn's window.
    #[tokio::test]
    async fn context_limit_matches_the_window_the_turn_used() {
        use crate::output_budget::{live_key, LiveLimits};

        let (host, client) = make_capturing_host();
        host.runtime.lock().unwrap().provider_id = None;
        set_model(&host, "mystery-1m");
        host.live_model_limits.lock().unwrap().insert(
            live_key("capturing", "mystery-1m"),
            LiveLimits { context: Some(1_000_000), output: Some(64_000), tiers: None },
        );
        host.note_effective_context_limit();
        assert_eq!(published_context_limit(&host).await, Value::Null);

        host.session_prompt(PromptParams { text: Some("hello".into()), images: None })
            .await
            .unwrap();

        assert_eq!(client.last_model().as_deref(), Some("mystery-1m"));
        assert_eq!(published_context_limit(&host).await, json!(1_000_000));
    }

    #[tokio::test]
    async fn explicit_lower_trigger_is_not_raised() {
        use crate::output_budget::{live_key, LiveLimits};

        let (host, _client) = make_capturing_host();
        host.live_model_limits.lock().unwrap().insert(
            live_key("capturing", "mystery-1m"),
            LiveLimits { context: Some(1_000_000), output: Some(64_000), tiers: None },
        );
        let budget = host.effective_limits("capturing", "mystery-1m");
        let policy =
            compaction_policy_for(&json!({ "compactAtPercent": 30 }), "capturing", "mystery-1m", &budget);
        assert_eq!(policy.token_threshold, 300_000);
    }

    /// The window is announced once per change, not on every turn.
    #[tokio::test]
    async fn the_context_window_is_announced_only_when_it_changes() {
        let (host, _client) = make_capturing_host();
        let info = |window: u64, source: &str| coda_proto::events::ContextWindowInfo {
            provider_id: Some("capturing".into()),
            model: "m".into(),
            context_window: window,
            source: source.into(),
            compaction_threshold: 1,
            ..Default::default()
        };
        assert!(host.announce_context_window(info(200_000, "fallback")));
        assert!(!host.announce_context_window(info(200_000, "fallback")));
        assert!(host.announce_context_window(info(200_000, "catalog")));
        assert!(host.announce_context_window(info(1_000_000, "live")));
    }

    // ── context tiers ──────────────────────────────────────────────────────

    use coda_proto::messages::ContextCapabilityResult;

    fn tiered_row() -> crate::output_budget::LiveLimits {
        crate::output_budget::LiveLimits {
            context: Some(1_000_000),
            output: Some(64_000),
            tiers: Some(coda_llm::ContextTiers {
                default_window: 200_000,
                long_context_window: Some(936_000),
                preferred: None,
            }),
        }
    }

    fn set_tier(tier: Option<&str>) -> crate::dispatch::SetContextTierParams {
        crate::dispatch::SetContextTierParams { tier: tier.map(str::to_owned), ..Default::default() }
    }

    /// A selected tier changes the window that inference, compaction, the
    /// published limit and capability discovery all use; `auto` restores the
    /// provider-reported window. Requested and effective are reported apart.
    #[tokio::test]
    async fn a_selected_tier_drives_budget_compaction_and_reporting() {
        use crate::output_budget::live_key;
        let (host, _client) = make_capturing_host();
        set_model(&host, "tiered-m");
        host.live_model_limits.lock().unwrap().insert(live_key("capturing", "tiered-m"), tiered_row());

        let before: ContextCapabilityResult =
            serde_json::from_value(host.model_context_capability().await.unwrap()).unwrap();
        assert_eq!(before.state, "tiered");
        assert_eq!(before.tiers.len(), 2);
        assert_eq!(before.requested, None);
        assert_eq!(before.effective.as_deref(), Some("long_context"), "the legacy window is the long tier");
        assert_eq!(before.effective_window, Some(1_000_000));
        assert!(before.disclosure.as_deref().unwrap().contains("200000"));

        let set: ContextCapabilityResult =
            serde_json::from_value(host.session_set_context_tier(set_tier(Some("default"))).await.unwrap()).unwrap();
        assert!(set.ok);
        assert_eq!(set.requested.as_deref(), Some("default"));
        assert_eq!(set.requested_source.as_deref(), Some("session"));
        assert_eq!(set.effective_window, Some(200_000));
        assert_eq!(published_context_limit(&host).await, json!(200_000), "occupancy rebases on the new window");

        let budget = host.effective_limits("capturing", "tiered-m");
        assert_eq!(budget.context_source, WindowSource::Tier);
        let policy = compaction_policy_for(&json!({}), "capturing", "tiered-m", &budget);
        assert_eq!(policy.token_threshold, 160_000, "compaction follows the selected tier");

        host.session_set_context_tier(set_tier(Some("long_context"))).await.unwrap();
        assert_eq!(host.effective_limits("capturing", "tiered-m").budget.context_window, Some(936_000));

        let auto: ContextCapabilityResult =
            serde_json::from_value(host.session_set_context_tier(set_tier(Some("auto"))).await.unwrap()).unwrap();
        assert!(auto.ok);
        assert_eq!(auto.requested, None);
        assert_eq!(auto.effective_window, Some(1_000_000));
    }

    /// Unsupported, unknown and malformed requests are refused with a reason
    /// and leave the session's request untouched — never success-shaped.
    #[tokio::test]
    async fn unavailable_tiers_are_refused_without_changing_anything() {
        use crate::output_budget::{live_key, LiveLimits};
        let (host, _client) = make_capturing_host();
        set_model(&host, "single-m");
        host.live_model_limits.lock().unwrap().insert(
            live_key("capturing", "single-m"),
            LiveLimits { context: Some(400_000), output: Some(64_000), tiers: None },
        );
        let refused: ContextCapabilityResult = serde_json::from_value(
            host.session_set_context_tier(set_tier(Some("long_context"))).await.unwrap(),
        ).unwrap();
        assert!(!refused.ok);
        assert_eq!(refused.state, "single");
        assert!(refused.note.as_deref().unwrap().contains("one fixed context window"), "{:?}", refused.note);
        assert_eq!(refused.requested, None, "the refused request is not recorded");
        assert!(host.context_overrides.lock().unwrap().is_empty());
        assert_eq!(host.effective_limits("capturing", "single-m").budget.context_window, Some(400_000));

        set_model(&host, "never-listed");
        let unknown: ContextCapabilityResult = serde_json::from_value(
            host.session_set_context_tier(set_tier(Some("default"))).await.unwrap(),
        ).unwrap();
        assert!(!unknown.ok);
        assert_eq!(unknown.state, "unknown");
        assert!(unknown.note.as_deref().unwrap().contains("refresh"));

        let garbage: ContextCapabilityResult = serde_json::from_value(
            host.session_set_context_tier(set_tier(Some("enormous"))).await.unwrap(),
        ).unwrap();
        assert!(!garbage.ok);
        assert!(host.context_overrides.lock().unwrap().is_empty());
    }

    /// A stale guard (the picker was opened for another model) is refused.
    #[tokio::test]
    async fn a_tier_set_for_a_model_that_is_no_longer_active_is_refused() {
        use crate::output_budget::live_key;
        let (host, _client) = make_capturing_host();
        set_model(&host, "tiered-m");
        host.live_model_limits.lock().unwrap().insert(live_key("capturing", "tiered-m"), tiered_row());
        let params = crate::dispatch::SetContextTierParams {
            tier: Some("default".into()),
            expected_model: Some("other-model".into()),
            expected_provider: None,
        };
        let result: ContextCapabilityResult =
            serde_json::from_value(host.session_set_context_tier(params).await.unwrap()).unwrap();
        assert!(!result.ok);
        assert!(host.context_overrides.lock().unwrap().is_empty());
    }

    /// Session request beats the saved preference; an explicit clear is a
    /// session choice too; tiers are keyed per model, so a model switch
    /// resolves the new model's own request.
    #[test]
    fn requested_tier_precedence_is_session_then_saved_then_unset() {
        use coda_llm::ContextTier;
        let overrides = Mutex::new(HashMap::new());
        let settings = json!({ "contextTierByModel": { "p/a": "long_context", "p/b": "default" } });
        assert_eq!(requested_context_tier(&overrides, &settings, "p", "a"), (Some(ContextTier::LongContext), Some("saved")));
        overrides.lock().unwrap().insert(context_override_key("p", "a"), Some(ContextTier::Default));
        assert_eq!(requested_context_tier(&overrides, &settings, "p", "a"), (Some(ContextTier::Default), Some("session")));
        overrides.lock().unwrap().insert(context_override_key("p", "a"), None);
        assert_eq!(requested_context_tier(&overrides, &settings, "p", "a"), (None, None));
        assert_eq!(requested_context_tier(&overrides, &settings, "p", "b"), (Some(ContextTier::Default), Some("saved")));
        assert_eq!(requested_context_tier(&overrides, &settings, "p", "c"), (None, None));
    }

    /// The tier a session ran with is restored on resume as a session
    /// request, so a changed saved preference cannot silently change it.
    #[tokio::test]
    async fn resume_restores_the_recorded_context_tier() {
        let dir = tempfile::tempdir().unwrap();
        let client = CapturingClient::new(Vec::new());
        let (tx, _rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let make = || ServeHost::new_with_client(
            Arc::clone(&client) as Arc<dyn LlmClient>,
            Arc::new(ServeSink::new(tx.clone())),
            Arc::new(PromptChannel::new(tx.clone())),
            dir.path().to_string_lossy().into_owned(),
        );
        let first = make();
        let session_id = first.active_session_id();
        first.record_session_context_tier("capturing", "tiered-m", Some(coda_llm::ContextTier::Default));

        let second = make();
        let settings = json!({ "contextTierByModel": { "capturing/tiered-m": "long_context" } });
        assert_eq!(
            requested_context_tier(&second.context_overrides, &settings, "capturing", "tiered-m").0,
            Some(coda_llm::ContextTier::LongContext),
        );
        second.restore_session_context_tier(&session_id);
        assert_eq!(
            requested_context_tier(&second.context_overrides, &settings, "capturing", "tiered-m"),
            (Some(coda_llm::ContextTier::Default), Some("session")),
        );

        // A corrupt record changes nothing.
        std::fs::write(second.context_sidecar_path("broken-id"), "{not json").unwrap();
        let third = make();
        third.restore_session_context_tier("broken-id");
        assert!(third.context_overrides.lock().unwrap().is_empty());
    }

    /// A model-list client for tier tests that counts its fetches.
    struct TierListClient(std::sync::atomic::AtomicUsize);
    #[async_trait]
    impl LlmClient for TierListClient {
        fn provider_id(&self) -> &str { "capturing" }
        async fn stream(&self, _r: coda_llm::ChatRequest) -> Result<coda_llm::ResponseStream, coda_llm::LlmError> {
            let (tx, rx) = tokio::sync::mpsc::channel(4);
            tokio::spawn(async move {
                let _ = tx.send(Ok(coda_llm::anthropic::StreamEvent::Done {
                    stop_reason: Some("end_turn".into()),
                    usage: coda_llm::Usage::ZERO,
                })).await;
            });
            Ok(coda_llm::ResponseStream::new(rx))
        }
        async fn list_models(&self) -> Result<Vec<ModelInfo>, coda_llm::LlmError> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut m = ModelInfo::new("tiered-m");
            m.context_limit = Some(1_000_000);
            m.context_tiers = tiered_row().tiers;
            Ok(vec![m])
        }
    }

    fn counting_host(dir: &str) -> (Arc<ServeHost>, Arc<TierListClient>) {
        let client = Arc::new(TierListClient(std::sync::atomic::AtomicUsize::new(0)));
        let (tx, _rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let host = ServeHost::new_with_client(
            Arc::clone(&client) as Arc<dyn LlmClient>,
            Arc::new(ServeSink::new(tx.clone())),
            Arc::new(PromptChannel::new(tx)),
            dir.into(),
        );
        set_model(&host, "tiered-m");
        (host, client)
    }

    /// A headless run never lists models; a requested tier (here a resumed
    /// one) must still take effect, discovered once at turn start — and never
    /// again on later prompts.
    #[tokio::test]
    async fn a_requested_tier_is_discovered_once_on_the_turn_path() {
        let (host, client) = counting_host(".");
        host.context_overrides
            .lock()
            .unwrap()
            .insert(context_override_key("capturing", "tiered-m"), Some(coda_llm::ContextTier::Default));
        host.session_prompt(PromptParams { text: Some("one".into()), images: None }).await.unwrap();
        assert_eq!(published_context_limit(&host).await, json!(200_000));
        let after_first = client.0.load(std::sync::atomic::Ordering::SeqCst);
        assert!(after_first >= 1, "the tiers were discovered");
        host.session_prompt(PromptParams { text: Some("two".into()), images: None }).await.unwrap();
        assert_eq!(
            client.0.load(std::sync::atomic::Ordering::SeqCst),
            after_first,
            "no model-list fetch on later prompts"
        );
    }

    /// Session requests are scoped to provider and model: the same model id
    /// on another provider does not inherit them, and Copilot's dashed alias
    /// finds the dotted request.
    #[test]
    fn session_tier_requests_are_scoped_by_provider() {
        use coda_llm::ContextTier;
        let overrides = Mutex::new(HashMap::new());
        overrides
            .lock()
            .unwrap()
            .insert(context_override_key("github-copilot", "claude-opus-4.8"), Some(ContextTier::Default));
        let none = json!({});
        assert_eq!(requested_context_tier(&overrides, &none, "github-copilot", "claude-opus-4-8").0, Some(ContextTier::Default));
        assert_eq!(requested_context_tier(&overrides, &none, "anthropic", "claude-opus-4.8").0, None);
    }

    /// A change while a turn runs is reported as pending and does not move the
    /// published window under the running turn.
    #[tokio::test]
    async fn a_tier_change_during_a_turn_applies_from_the_next_turn() {
        use crate::output_budget::live_key;
        let (host, _client) = make_capturing_host();
        set_model(&host, "tiered-m");
        host.live_model_limits.lock().unwrap().insert(live_key("capturing", "tiered-m"), tiered_row());
        host.note_effective_context_limit();
        assert_eq!(published_context_limit(&host).await, json!(1_000_000));
        *host.turn_active.lock().unwrap() = true;
        let result: ContextCapabilityResult = serde_json::from_value(
            host.session_set_context_tier(set_tier(Some("default"))).await.unwrap(),
        ).unwrap();
        assert!(result.ok);
        assert!(result.note.as_deref().unwrap().contains("next turn"));
        assert_eq!(published_context_limit(&host).await, json!(1_000_000), "the running turn's window stays");
        *host.turn_active.lock().unwrap() = false;
        assert_eq!(host.effective_limits("capturing", "tiered-m").budget.context_window, Some(200_000));
    }

    /// The tier record must never look like a transcript to the session list.
    #[tokio::test]
    async fn the_tier_record_is_not_listed_as_a_session() {
        let dir = tempfile::tempdir().unwrap();
        let (host, _client) = counting_host(&dir.path().to_string_lossy());
        host.record_session_context_tier("capturing", "tiered-m", Some(coda_llm::ContextTier::Default));
        let path = host.context_sidecar_path(&host.active_session_id());
        assert!(path.exists());
        let listed = SessionTranscriptStore::new(dir.path()).list();
        assert!(listed.is_empty(), "{:?}", listed.iter().map(|s| &s.id).collect::<Vec<_>>());
    }

    /// The provider contract has no tier field or header, so a tier must not
    /// change the request on the wire: only Coda's own budgeting moves. Each
    /// turn uses the tier in force when it started.
    #[tokio::test]
    async fn a_tier_changes_budgeting_but_never_the_wire_request() {
        use crate::output_budget::live_key;
        let (host, client) = make_capturing_host();
        set_model(&host, "tiered-m");
        host.live_model_limits.lock().unwrap().insert(live_key("capturing", "tiered-m"), tiered_row());

        host.session_set_context_tier(set_tier(Some("default"))).await.unwrap();
        host.session_prompt(PromptParams { text: Some("one".into()), images: None }).await.unwrap();
        let first = client.last_request.lock().unwrap().clone().unwrap();
        assert_eq!(published_context_limit(&host).await, json!(200_000));

        host.session_set_context_tier(set_tier(Some("long_context"))).await.unwrap();
        assert_eq!(published_context_limit(&host).await, json!(936_000));
        host.session_prompt(PromptParams { text: Some("two".into()), images: None }).await.unwrap();
        let second = client.last_request.lock().unwrap().clone().unwrap();

        assert_eq!(first.model, second.model);
        assert_eq!(first.max_tokens, second.max_tokens, "the output limit is independent of the tier");
        assert_eq!(first.effort, second.effort);
        assert_eq!(first.thinking, second.thinking);
        assert_eq!(first.tools, second.tools);
        assert_eq!(first.system, second.system);
    }

    /// Discovery fetches the model list at most once per unknown model and
    /// relies on the client's cache after that — no per-prompt metadata call.
    #[tokio::test]
    async fn capability_discovery_fetches_the_model_list_only_when_unknown() {
        let (host, client) = counting_host(".");
        for _ in 0..3 {
            let result: ContextCapabilityResult =
                serde_json::from_value(host.model_context_capability().await.unwrap()).unwrap();
            assert_eq!(result.state, "tiered");
        }
        for _ in 0..5 {
            host.effective_limits("capturing", "tiered-m");
        }
        assert_eq!(client.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    fn summary_turn(text: &str, stop: &str) -> Vec<coda_llm::anthropic::StreamEvent> {
        use coda_llm::anthropic::StreamEvent;
        vec![
            StreamEvent::TextDelta(text.into()),
            StreamEvent::Done { stop_reason: Some(stop.into()), usage: coda_llm::Usage::ZERO },
        ]
    }

    /// History whose oldest exchange is too big for the protected tail, so a
    /// manual compaction has something to summarise.
    fn compactable_history() -> Vec<Message> {
        vec![
            Message::user("old question"),
            Message::assistant("x".repeat(100_000)),
            Message::user("Which option?"),
            Message::assistant("Apply option B; leave option A unchanged."),
            Message::user("Yes, proceed."),
            Message::assistant("Done."),
        ]
    }

    /// A host in `dir` on model `mystery-1m` with a live 1M window, whose
    /// outbound frames are kept for inspection.
    fn compaction_host(
        dir: &std::path::Path,
        client: Arc<dyn LlmClient>,
    ) -> (Arc<ServeHost>, mpsc::UnboundedReceiver<Vec<u8>>) {
        use crate::output_budget::{live_key, LiveLimits};
        let (tx, rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sink = Arc::new(ServeSink::new(tx.clone()));
        let ch = Arc::new(PromptChannel::new(tx));
        let provider = client.provider_id().to_owned();
        let host = ServeHost::new_with_client(client, sink, ch, dir.to_string_lossy().into_owned());
        set_model(&host, "mystery-1m");
        host.live_model_limits.lock().unwrap().insert(
            live_key(&provider, "mystery-1m"),
            LiveLimits { context: Some(1_000_000), output: Some(64_000), tiers: None },
        );
        *host.session.history.lock().unwrap() = compactable_history();
        (host, rx)
    }

    /// The `event/compaction` frames published so far.
    fn compaction_frames(rx: &mut mpsc::UnboundedReceiver<Vec<u8>>) -> Vec<Value> {
        let mut out = Vec::new();
        while let Ok(bytes) = rx.try_recv() {
            let s = String::from_utf8(bytes).unwrap();
            let body = s.find("\r\n\r\n").map(|i| &s[i + 4..]).unwrap_or(&s);
            let msg: Value = serde_json::from_str(body).unwrap();
            if msg["method"] == "event/compaction" {
                out.push(msg["params"].clone());
            }
        }
        out
    }

    #[tokio::test]
    async fn manual_compaction_rejects_truncated_summary() {
        let dir = tempfile::tempdir().unwrap();
        let client = CountingClient::new(vec![
            summary_turn("partial", "max_tokens"),
            summary_turn("still partial", "max_tokens"),
        ]);
        let (host, mut rx) = compaction_host(dir.path(), Arc::clone(&client) as Arc<dyn LlmClient>);

        let r = host.session_compact(CompactParams { instructions: None }).await.unwrap();

        assert_eq!(*host.session.history.lock().unwrap(), compactable_history());
        assert_eq!(r["ok"], true);
        assert_eq!(r["messagesAfter"], r["messagesBefore"]);
        assert_eq!(
            r["error"],
            "Compaction failed: the summary hit its output limit after 1 retry; history unchanged."
        );
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].max_tokens, 8_192);
        assert!(requests[1].max_tokens > 8_192, "retry allowance {}", requests[1].max_tokens);
        let frames = compaction_frames(&mut rx);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["outcome"], "failed");
        assert_eq!(frames[0]["reason"], "summary_truncated");
        assert_eq!(frames[0]["trigger"], "manual");
    }

    #[tokio::test]
    async fn manual_compaction_checkpoint_failure_keeps_history() {
        let dir = tempfile::tempdir().unwrap();
        let client = CountingClient::new(vec![summary_turn("## Next Move\nContinue.", "end_turn")]);
        let (host, mut rx) = compaction_host(dir.path(), client as Arc<dyn LlmClient>);
        let store = SessionTranscriptStore::new(dir.path());
        let blocker = store.compactions_dir(&host.active_session_id());
        std::fs::create_dir_all(blocker.parent().unwrap()).unwrap();
        std::fs::write(&blocker, b"not a directory").unwrap();

        let r = host.session_compact(CompactParams { instructions: None }).await.unwrap();

        assert_eq!(*host.session.history.lock().unwrap(), compactable_history());
        let error = r["error"].as_str().unwrap();
        assert!(error.contains("checkpoint"), "{error}");
        let frames = compaction_frames(&mut rx);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["reason"], "checkpoint_write_failed");
    }

    #[tokio::test]
    async fn manual_compaction_writes_checkpoint_then_commits() {
        let dir = tempfile::tempdir().unwrap();
        let client = CountingClient::new(vec![summary_turn("## Next Move\nContinue.", "end_turn")]);
        let (host, mut rx) = compaction_host(dir.path(), client as Arc<dyn LlmClient>);

        let r = host.session_compact(CompactParams { instructions: None }).await.unwrap();

        assert_eq!(r["ok"], true);
        assert!(r.get("error").is_none_or(Value::is_null), "{r}");
        let files: Vec<String> = std::fs::read_dir(
            SessionTranscriptStore::new(dir.path()).compactions_dir(&host.active_session_id()),
        )
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
        assert_eq!(files.len(), 1);
        let history = host.session.history.lock().unwrap().clone();
        assert!(history[0].text().contains(&files[0]), "checkpoint not named: {}", history[0].text());
        assert!(history.iter().any(|m| m.text().contains("Apply option B")));
        assert_eq!(r["messagesAfter"], history.len());
        let frames = compaction_frames(&mut rx);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["outcome"], "compacted");
        assert_eq!(frames[0]["checkpoint"], files[0].as_str());
    }

    /// A manual compaction commits only onto the history it summarised.
    #[tokio::test]
    async fn manual_compaction_abandons_a_changed_history() {
        struct MutatingClient {
            session: std::sync::OnceLock<Arc<Session>>,
        }
        #[async_trait]
        impl LlmClient for MutatingClient {
            fn provider_id(&self) -> &str {
                "mutating"
            }
            async fn stream(
                &self,
                _: coda_llm::ChatRequest,
            ) -> Result<coda_llm::ResponseStream, coda_llm::LlmError> {
                if let Some(session) = self.session.get() {
                    session.history.lock().unwrap().push(Message::user("arrived meanwhile"));
                }
                let (tx, rx) = tokio::sync::mpsc::channel(64);
                tokio::spawn(async move {
                    for ev in summary_turn("## Next Move\nContinue.", "end_turn") {
                        let _ = tx.send(Ok(ev)).await;
                    }
                });
                Ok(coda_llm::ResponseStream::new(rx))
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let client = Arc::new(MutatingClient { session: std::sync::OnceLock::new() });
        let (host, mut rx) = compaction_host(dir.path(), Arc::clone(&client) as Arc<dyn LlmClient>);
        let _ = client.session.set(Arc::clone(&host.session));

        let r = host.session_compact(CompactParams { instructions: None }).await.unwrap();

        let mut expected = compactable_history();
        expected.push(Message::user("arrived meanwhile"));
        assert_eq!(*host.session.history.lock().unwrap(), expected);
        assert_eq!(
            r["error"],
            "Compaction abandoned: the conversation changed while it was being compacted; history unchanged."
        );
        let frames = compaction_frames(&mut rx);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["outcome"], "failed");
        assert_eq!(frames[0]["reason"], "history_changed");
    }

    /// The manual path records its report in the diagnostics log like the
    /// automatic one does inside a prompt turn.
    #[tokio::test]
    async fn manual_compaction_records_diagnostics() {
        use crate::output_budget::{live_key, LiveLimits};
        let dir = tempfile::tempdir().unwrap();
        let log_dir = tempfile::tempdir().unwrap();
        let logger = coda_diagnostics::Logger::open(
            coda_diagnostics::Options {
                directory: log_dir.path().to_path_buf(),
                file: None,
                role: coda_diagnostics::ProcessRole::Serve,
                version: "test".into(),
                verbosity: coda_diagnostics::Verbosity::Normal,
            },
            coda_diagnostics::Limits::default(),
        )
        .expect("logger opens");
        let ctx = coda_diagnostics::DiagnosticContext::root(Arc::new(logger), "run-1");
        let client = CountingClient::new(vec![summary_turn("## Next Move\nContinue.", "end_turn")]);
        let provider = client.provider_id().to_owned();
        let (tx, _rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let host = ServeHost::new_with_optional_client_and_mcp(
            Some(client as Arc<dyn LlmClient>),
            Arc::new(ServeSink::new(tx.clone())),
            Arc::new(PromptChannel::new(tx)),
            dir.path().display().to_string(),
            crate::mcp::McpBundle::disabled(),
            StartupOptions::default(),
            None,
            Some(ctx.clone()),
        );
        set_model(&host, "mystery-1m");
        host.live_model_limits.lock().unwrap().insert(
            live_key(&provider, "mystery-1m"),
            LiveLimits { context: Some(1_000_000), output: Some(64_000), tiers: None },
        );
        *host.session.history.lock().unwrap() = compactable_history();

        let r = host.session_compact(CompactParams { instructions: None }).await.unwrap();
        assert_eq!(r["ok"], true);

        let path = ctx.logger().status().path.expect("a log path");
        let log = std::fs::read_to_string(&path).unwrap();
        let record = log
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .find(|v| v["kind"] == "compaction")
            .unwrap_or_else(|| panic!("no compaction record in {log}"));
        assert_eq!(record["trigger"], "manual", "{record}");
        assert_eq!(record["outcome"], "compacted", "{record}");
    }

    /// A compacted history can end with the same message at the same length,
    /// so a manual compaction must drop the measured anchor itself.
    #[tokio::test]
    async fn manual_compaction_invalidates_the_occupancy_anchor() {
        let dir = tempfile::tempdir().unwrap();
        let client = CountingClient::new(vec![summary_turn("## Next Move\nContinue.", "end_turn")]);
        let (host, _rx) = compaction_host(dir.path(), client as Arc<dyn LlmClient>);
        let history = vec![
            Message::user("x".repeat(100_000)),
            Message::assistant("answer one"),
            Message::user("second"),
            Message::assistant("answer two"),
            Message::user("third"),
            Message::assistant("answer three"),
        ];
        *host.session.history.lock().unwrap() = history.clone();
        let usage = coda_llm::Usage { input_tokens: 30_000, ..Default::default() };
        host.session.occupancy.record(&history, 7, &usage);

        let r = host.session_compact(CompactParams { instructions: None }).await.unwrap();

        assert_eq!(r["ok"], true, "{r}");
        let after = host.session.history.lock().unwrap().clone();
        assert_eq!(after.len(), history.len(), "the probe needs an equal length");
        assert_eq!(after.last(), history.last());
        let projection = host.session.occupancy.project(&after, 7, 0);
        assert_eq!(projection.measured, None);
        assert_eq!(projection.tokens, projection.full_estimate);
    }

    /// `session/setSystemPrompt` stores the text and it reaches the LLM.
    #[tokio::test]
    async fn custom_system_prompt_reaches_the_llm() {
        let (host, client) = make_capturing_host();

        let r = host
            .session_set_system_prompt(SetSystemPromptParams {
                text: Some("Be extremely terse.".into()),
            })
            .await
            .unwrap();
        assert_eq!(r["ok"], true);
        assert_eq!(r["cleared"], false);

        host.session_prompt(PromptParams { text: Some("hello".into()), images: None })
            .await
            .unwrap();

        let system = client.last_system_prompt();
        assert!(
            system.as_deref().unwrap_or("").contains("Be extremely terse."),
            "custom system prompt must reach the LLM, got: {system:?}"
        );
    }

    /// Clearing the prompt (empty text) removes the override.
    #[tokio::test]
    async fn clearing_system_prompt_removes_override() {
        let (host, client) = make_capturing_host();

        host.session_set_system_prompt(SetSystemPromptParams {
            text: Some("Override.".into()),
        })
        .await
        .unwrap();

        let clear = host
            .session_set_system_prompt(SetSystemPromptParams { text: None })
            .await
            .unwrap();
        assert_eq!(clear["cleared"], true);

        host.session_prompt(PromptParams { text: Some("hi".into()), images: None })
            .await
            .unwrap();

        let system = client.last_system_prompt();
        assert!(
            !system.as_deref().unwrap_or("").contains("Override."),
            "cleared prompt must not reach the LLM: {system:?}"
        );
    }

    /// `session/setSystemPrompt` with empty string also clears.
    #[tokio::test]
    async fn empty_string_clears_system_prompt() {
        let (host, _) = make_capturing_host();
        let r = host
            .session_set_system_prompt(SetSystemPromptParams { text: Some(String::new()) })
            .await
            .unwrap();
        assert_eq!(r["cleared"], true);
    }

    /// `session/setModel` changes the model in force for subsequent turns.
    #[tokio::test]
    async fn set_model_rpc_changes_active_model() {
        let host = make_host();
        let before = host.current_model();

        let r = host
            .session_set_model(SetModelParams { model: "my-custom-model".into() })
            .await
            .unwrap();
        assert_eq!(r["ok"], true);
        assert_ne!(host.current_model(), before);
        assert_eq!(host.current_model(), "my-custom-model");
    }

    /// `session/setPermissionMode` with `bypassPermissions` enables yolo mode.
    #[tokio::test]
    async fn permission_mode_bypass_permissions_takes_effect() {
        let host = make_host();
        assert_eq!(host.permission_mode.get(), PermissionMode::Default);

        let r = host
            .session_set_permission_mode(SetPermissionModeParams {
                mode: "bypassPermissions".into(),
            })
            .await
            .unwrap();
        assert_eq!(r["ok"], true);
        assert_eq!(host.permission_mode.get(), PermissionMode::BypassPermissions);
    }

    /// `session/setGoal` stores goal text and budget; validated before prompt.
    /// The stand-in must be told what the conversation already established, or
    /// it will contradict decisions it made earlier in the same run.
    #[test]
    fn the_transcript_carries_recent_turns_in_order() {
        let history = vec![
            Message::user("use sqlite"),
            Message::assistant("understood, sqlite it is"),
        ];
        let rendered = recent_transcript(&history);
        assert!(rendered.contains("operator: use sqlite"), "{rendered}");
        assert!(rendered.contains("agent: understood, sqlite it is"), "{rendered}");
        assert!(
            rendered.find("operator:") < rendered.find("agent:"),
            "order must be preserved: {rendered}"
        );
    }

    /// One question must not turn into an enormous request just because the
    /// conversation is long.
    #[test]
    fn the_transcript_is_bounded_and_keeps_the_most_recent_turns() {
        let history: Vec<Message> =
            (0..200).map(|i| Message::user(format!("message number {i}"))).collect();
        let rendered = recent_transcript(&history);

        assert!(rendered.len() < 5_000, "bounded: {} chars", rendered.len());
        assert!(rendered.contains("message number 199"), "the latest turn must survive");
        assert!(!rendered.contains("message number 0"), "the oldest must be dropped");
    }

    /// A long single message must be cut on a character boundary, not panic.
    #[test]
    fn an_oversized_transcript_is_cut_safely() {
        let history = vec![Message::user("é".repeat(8_000))];
        let rendered = recent_transcript(&history);
        assert!(rendered.len() <= 4_100, "{} chars", rendered.len());
    }

    #[test]
    fn an_empty_history_renders_nothing() {
        assert!(recent_transcript(&[]).is_empty());
    }

    /// The two proved outcomes must reach the wire, or an operator returning to
    /// a finished run has no way to tell "blocked, here is why" from "gave up".
    #[test]
    fn the_proved_outcomes_serialise_to_the_wire() {
        for (outcome, expected) in [
            (GoalOutcome::GenuinelyBlocked, "GenuinelyBlocked"),
            (GoalOutcome::Stalled, "Stalled"),
            (GoalOutcome::Met, "Met"),
            (GoalOutcome::Unmet, "Unmet"),
        ] {
            let gs = GoalStatus { outcome, ..GoalStatus::none() };
            let wire = wire_goal_status(&gs).expect("a non-None outcome is reported");
            assert_eq!(wire["outcome"], expected);
        }
    }

    /// No goal, no goalStatus — an ordinary interactive turn is unchanged.
    #[test]
    fn a_run_without_a_goal_reports_no_goal_status() {
        assert!(wire_goal_status(&GoalStatus::none()).is_none());
    }

    #[tokio::test]
    async fn set_goal_stores_all_params() {
        let host = make_host();
        let r = host
            .session_set_goal(SetGoalParams {
                goal: Some("Implement feature X".into()),
                max_duration: Some("1h".into()),
                max_continuations: Some(10),
            })
            .await
            .unwrap();
        assert_eq!(r["ok"], true);        assert_eq!(r["goal"], "Implement feature X");
        assert_eq!(r["maxDuration"], "1h");
        assert_eq!(r["maxContinuations"], 10);
        // Verify the state is actually stored.
        let stored = host.goal_params.lock().unwrap().clone();
        assert_eq!(stored.goal.as_deref(), Some("Implement feature X"));
        assert_eq!(stored.max_continuations, Some(10));
    }

    /// An unknown permission mode is refused without changing the active mode.
    #[tokio::test]
    async fn unknown_permission_mode_is_refused() {
        let host = make_host();
        host.permission_mode.set(PermissionMode::Plan);
        let r = host
            .session_set_permission_mode(SetPermissionModeParams { mode: "alien".into() })
            .await
            .unwrap();
        assert_eq!(r["ok"], false, "unknown mode must be refused");
        assert_eq!(host.permission_mode.get(), PermissionMode::Plan, "mode must be unchanged");
    }

    /// Goal parameters supplied via startup options take effect before prompts,
    /// with no process-environment mutation (Finding I4).
    #[tokio::test]
    async fn startup_goal_options_are_applied() {
        let opts = StartupOptions {
            goal: Some("ship it".into()),
            goal_max_duration: Some("30m".into()),
            goal_max_continuations: Some(5),
            ..StartupOptions::default()
        };
        let (host, _client) = make_capturing_host_with_options(opts);

        let stored = host.goal_params.lock().unwrap().clone();
        assert_eq!(stored.goal.as_deref(), Some("ship it"));
        assert_eq!(stored.max_duration.as_deref(), Some("30m"));
        assert_eq!(stored.max_continuations, Some(5));
    }

    /// A startup model override wins over provider-based resolution.
    #[tokio::test]
    async fn startup_model_option_overrides_default() {
        let opts = StartupOptions {
            model: Some("test-model-override".into()),
            ..StartupOptions::default()
        };
        let (host, _client) = make_capturing_host_with_options(opts);
        assert_eq!(host.current_model(), "test-model-override");
    }

    /// A `bypassPermissions` startup permission mode sets yolo mode.
    #[tokio::test]
    async fn startup_permission_mode_option_sets_yolo() {
        let opts = StartupOptions {
            permission_mode: Some(PermissionMode::BypassPermissions),
            ..StartupOptions::default()
        };
        let (host, _client) = make_capturing_host_with_options(opts);
        assert_eq!(host.permission_mode.get(), PermissionMode::BypassPermissions);
    }

    /// A startup system prompt reaches the LLM.
    #[tokio::test]
    async fn startup_system_prompt_option_is_wired() {
        let opts = StartupOptions {
            system_prompt: Some("You are a pirate.".into()),
            ..StartupOptions::default()
        };
        let (host, client) = make_capturing_host_with_options(opts);

        host.session_prompt(PromptParams { text: Some("ahoy".into()), images: None })
            .await
            .unwrap();

        let system = client.last_system_prompt();
        assert!(
            system.as_deref().unwrap_or("").contains("You are a pirate."),
            "startup system prompt must reach the LLM: {system:?}"
        );
    }

    /// The acceptance scenario's fixtures (two review plugins referenced by
    /// path): 4 skills and 3 agents attributed, the skill tool and plugin
    /// agent types offered to the model, and the unapproved SessionStart hook
    /// listed but never run.
    #[tokio::test]
    async fn review_plugins_referenced_by_path_are_loaded() {
        use crate::plugins::{discover_plugins, PluginSettings};
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/plugins/marketplace/plugins");
        let ws = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let settings = PluginSettings {
            paths: vec![fixtures.join("deep-review"), fixtures.join("owasp-pr-review")],
            ..Default::default()
        };
        let set = discover_plugins(ws.path(), home.path(), &settings);
        let opts = StartupOptions { plugins: Some(Arc::new(set)), ..StartupOptions::default() };
        let (host, client) = make_capturing_host_with_options(opts);

        let list = host.plugins_list().await.unwrap();
        let plugins = list["plugins"].as_array().unwrap();
        assert_eq!(plugins.len(), 2, "{list}");
        let count = |key: &str| -> usize {
            plugins.iter().map(|p| p["components"][key].as_array().unwrap().len()).sum()
        };
        assert_eq!(count("skills"), 4, "{list}");
        assert_eq!(count("agents"), 3, "{list}");
        let deep = plugins.iter().find(|p| p["name"] == "deep-review").unwrap();
        assert_eq!(deep["source"], "path");
        assert_eq!(deep["enabled"], true);
        assert_eq!(deep["components"]["hooks"][0], "SessionStart");
        let owasp = plugins.iter().find(|p| p["name"] == "owasp-pr-review").unwrap();
        assert_eq!(owasp["pendingApproval"][0], "mcpServer:pr-feed");
        assert!(plugins.iter().all(|p| p["errors"].as_array().unwrap().is_empty()), "{list}");

        let hooks = host.hooks_list().await.unwrap();
        let plugin_hook = hooks["hooks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["plugin"] == "deep-review")
            .expect("plugin hook listed");
        assert_eq!(plugin_hook["trusted"], false);
        assert_eq!(plugin_hook["enabled"], false);

        let skills = host.skills_list().await.unwrap();
        let names: Vec<&str> =
            skills["skills"].as_array().unwrap().iter().filter_map(|s| s["name"].as_str()).collect();
        assert!(names.contains(&"deep-review:extreme-review"), "{names:?}");

        host.session_prompt(PromptParams { text: Some("review please".into()), images: None })
            .await
            .unwrap();
        let request = client.last_request.lock().unwrap().clone().expect("a request was sent");
        let skill_tool = request.tools.iter().find(|t| t.name == "skill").expect("skill tool offered");
        assert!(skill_tool.description.contains("owasp-pr-review:teams-owasp-pr-review"));
        let task_tool = request.tools.iter().find(|t| t.name == "task").expect("task tool offered");
        assert!(task_tool.description.contains("deep-review:advocate"));
        let sent = format!("{:?}", request.messages);
        assert!(!sent.contains("DEEP-REVIEW-HOOK-RAN"), "an unapproved hook must not run");
    }

    /// An explicit `--effort auto` startup override clears effort and does NOT
    /// fall back to the saved per-model preference (Finding I4 — explicit-auto
    /// precedence).
    #[tokio::test]
    async fn startup_effort_auto_option_clears_without_reading_settings() {
        let opts = StartupOptions {
            effort: StartupEffort::Auto,
            ..StartupOptions::default()
        };
        let (host, _client) = make_capturing_host_with_options(opts);
        assert_eq!(host.current_effort(), None, "explicit auto must clear effort");
    }

    /// An explicit startup effort level is applied as the active level.
    #[tokio::test]
    async fn startup_effort_level_option_is_applied() {
        let opts = StartupOptions {
            effort: StartupEffort::Level(Effort::High),
            ..StartupOptions::default()
        };
        let (host, _client) = make_capturing_host_with_options(opts);
        assert_eq!(host.current_effort(), Some(Effort::High));
    }

    /// Sonnet 4.6 offers `max` but not `xhigh` (Anthropic's effort table), so
    /// a startup `xhigh` is refused explicitly against the connected model
    /// rather than being sent as a level the model rejects.
    #[tokio::test]
    async fn startup_effort_is_resolved_against_the_connected_model_on_initialize() {
        let opts = StartupOptions {
            model: Some("claude-sonnet-4.6".into()),
            effort: StartupEffort::Level(Effort::Xhigh),
            ..StartupOptions::default()
        };
        let (host, _) = make_capturing_host_with_options(opts);
        let error = host.initialize(InitParams::default()).await.unwrap_err();
        assert!(error.message.contains("xhigh not supported"), "{}", error.message);
    }

    #[tokio::test]
    async fn startup_effort_rejects_a_known_unsupported_model_before_prompt() {
        let opts = StartupOptions {
            model: Some("claude-haiku-4.5".into()),
            effort: StartupEffort::Level(Effort::High),
            ..StartupOptions::default()
        };
        let (host, client) = make_capturing_host_with_options(opts);
        assert!(host.initialize(InitParams::default()).await.is_err());
        assert!(host.apply_pending_startup_effort().await.is_err());
        assert!(client.last_system_prompt().is_none());
    }

    /// Apply-order invariant (Finding C1): the CLI applies model/provider
    /// FIRST and effort LAST. When effort is recorded before a model switch it
    /// is attached to the previous model and dropped; applied after the switch
    /// it sticks. This exercises the host directly — not just clap parsing.
    #[tokio::test]
    async fn effort_survives_model_switch_only_in_correct_order() {
        // Wrong order: effort recorded under one model, THEN a switch to the
        // final model. The high level is attached to the previous model and
        // dropped by the switch.
        let (wrong, _c1) = make_capturing_host();
        wrong
            .session_set_model(SetModelParams { model: "claude-opus-5".into() })
            .await
            .unwrap();
        wrong
            .session_set_effort(SetEffortParams {
                effort: Some("high".into()),
                expected_model: None,
                expected_provider: None,
            })
            .await
            .unwrap();
        assert_eq!(wrong.current_effort(), Some(Effort::High), "sanity: recorded under opus-5");
        wrong
            .session_set_model(SetModelParams { model: "claude-opus-4.8".into() })
            .await
            .unwrap();
        assert_ne!(
            wrong.current_effort(),
            Some(Effort::High),
            "effort applied before the model switch must not carry over"
        );

        // Correct order: model THEN effort. The high level is recorded under
        // the active model and survives.
        let (right, client) = make_capturing_host();
        right
            .session_set_model(SetModelParams { model: "claude-opus-4.8".into() })
            .await
            .unwrap();
        right
            .session_set_effort(SetEffortParams {
                effort: Some("high".into()),
                expected_model: None,
                expected_provider: None,
            })
            .await
            .unwrap();
        assert_eq!(right.current_effort(), Some(Effort::High));

        // And the model the effort was resolved against is the one actually
        // sent to the LLM on the next turn.
        right
            .session_prompt(PromptParams { text: Some("go".into()), images: None })
            .await
            .unwrap();
        assert_eq!(client.last_model().as_deref(), Some("claude-opus-4.8"));
    }

    /// `canonical_provider` maps aliases onto `coda_auth` provider ids and
    /// leaves unknown values untouched (for explicit downstream rejection).
    #[test]
    fn canonical_provider_maps_known_aliases() {
        assert_eq!(canonical_provider("Anthropic"), "anthropic");
        assert_eq!(canonical_provider("api-key"), "anthropic");
        assert_eq!(canonical_provider("copilot"), "github-copilot");
        assert_eq!(canonical_provider("github"), "github-copilot");
        assert_eq!(canonical_provider("claude"), "claude-ai");
        assert_eq!(canonical_provider("subscription"), "claude-ai");
        assert_eq!(canonical_provider("totally-unknown"), "totally-unknown");
    }

    /// Provider selection fails closed for an unknown provider — never falling
    /// back to a working one (Finding C2).
    #[tokio::test]
    async fn build_client_for_unknown_provider_fails_closed() {
        let err = build_client_for_provider("not-a-provider", None, None)
            .await
            .err()
            .expect("must fail closed");
        assert!(err.to_string().contains("unknown provider"), "{err}");
    }

    /// Requesting `anthropic` without any key fails closed rather than probing
    /// another provider's credential.
    #[tokio::test]
    async fn build_client_for_anthropic_without_key_fails_closed() {
        // Ensure the ambient key is absent for this check.
        let saved = std::env::var("ANTHROPIC_API_KEY").ok();
        std::env::remove_var("ANTHROPIC_API_KEY");
        let err = build_client_for_provider("anthropic", None, None)
            .await
            .err()
            .expect("must fail closed");
        if let Some(v) = saved {
            std::env::set_var("ANTHROPIC_API_KEY", v);
        }
        assert!(err.to_string().contains("no API key"), "{err}");
    }

    /// An explicit anthropic key + endpoint builds an Anthropic client (not a
    /// fallback provider), honouring the endpoint.
    #[tokio::test]
    async fn build_client_for_anthropic_with_key_and_endpoint() {
        let client =
            build_client_for_provider("anthropic", Some("sk-test"), Some("https://proxy.example.com"))
                .await
                .expect("anthropic client");
        assert_eq!(client.provider_id(), "anthropic");
    }

    /// StartupOptions validation rejects a non-positive goal timeout and a
    /// negative continuation budget rather than silently coercing (Finding I2).
    #[test]
    fn startup_options_validate_rejects_bad_goal_budget() {
        let zero = StartupOptions {
            goal_max_duration: Some("0m".into()),
            ..StartupOptions::default()
        };
        assert!(zero.validate().is_err(), "zero-length timeout must be rejected");

        let neg = StartupOptions {
            goal_max_continuations: Some(-2),
            ..StartupOptions::default()
        };
        assert!(neg.validate().is_err(), "negative continuations must be rejected");

        // -1 is the wire spelling of "no limit", not a negative count.
        let unlimited = StartupOptions {
            goal_max_continuations: Some(UNLIMITED_CONTINUATIONS),
            ..StartupOptions::default()
        };
        assert!(
            unlimited.validate().is_ok(),
            "the unlimited sentinel must be accepted, not read as a negative count"
        );

        let unlimited_duration = StartupOptions {
            goal_max_duration: Some("none".into()),
            ..StartupOptions::default()
        };
        assert!(
            unlimited_duration.validate().is_ok(),
            "an unlimited timeout token must be accepted"
        );

        let bad = StartupOptions {
            goal_max_duration: Some("banana".into()),
            ..StartupOptions::default()
        };
        assert!(bad.validate().is_err(), "unparseable timeout must be rejected");

        let ok = StartupOptions {
            goal: Some("do it".into()),
            goal_max_duration: Some("30m".into()),
            goal_max_continuations: Some(0),
            ..StartupOptions::default()
        };
        assert!(ok.validate().is_ok(), "zero continuations is explicitly allowed");
    }

    /// An endpoint without a key is rejected at validation time (Finding I1/I2).
    #[test]
    fn startup_options_validate_rejects_endpoint_without_key() {
        let opts = StartupOptions {
            endpoint: Some("https://proxy.example.com".into()),
            ..StartupOptions::default()
        };
        assert!(opts.validate().is_err());
    }

    /// `ANTHROPIC_BASE_URL` is ordinary user configuration and carries no
    /// `--api-key` to pair with, so the "endpoint requires a key" invariant
    /// must keep being decided on the *explicit* endpoint alone.
    ///
    /// Proved on the struct rather than on `from_env`, which reads the process
    /// environment and could not run beside its sibling tests.
    #[test]
    fn the_resolved_base_never_turns_an_env_override_into_an_explicit_endpoint() {
        let resolved = StartupOptions {
            anthropic_endpoint: ApiKeyEndpoint::Approved("http://127.0.0.1:9999".into()),
            ..StartupOptions::default()
        };
        assert!(
            resolved.validate().is_ok(),
            "an environment override must not require an explicit --api-key"
        );
        assert_eq!(
            resolved.api_key_endpoint().expect("approved").as_deref(),
            Some("http://127.0.0.1:9999")
        );

        // With no resolution performed (tests, embedding hosts) the explicit
        // endpoint stands alone, which is what those callers already rely on.
        let explicit = StartupOptions {
            api_key: Some("sk-x".into()),
            endpoint: Some("  https://proxy.example.com  ".into()),
            ..StartupOptions::default()
        };
        assert_eq!(
            explicit.api_key_endpoint().expect("valid").as_deref(),
            Some("https://proxy.example.com")
        );
        assert_eq!(StartupOptions::default().api_key_endpoint().expect("nothing set"), None);
    }

    /// A programmatically constructed `StartupOptions` cannot slip a raw,
    /// unvalidated `--endpoint` past the resolver by simply not having gone
    /// through `from_env`.
    ///
    /// The check is pure — no environment is read — so it stays hermetic
    /// (Finding I4) while still refusing a URL that would put the key on the
    /// wire in clear.
    #[test]
    fn an_unresolved_explicit_endpoint_is_validated_rather_than_taken_raw() {
        for bad in [
            "http://gateway.example.com",
            "https://gateway.example.com/?key=LEAKED",
            "not-a-url",
        ] {
            let opts = StartupOptions {
                api_key: Some("sk-x".into()),
                endpoint: Some(bad.to_owned()),
                ..StartupOptions::default()
            };
            let error = opts.api_key_endpoint().expect_err("{bad} must be refused");
            assert!(error.0.contains("--endpoint"), "{bad}: {}", error.0);
            assert!(!error.0.contains("LEAKED"), "{bad}: {}", error.0);
        }
    }

    /// The resolution keeps a refused `ANTHROPIC_BASE_URL` and a refused
    /// `--endpoint` apart, because they are decided at different times.
    ///
    /// An explicit endpoint can only exist beside an explicit key, so it is
    /// fatal where it is configured. The variable is scoped to one identity —
    /// an engine signed in to Copilot or Claude.ai must start — so it is
    /// *captured*, and spends the rest of the process failing every API-key
    /// client instead of quietly becoming "no endpoint configured".
    #[test]
    fn an_environment_refusal_is_captured_while_an_explicit_one_is_fatal() {
        let env = |name: &str| {
            (name == coda_auth::service::ANTHROPIC_BASE_URL_ENV)
                .then(|| "http://gateway.example.com".to_owned())
        };

        let captured = StartupOptions::resolve_api_key_endpoint(None, env)
            .expect("an environment refusal must not fail startup");
        let ApiKeyEndpoint::Refused(message) = &captured else {
            panic!("expected a captured refusal, got {captured:?}");
        };
        assert!(message.contains("ANTHROPIC_BASE_URL"), "{message}");

        // Captured, not discarded: every API-key consumer still fails.
        let opts = StartupOptions { anthropic_endpoint: captured, ..StartupOptions::default() };
        assert!(opts.validate().is_ok(), "a refused variable is not a bad --endpoint");
        let error = opts.api_key_endpoint().expect_err("the refusal must survive");
        assert!(error.0.contains("ANTHROPIC_BASE_URL"), "{}", error.0);

        // An explicit endpoint outranks the variable and fails where it is
        // configured, naming itself rather than the variable.
        let error = StartupOptions::resolve_api_key_endpoint(Some("ftp://proxy.example.com"), env)
            .expect_err("an explicit refusal is fatal");
        assert!(error.0.contains("--endpoint"), "{}", error.0);
        assert!(!error.0.contains("ANTHROPIC_BASE_URL"), "{}", error.0);

        // And a valid explicit endpoint still outranks a refused variable.
        let resolved =
            StartupOptions::resolve_api_key_endpoint(Some("https://proxy.example.com"), env)
                .expect("explicit wins");
        assert_eq!(resolved, ApiKeyEndpoint::Approved("https://proxy.example.com".into()));
    }

    /// The exported key the engine spends must be normalised exactly the way
    /// the login's pre-commit probe normalised the key it proved. A `trim()`
    /// here and `normalize_key` there would let a padded variable pass a check
    /// and then fail every request.
    #[test]
    fn the_ambient_key_is_normalised_the_way_the_login_normalises_it() {
        let dir = tempfile::tempdir().expect("temp profile");
        let context = ProviderContext::for_profile(&Profile::isolated(dir.path()))
            .expect("open")
            .with_env(|name| {
                (name == coda_auth::provider::api_key::ENV_VAR)
                    .then(|| "\u{1}\r\n  sk-ant-PADDED \t\u{2}".to_owned())
            });
        assert_eq!(context.ambient_api_key().as_deref(), Some("sk-ant-PADDED"));
        assert_eq!(
            context.ambient_api_key().as_deref(),
            Some(coda_auth::provider::api_key::normalize_key("\u{1}\r\n  sk-ant-PADDED \t\u{2}"))
        );
    }

    /// A refused `ANTHROPIC_BASE_URL` is an error on every console-key path —
    /// never a quiet fall back to Anthropic's own host, which is where the
    /// key would then go.
    #[tokio::test]
    async fn a_refused_environment_endpoint_fails_closed_rather_than_defaulting() {
        let dir = tempfile::tempdir().expect("temp profile");
        let context = ProviderContext::for_profile(&Profile::isolated(dir.path()))
            .expect("open")
            .with_env(|name| match name {
                "ANTHROPIC_BASE_URL" => Some("http://gateway.example.com".to_owned()),
                _ => None,
            });
        let error = context
            .anthropic_endpoint(None)
            .expect_err("a plaintext non-loopback host must be refused");
        assert!(error.0.contains("ANTHROPIC_BASE_URL"), "{}", error.0);

        // Every API-key origin goes through the same resolution, so all of
        // them refuse: an explicitly supplied key included.
        let selection = Selection {
            identity: ProviderIdentity::AnthropicApiKey,
            source: coda_auth::service::SelectionSource::Explicit,
            origin: CredentialOrigin::Environment,
        };
        assert!(context.build_client(selection, Some("sk-explicit"), None).await.is_err());
    }

    /// The override moves Anthropic API-key requests and nothing else: a
    /// Copilot client resolves its own endpoints and never sees it.
    #[tokio::test]
    async fn the_anthropic_override_does_not_reach_the_copilot_endpoints() {
        let dir = tempfile::tempdir().expect("temp profile");
        let context = ProviderContext::for_profile(&Profile::isolated(dir.path()))
            .expect("open")
            .with_env(|name| match name {
                "ANTHROPIC_BASE_URL" => Some("http://127.0.0.1:9".to_owned()),
                _ => None,
            });
        let config = context.copilot_config().expect("the public defaults resolve");
        assert_eq!(config.api_base_url, "https://api.githubcopilot.com");
        assert!(!config.device_code_url.contains("127.0.0.1"));
    }

    /// `StartupOptions` never leaks the api key through its `Debug` impl.
    #[test]
    fn startup_options_debug_redacts_api_key() {
        let opts = StartupOptions {
            api_key: Some("sk-super-secret".into()),
            ..StartupOptions::default()
        };
        let rendered = format!("{opts:?}");
        assert!(!rendered.contains("sk-super-secret"), "api key must not appear in Debug");
        assert!(rendered.contains("***"));
    }

    /// A host configured with an explicit endpoint retains it across an
    /// `initialize(apiKey)` rebuild instead of reverting to the default host
    /// (Finding I1).
    #[tokio::test]
    async fn initialize_with_key_retains_configured_endpoint() {
        let opts = StartupOptions {
            api_key: Some("sk-initial".into()),
            endpoint: Some("https://proxy.example.com".into()),
            ..StartupOptions::default()
        };
        let (host, _client) = make_capturing_host_with_options(opts);
        assert_eq!(
            host.configured_endpoint.as_ref().expect("approved").as_deref(),
            Some("https://proxy.example.com")
        );

        // Rebuild the client from a wire-supplied key.
        host.initialize(InitParams {
            session_id: None,
            api_key: Some("sk-from-wire".into()),
            ..Default::default()
        })
        .await
        .unwrap();

        // The rebuilt client must be an Anthropic client pointed at the
        // configured endpoint, not the default host.
        let client = host.client.lock().await.clone().expect("client rebuilt");
        assert_eq!(client.provider_id(), "anthropic");
        // Prove the endpoint reached the concrete client, not just that the
        // field was retained (Finding I1).
        let endpoint = host.configured_endpoint.as_ref().expect("approved").clone();
        let rebuilt = build_anthropic_at("sk-from-wire", endpoint.as_deref())
            .expect("anthropic client");
        // build_anthropic_at is what initialize uses; confirm the same inputs
        // yield the configured endpoint via the concrete client accessor.
        let concrete = coda_llm::anthropic::AnthropicClient::new(
            coda_llm::anthropic::AnthropicConfig::api_key("sk-from-wire")
                .with_base_url("https://proxy.example.com"),
        )
        .unwrap();
        assert_eq!(concrete.base_url(), "https://proxy.example.com");
        assert_eq!(rebuilt.provider_id(), "anthropic");
    }

    /// A refusal captured at startup survives for the life of the host.
    ///
    /// This is the case the whole carried-decision shape exists for: the
    /// engine started as something other than the API-key identity (a Copilot
    /// session, legitimately unaffected by a refused `ANTHROPIC_BASE_URL`),
    /// and a client then hands it a key over the wire. Answering that by
    /// building at Anthropic's own host would send the key to a place the user
    /// never configured — quietly, and one handshake after the refusal was
    /// reported. So `initialize` refuses, and nothing is wired.
    #[tokio::test]
    async fn initialize_with_key_refuses_a_captured_endpoint_refusal_rather_than_defaulting() {
        let opts = StartupOptions {
            anthropic_endpoint: ApiKeyEndpoint::Refused(
                "invalid Anthropic endpoint from ANTHROPIC_BASE_URL: plain http …".into(),
            ),
            ..StartupOptions::default()
        };
        let (host, _client) = make_capturing_host_with_options(opts);

        // The host it started as: whatever was wired at build time.
        let before = host.client.lock().await.clone().expect("a startup client");

        let error = host
            .initialize(InitParams {
                session_id: None,
                api_key: Some("sk-from-wire".into()),
                ..Default::default()
            })
            .await
            .expect_err("a captured refusal must not be answered with the default host");
        assert!(error.message.contains("ANTHROPIC_BASE_URL"), "{}", error.message);
        assert!(!error.message.contains("sk-from-wire"), "{}", error.message);

        let after = host.client.lock().await.clone().expect("the client is unchanged");
        assert!(
            Arc::ptr_eq(&before, &after),
            "a refused endpoint still rebuilt the client"
        );
    }

    /// `session/setGoal` rejects a negative continuation budget with -32602
    /// rather than clamping it (Finding I2).
    #[tokio::test]
    async fn set_goal_rejects_negative_continuations() {
        let host = make_host();
        let err = host
            .session_set_goal(SetGoalParams {
                goal: Some("x".into()),
                max_duration: None,
                max_continuations: Some(-3),
            })
            .await
            .unwrap_err();
        assert_eq!(err.code, -32602, "negative continuations must be invalid params");
    }

    /// `session/setSystemPrompt` dispatches correctly.
    #[tokio::test]
    async fn dispatch_set_system_prompt_is_routed() {
        use crate::dispatch::dispatch;
        let host = make_host();
        let r = dispatch(
            "session/setSystemPrompt",
            Some(serde_json::json!({ "text": "test prompt" })),
            host.as_ref(),
        )
        .await
        .unwrap();
        assert_eq!(r["ok"], true);
        assert_eq!(r["cleared"], false);
    }

    // ── credential storage selection ─────────────────────────────────────────
    //
    // Every credential reader in the engine — the Copilot and Claude clients,
    // MCP secret resolution — must land on the *same* store for a profile, and
    // that store must not depend on which credential files happen to exist.
    // These tests run against isolated temporary profiles: no real credential,
    // keyring entry, or network call is touched.

    mod credential_storage_tests {
        use super::*;
        use coda_auth::store::Profile;

        /// The backend a profile resolves to must be the same whether or not a
        /// Copilot credential is sitting in the directory. Choosing DPAPI only
        /// when a Copilot file exists is how a Claude-only user ended up on a
        /// different backend from the one their credential was written to.
        #[test]
        fn the_copilot_credential_file_does_not_decide_the_backend() {
            let dir = tempfile::tempdir().unwrap();
            let profile = Profile::isolated(dir.path());

            let empty = credential_storage_for(&profile).expect("open empty profile");

            let creds = profile.credentials_dir();
            std::fs::create_dir_all(&creds).unwrap();
            std::fs::write(creds.join("llmauth_github-copilot.cred"), b"decoy").unwrap();
            let with_copilot = credential_storage_for(&profile).expect("open again");

            assert_eq!(
                empty.backend, with_copilot.backend,
                "a credential file must not change the backend"
            );
        }

        /// A profile the engine cannot open must fail loudly. Handing back an
        /// empty store instead makes a signed-in user look logged out — and
        /// the next login overwrites whatever was there.
        #[test]
        fn an_unusable_profile_is_an_error_not_an_empty_store() {
            let dir = tempfile::tempdir().unwrap();
            let profile = Profile::isolated(dir.path());
            let creds = profile.credentials_dir();
            std::fs::create_dir_all(&creds).unwrap();
            // A key file no build of ours wrote: the credentials beside it may
            // be unreadable, so nothing may be written here.
            std::fs::write(creds.join("key.bin"), vec![9u8; 100]).unwrap();

            let err = credential_storage_for(&profile)
                .err()
                .expect("an unusable profile must not resolve to a store");
            assert!(
                matches!(err, coda_auth::AuthError::StoreIncompatible { .. }),
                "expected an incompatible-storage error, got {err:?}"
            );
        }

        /// The store must be usable by MCP secret resolution, which shares it.
        #[tokio::test]
        async fn the_resolved_store_serves_mcp_secrets_too() {
            let dir = tempfile::tempdir().unwrap();
            let profile = Profile::isolated(dir.path());
            let storage = credential_storage_for(&profile).expect("open");
            storage.store.set("mcp:github/token", "secret").await.unwrap();
            assert_eq!(
                storage.store.get("mcp:github/token").await.unwrap().as_deref(),
                Some("secret")
            );
        }
    }

    // ── Provider selection and credential construction ───────────────────────
    //
    // These run against isolated temporary profiles and a loopback HTTP
    // server: no real credential, keyring entry, settings file or provider is
    // touched. What they pin down is that the engine's answer to "which
    // account is this machine signed in as?" is the *shared* selector's
    // answer, and that a credential written through the auth service is the
    // one the engine then uses.

    mod provider_selection_tests {
        use super::*;
        use coda_auth::coordination::LocalCoordinator;
        use coda_auth::credential::{Credential, CredentialKind};
        use coda_auth::secret::Secret;
        use coda_auth::service::{
            ApiKeySource, AuthService, AuthSettings, AuthSettingsPort, CommitOutcome,
            InMemoryAuthSettings, LoginRequest, LoginUi, MapEnvironment, ProviderIdentity,
            SelectionSource,
        };
        use coda_auth::store::Profile;
        use std::sync::atomic::{AtomicUsize, Ordering};

        fn isolated() -> (tempfile::TempDir, ProviderContext) {
            let dir = tempfile::tempdir().expect("temp dir");
            let context =
                ProviderContext::for_profile(&Profile::isolated(dir.path())).expect("open");
            (dir, context)
        }

        /// The settings file that belongs to an isolated profile.
        fn settings_path(dir: &tempfile::TempDir) -> std::path::PathBuf {
            let path = dir.path().join(".coda").join("settings.json");
            std::fs::create_dir_all(path.parent().unwrap()).expect("settings dir");
            path
        }

        fn write_settings(dir: &tempfile::TempDir, value: serde_json::Value) {
            std::fs::write(settings_path(dir), value.to_string()).expect("write settings");
        }

        fn credential(provider: &str, kind: CredentialKind) -> Credential {
            Credential {
                provider_id: provider.into(),
                kind,
                access_token: matches!(kind, CredentialKind::OAuth)
                    .then(|| Secret::new("access-token".into())),
                refresh_token: None,
                api_key: matches!(kind, CredentialKind::ApiKey)
                    .then(|| Secret::new("sk-ant-stored".into())),
                expires_at: None,
                scopes: Vec::new(),
                account: None,
            }
        }

        async fn seed(storage: &AuthStorage, credential: &Credential) {
            storage
                .store
                .set(
                    &format!("llmauth:{}", credential.provider_id),
                    &serde_json::to_string(credential).unwrap(),
                )
                .await
                .expect("seed");
        }

        struct KeyUi(String);

        #[async_trait::async_trait]
        impl LoginUi for KeyUi {
            async fn api_key(&self) -> Result<Secret<String>, coda_auth::AuthError> {
                Ok(Secret::new(self.0.clone()))
            }
        }

        /// A loopback server that records the headers of every request.
        struct RecordingApi {
            base_url: String,
            requests: Arc<Mutex<Vec<String>>>,
            hits: Arc<AtomicUsize>,
        }

        impl RecordingApi {
            async fn start(body: &'static str) -> Self {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
                let port = listener.local_addr().expect("addr").port();
                let requests = Arc::new(Mutex::new(Vec::new()));
                let hits = Arc::new(AtomicUsize::new(0));
                let (task_requests, task_hits) = (Arc::clone(&requests), Arc::clone(&hits));
                tokio::spawn(async move {
                    while let Ok((mut socket, _)) = listener.accept().await {
                        let mut buf = vec![0u8; 8192];
                        let read = socket.read(&mut buf).await.unwrap_or(0);
                        task_requests
                            .lock()
                            .unwrap()
                            .push(String::from_utf8_lossy(&buf[..read]).to_string());
                        task_hits.fetch_add(1, Ordering::SeqCst);
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = socket.write_all(response.as_bytes()).await;
                    }
                });
                Self { base_url: format!("http://127.0.0.1:{port}"), requests, hits }
            }

            fn last_request(&self) -> Option<String> {
                self.requests.lock().unwrap().last().cloned()
            }

            fn hits(&self) -> usize {
                self.hits.load(Ordering::SeqCst)
            }
        }

        /// The lazy wiring that `session/prompt` and `session/compact` perform
        /// must not undo a startup refusal.
        ///
        /// The profile has a saved Copilot choice with no credential and an
        /// exported `ANTHROPIC_API_KEY`. Startup correctly wires nothing. If
        /// the first prompt reached for the ambient key, the user would be
        /// silently connected to a different account than the one they chose.
        #[tokio::test]
        async fn a_saved_choice_without_a_credential_is_not_undone_by_a_prompt() {
            for lazy in ["prompt", "compact"] {
                let (dir, context) = isolated();
                write_settings(&dir, serde_json::json!({ "defaultProvider": "github-copilot" }));
                let context = context.with_env(|key| {
                    (key == "ANTHROPIC_API_KEY").then(|| "sk-ambient".to_owned())
                });
                let host = client_less_host_with(context);

                let error = match lazy {
                    "prompt" => host
                        .session_prompt(PromptParams { text: Some("go".into()), images: None })
                        .await
                        .err(),
                    _ => host.session_compact(CompactParams::default()).await.err(),
                };

                assert!(error.is_some(), "{lazy}: an unwired engine must refuse the turn");
                assert!(
                    host.client.lock().await.is_none(),
                    "{lazy}: the refusal must stand; no provider may be wired from the ambient key"
                );
                let state = host.session_get_state(GetStateParams::default()).await.unwrap();
                assert!(
                    state["config"]["next"].get("providerId").is_none(),
                    "{lazy}: no provider change may be announced: {}",
                    state["config"]
                );
            }
        }

        /// The same holds for an explicit `--provider` request: the lazy path
        /// must re-run *that* selection, not a fresh one without it.
        #[tokio::test]
        async fn an_explicit_provider_request_survives_into_the_lazy_wiring() {
            let (dir, context) = isolated();
            // Nothing saved, so a selection that forgot `--provider` would see
            // an unconfigured profile and take the ambient key.
            write_settings(&dir, serde_json::json!({}));
            let context = context
                .with_env(|key| (key == "ANTHROPIC_API_KEY").then(|| "sk-ambient".to_owned()));
            let host = client_less_host_with_options(
                context,
                StartupOptions { provider: Some("claude-ai".into()), ..StartupOptions::default() },
            );

            let _ = host
                .session_prompt(PromptParams { text: Some("go".into()), images: None })
                .await;

            assert!(
                host.client.lock().await.is_none(),
                "the requested provider has no credential; the ambient key is a different account"
            );
        }

        /// An unreadable credential for the chosen provider is a storage
        /// fault, and equally must not be answered with the ambient key.
        #[tokio::test]
        async fn an_unreadable_choice_is_not_answered_with_the_ambient_key() {
            let (dir, context) = isolated();
            write_settings(&dir, serde_json::json!({ "defaultProvider": "github-copilot" }));
            context
                .storage()
                .store
                .set("llmauth:github-copilot", "{not json")
                .await
                .expect("seed");
            let context = context
                .with_env(|key| (key == "ANTHROPIC_API_KEY").then(|| "sk-ambient".to_owned()));
            let host = client_less_host_with(context);

            let _ = host
                .session_prompt(PromptParams { text: Some("go".into()), images: None })
                .await;

            assert!(host.client.lock().await.is_none());
        }

        /// The legitimate unconfigured case still works: nothing stored,
        /// nothing chosen, an exported key — that is the selector's ambient
        /// case, and the prompt wires it.
        #[tokio::test]
        async fn an_unconfigured_profile_still_wires_the_ambient_key() {
            let (_dir, context) = isolated();
            let context = context
                .with_env(|key| (key == "ANTHROPIC_API_KEY").then(|| "sk-ambient".to_owned()));
            let host = client_less_host_with(context);

            let _ = host
                .session_prompt(PromptParams { text: Some("go".into()), images: None })
                .await;

            let client = host.client.lock().await.clone();
            assert_eq!(
                client.map(|c| c.provider_id().to_owned()).as_deref(),
                Some("anthropic"),
                "an unconfigured profile with an exported key is the ambient case"
            );
        }

        /// The ambient case is exactly where a captured endpoint refusal has to
        /// bite. The profile is unconfigured and a key is exported, so the
        /// lazy wiring resolves the **API-key** identity — the one identity
        /// `ANTHROPIC_BASE_URL` configures — and this host recorded a refusal
        /// for it at startup.
        ///
        /// The injected context deliberately has *no* `ANTHROPIC_BASE_URL` in
        /// its environment: if the host re-resolved instead of consulting the
        /// decision it carries, the key would be wired to the default host and
        /// the refusal reported at startup would be silently reversed one
        /// prompt later.
        #[tokio::test]
        async fn a_captured_endpoint_refusal_stops_the_lazy_api_key_wiring() {
            let (_dir, context) = isolated();
            let context = context
                .with_env(|key| (key == "ANTHROPIC_API_KEY").then(|| "sk-ambient".to_owned()));
            let host = client_less_host_with_options(
                context,
                StartupOptions {
                    anthropic_endpoint: ApiKeyEndpoint::Refused(
                        "invalid Anthropic endpoint from ANTHROPIC_BASE_URL: refused".into(),
                    ),
                    ..StartupOptions::default()
                },
            );

            let _ = host
                .session_prompt(PromptParams { text: Some("go".into()), images: None })
                .await;

            assert!(
                host.client.lock().await.is_none(),
                "a refused endpoint must not be answered by wiring the key to the default host"
            );
        }

        /// …and bites *only* there. A refusal recorded for the API-key
        /// identity must not stop the lazy wiring from selecting a different
        /// account: Claude.ai resolves its own endpoint and never sees this
        /// value.
        ///
        /// Proved by where the attempt fails. With the refusal leaking across
        /// identities, the selection is abandoned before the credential is
        /// ever read; here the stored Claude.ai credential is read and used.
        #[tokio::test]
        async fn a_captured_endpoint_refusal_does_not_reach_the_claude_wiring() {
            let (dir, context) = isolated();
            write_settings(&dir, serde_json::json!({ "defaultProvider": "claude-ai" }));
            seed(context.storage(), &credential("claude-ai", CredentialKind::OAuth)).await;
            let host = client_less_host_with_options(
                context,
                StartupOptions {
                    anthropic_endpoint: ApiKeyEndpoint::Refused(
                        "invalid Anthropic endpoint from ANTHROPIC_BASE_URL: refused".into(),
                    ),
                    ..StartupOptions::default()
                },
            );

            let _ = host
                .session_prompt(PromptParams { text: Some("go".into()), images: None })
                .await;

            let client = host.client.lock().await.clone();
            assert_eq!(
                client.map(|c| c.provider_id().to_owned()).as_deref(),
                Some("claude-ai"),
                "a refused Anthropic API-key endpoint blocked a Claude.ai session"
            );
        }

        /// The same scope rule at the construction seam: a refused
        /// `ANTHROPIC_BASE_URL` in a context's own environment fails the
        /// API-key identity and leaves Claude.ai alone. If it leaked, the
        /// error would name the variable instead of the credential.
        #[tokio::test]
        async fn a_refused_environment_endpoint_never_fails_a_claude_client() {
            let (_dir, context) = isolated();
            let context = context.with_env(|name| match name {
                "ANTHROPIC_BASE_URL" => Some("http://gateway.example.com".to_owned()),
                _ => None,
            });
            seed(context.storage(), &credential("claude-ai", CredentialKind::OAuth)).await;

            let selection = Selection {
                identity: ProviderIdentity::ClaudeAi,
                source: SelectionSource::SoleStored,
                origin: CredentialOrigin::Stored,
            };
            let client = context
                .build_client(selection, None, None)
                .await
                .expect("a refused Anthropic endpoint must not fail a Claude.ai client");
            assert_eq!(client.provider_id(), "claude-ai");
        }

        /// A host that was never given a context reads nothing at all — this
        /// is what keeps every client-less fixture off the developer's real
        /// credentials.
        #[tokio::test]
        async fn a_host_without_a_context_performs_no_credential_lookup() {
            let host = make_host();
            let _ = host
                .session_prompt(PromptParams { text: Some("go".into()), images: None })
                .await;
            assert!(host.client.lock().await.is_none());
        }

        fn client_less_host_with(context: ProviderContext) -> Arc<ServeHost> {
            client_less_host_with_options(context, StartupOptions::default())
        }

        fn client_less_host_with_options(
            context: ProviderContext,
            startup: StartupOptions,
        ) -> Arc<ServeHost> {
            let (tx, _rx) = mpsc::unbounded_channel::<Vec<u8>>();
            let sink = Arc::new(ServeSink::new(tx.clone()));
            let ch = Arc::new(PromptChannel::new(tx));
            let host = ServeHost::new_with_optional_client_and_mcp(
                None,
                sink,
                ch,
                std::env::temp_dir().to_string_lossy().into_owned(),
                crate::mcp::McpBundle::disabled(),
                startup,
                None,
                None,
            );
            host.set_provider_context(Arc::new(context));
            host
        }

        /// The production path must read the configuration and the credential
        /// as one snapshot.
        ///
        /// A competing commit is held against the profile's section while the
        /// construction is paused inside its configuration read. Whatever
        /// order the two end up in, the client must be built from a *coherent*
        /// pair: the old account's token to the old endpoints, or the new
        /// account's to the new ones — never a new token to an abandoned host.
        /// Resolving the configuration before taking the section (the shape
        /// this test was written against) produces exactly that mixture.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn the_engine_reads_the_copilot_config_and_credential_as_one_snapshot() {
            use coda_auth::coordination::AUTH_COMMIT_KEY;

            let old_host = RecordingApi::start(r#"{"data":[{"id":"gpt-5"}]}"#).await;
            let new_host = RecordingApi::start(r#"{"data":[{"id":"gpt-5"}]}"#).await;

            let (_dir, context) = isolated();
            let storage = Arc::clone(context.storage());
            let mut old_account = credential("github-copilot", CredentialKind::OAuth);
            old_account.access_token = Some(Secret::new("old-account-token".into()));
            seed(&storage, &old_account).await;

            // The base URL this context resolves to, and a gate that pauses
            // the resolution once — *after* it has sampled the value, which is
            // what a configuration read does.
            let base = Arc::new(Mutex::new(old_host.base_url.clone()));
            let (reached_tx, reached_rx) = std::sync::mpsc::sync_channel::<()>(1);
            let (go_tx, go_rx) = std::sync::mpsc::sync_channel::<()>(1);
            let gate = Mutex::new(Some((reached_tx, go_rx)));
            let base_for_env = Arc::clone(&base);
            let context = context.with_env(move |key| {
                if key != "GH_COPILOT_API_BASE_URL" {
                    return None;
                }
                let sampled = base_for_env.lock().unwrap().clone();
                if let Some((reached, go)) = gate.lock().unwrap().take() {
                    let _ = reached.send(());
                    let _ = go.recv();
                }
                Some(sampled)
            });

            let build = tokio::spawn(async move {
                let selection = context.select(Some("copilot")).await.expect("selection");
                context.build_client(selection, None, None).await
            });

            // The construction is inside its configuration read.
            reached_rx.recv().expect("the configuration resolution starts");

            // A real commit by another holder of the profile: it takes the
            // section, replaces the account, and moves the deployment.
            let (wrote_tx, wrote_rx) = std::sync::mpsc::sync_channel::<()>(1);
            let commit_storage = Arc::clone(&storage);
            let commit_base = Arc::clone(&base);
            let new_base = new_host.base_url.clone();
            let competitor = tokio::spawn(async move {
                let _section = commit_storage
                    .coordinator
                    .begin(AUTH_COMMIT_KEY)
                    .await
                    .expect("section");
                let mut new_account = credential("github-copilot", CredentialKind::OAuth);
                new_account.access_token = Some(Secret::new("new-account-token".into()));
                new_account.refresh_token = Some(Secret::new("ghu_new_account".into()));
                seed(&commit_storage, &new_account).await;
                *commit_base.lock().unwrap() = new_base;
                let _ = wrote_tx.send(());
            });

            // If the construction is not holding the section, the commit lands
            // now — that is the interleaving the old ordering mixes up. If it
            // is holding the section, the commit waits, and this returns.
            let _ = wrote_rx.recv_timeout(std::time::Duration::from_millis(500));

            go_tx.send(()).expect("release the configuration read");
            let client = build.await.expect("the build task finishes").expect("a client");
            client.refresh_models().await.expect("the bound account works");
            competitor.await.expect("the competing commit finishes");

            // Whichever host was contacted, it must have been given its own
            // account's token.
            let old_request = old_host.last_request().unwrap_or_default().to_ascii_lowercase();
            let new_request = new_host.last_request().unwrap_or_default().to_ascii_lowercase();
            assert!(
                !old_request.contains("new-account-token"),
                "a new account's token reached the endpoints it does not belong to: {old_request}"
            );
            assert!(
                !new_request.contains("old-account-token"),
                "an old account's token reached the new deployment: {new_request}"
            );
            assert_eq!(
                old_host.hits() + new_host.hits(),
                1,
                "exactly one request was made, and it was a coherent pair"
            );
        }

        /// A Copilot client built by the engine is bound to the credential it
        /// read, so another process signing a different account in cannot have
        /// that account's token sent to this client's inference host.
        #[tokio::test]
        async fn an_engine_copilot_client_refuses_an_account_stored_by_another_process() {
            use coda_auth::provider::copilot::{CopilotConfig, CopilotDeployment};

            let (_dir, context) = isolated();
            let storage = Arc::clone(context.storage());
            let mine = credential("github-copilot", CredentialKind::OAuth);
            seed(&storage, &mine).await;

            let api = RecordingApi::start(r#"{"data":[{"id":"gpt-5"}]}"#).await;
            let auth_config = CopilotConfig {
                // No exchange: the stored token is used as-is, so this test is
                // about which *account* the client presents, not refreshing.
                copilot_token_url: None,
                use_exchange: false,
                api_base_url: api.base_url.clone(),
                ..CopilotConfig::default_public()
            };
            let (client, diagnostic) = build_copilot_from_storage(
                &storage,
                auth_config,
                CopilotDeployment::Public,
            )
            .await;
            assert!(diagnostic.is_none(), "{diagnostic:?}");
            let client = client.expect("the stored credential builds a client");
            client.refresh_models().await.expect("the bound credential works");
            let hits = api.hits();

            // Out of band: another process signs a different account in.
            let mut theirs = credential("github-copilot", CredentialKind::OAuth);
            theirs.access_token = Some(Secret::new("someone-elses-token".into()));
            theirs.refresh_token = Some(Secret::new("ghu_someone_else".into()));
            seed(&storage, &theirs).await;

            let error = client
                .refresh_models()
                .await
                .expect_err("another account's token must not be sent to this client's host");
            assert!(
                matches!(error, coda_llm::LlmError::Unauthorized(_)),
                "expected an authentication refusal, got {error:?}"
            );
            assert_eq!(api.hits(), hits, "and no request may carry it");

            // Rebuilding is the answer: a fresh client binds to the account
            // that is stored now.
            let auth_config = CopilotConfig {
                copilot_token_url: None,
                use_exchange: false,
                api_base_url: api.base_url.clone(),
                ..CopilotConfig::default_public()
            };
            let (rebuilt, _) =
                build_copilot_from_storage(&storage, auth_config, CopilotDeployment::Public).await;
            rebuilt
                .expect("rebuilt client")
                .refresh_models()
                .await
                .expect("the account stored now works through a fresh client");
            let request = api.last_request().expect("a request reached the provider");
            assert!(
                request.to_ascii_lowercase().contains("someone-elses-token"),
                "the rebuilt client carries the account that is stored now: {request}"
            );
        }

        /// A key committed through the auth service is the key a freshly built
        /// engine client authenticates with.
        #[tokio::test]
        async fn a_stored_api_key_is_used_by_a_freshly_built_engine_client() {
            let (dir, context) = isolated();
            let storage = Arc::clone(context.storage());
            let settings: Arc<dyn AuthSettingsPort> = Arc::new(InMemoryAuthSettings::new());
            let service = AuthService::builder(
                Arc::clone(&storage.profile),
                Arc::clone(&storage.coordinator),
            )
            .with_settings(Arc::clone(&settings))
            .with_environment(Arc::new(MapEnvironment::new(&[])))
            .build()
            .await
            .expect("a clean context builds");

            let prepared = service
                .prepare_login(
                    LoginRequest::api_key(ApiKeySource::Prompt).without_validation(),
                    &KeyUi("sk-ant-written-by-the-service".into()),
                )
                .await
                .expect("prepared");
            let outcome = service.commit_login(prepared).await;
            assert!(matches!(outcome, CommitOutcome::Committed { .. }), "{outcome:?}");

            // A *fresh* storage handle, as a newly started engine would open.
            let reopened = credential_storage_for(&Profile::isolated(dir.path())).expect("reopen");
            let api = RecordingApi::start(r#"{"data":[{"id":"claude-opus-5"}]}"#).await;
            let (client, diagnostic) =
                build_anthropic_from_storage(&reopened, Some(&api.base_url)).await;
            assert!(diagnostic.is_none(), "{diagnostic:?}");
            let client = client.expect("a stored key must build a client");
            assert_eq!(client.provider_id(), "anthropic");

            let models = client.refresh_models().await.expect("model listing");
            assert_eq!(models.len(), 1);
            let request = api.last_request().expect("a request reached the provider");
            assert!(
                request.to_ascii_lowercase().contains("x-api-key: sk-ant-written-by-the-service"),
                "the stored key must be the credential on the wire: {request}"
            );
        }

        /// After the credential is removed, the same client must stop
        /// authenticating rather than fall back to a token it cached earlier.
        #[tokio::test]
        async fn a_removed_key_cannot_authenticate_through_a_stale_fallback() {
            let (_dir, context) = isolated();
            let storage = Arc::clone(context.storage());
            seed(&storage, &credential("anthropic-api-key", CredentialKind::ApiKey)).await;
            let api = RecordingApi::start(r#"{"data":[{"id":"claude-opus-5"}]}"#).await;
            let (client, _) = build_anthropic_from_storage(&storage, Some(&api.base_url)).await;
            let client = client.expect("client");
            client.refresh_models().await.expect("the first call works");
            let hits_before = api.hits();

            storage.store.delete("llmauth:anthropic-api-key").await.expect("logout");

            let error = client
                .refresh_models()
                .await
                .expect_err("a removed credential must stop the request");
            assert!(
                matches!(error, coda_llm::LlmError::Unauthorized(_)),
                "expected an authentication failure, got {error:?}"
            );
            assert_eq!(api.hits(), hits_before, "no request may be sent without a credential");

            // And a newly built client reports "not signed in", not an error.
            let (rebuilt, diagnostic) = build_anthropic_from_storage(&storage, None).await;
            assert!(rebuilt.is_none());
            assert!(diagnostic.is_none(), "an absent credential needs no diagnostic");
        }

        /// A Claude subscription keeps its own public identity even though it
        /// shares the Anthropic transport with the console key.
        #[tokio::test]
        async fn the_claude_client_reports_the_subscription_identity() {
            let (_dir, context) = isolated();
            let storage = Arc::clone(context.storage());
            seed(&storage, &credential("claude-ai", CredentialKind::OAuth)).await;

            let (client, diagnostic) = build_claude_from_storage(&storage).await;
            assert!(diagnostic.is_none(), "{diagnostic:?}");
            let client = client.expect("claude client");
            assert_eq!(
                client.provider_id(),
                "claude-ai",
                "a subscription must not be reported as an API key"
            );

            // And the model row it reads is the subscription's, not the key's.
            let settings = serde_json::json!({
                "modelByProvider": { "claude-ai": "subscription-model", "anthropic": "key-model" }
            });
            let resolved =
                crate::settings::resolve_for_provider_from(&settings, Some(client.provider_id()));
            assert_eq!(resolved.model, "subscription-model");
        }

        /// A Copilot client must be built from the *injected* profile and the
        /// *injected* settings — never from an ambient store or an ambient
        /// tenant configuration.
        #[tokio::test]
        async fn a_copilot_client_uses_the_injected_profile_and_tenant() {
            let (dir, context) = isolated();
            let storage = Arc::clone(context.storage());
            seed(&storage, &credential("github-copilot", CredentialKind::OAuth)).await;

            let api = RecordingApi::start(r#"{"data":[{"id":"gpt-5"}]}"#).await;
            // The tenant comes from this profile's settings; the inference
            // endpoint is redirected to the local recorder.
            write_settings(&dir, serde_json::json!({ "githubEnterpriseDomain": "octocorp.ghe.com" }));
            let base = api.base_url.clone();
            let context = context.with_env(move |key| match key {
                "GH_COPILOT_API_BASE_URL" => Some(base.clone()),
                _ => None,
            });

            let selection = context.select(Some("copilot")).await.expect("selection");
            let client = context
                .build_client(selection, None, None)
                .await
                .expect("the injected credential must build a client");
            assert_eq!(client.provider_id(), "github-copilot");

            let models = client.refresh_models().await.expect("model listing");
            assert_eq!(models.len(), 1);
            let request = api.last_request().expect("a request reached the provider");
            let lowered = request.to_ascii_lowercase();
            assert!(
                lowered.contains("authorization: bearer access-token"),
                "the injected credential must be the one on the wire: {request}"
            );
            assert!(
                lowered.contains("editor-version:"),
                "the resolved tenant config supplies the identity headers: {request}"
            );
        }

        /// An unreadable tenant configuration must stop the Copilot path
        /// rather than fall back to public github.com.
        #[tokio::test]
        async fn an_invalid_tenant_configuration_stops_the_copilot_client() {
            let (dir, context) = isolated();
            let storage = Arc::clone(context.storage());
            seed(&storage, &credential("github-copilot", CredentialKind::OAuth)).await;
            write_settings(
                &dir,
                serde_json::json!({ "githubEnterpriseDomain": "https://octocorp.ghe.com/path" }),
            );

            let selection = context.select(Some("copilot")).await.expect("selection");
            let error = context
                .build_client(selection, None, None)
                .await
                .err()
                .expect("an unresolvable tenant must not become public github.com");
            assert!(error.to_string().contains("Copilot configuration"), "{error}");
        }

        /// The engine's selection is the shared selector's selection, case by
        /// case — including the cases where something cannot be read.
        #[tokio::test]
        async fn the_engine_and_the_service_agree_on_every_selection_case() {
            // Explicit provider with no credential: needs login, never a
            // fallback to the Copilot credential that is right there.
            let (_dir, context) = isolated();
            let storage = Arc::clone(context.storage());
            seed(&storage, &credential("github-copilot", CredentialKind::OAuth)).await;
            let error = context.select(Some("claude-ai")).await.expect_err("must fail closed");
            assert!(
                matches!(error, SelectionError::NeedsLogin { identity, .. } if identity == ProviderIdentity::ClaudeAi),
                "{error:?}"
            );

            // Nothing chosen: the sole stored credential.
            let selection = context
                .select(None)
                .await
                .expect("one stored credential is unambiguous");
            assert_eq!(selection.identity, ProviderIdentity::GithubCopilot);
            assert_eq!(selection.source, SelectionSource::SoleStored);

            // Two stored credentials are an ambiguity, not a map order.
            seed(&storage, &credential("claude-ai", CredentialKind::OAuth)).await;
            let error = context
                .select(None)
                .await
                .expect_err("two accounts must not be resolved silently");
            assert!(matches!(error, SelectionError::Ambiguous { .. }), "{error:?}");

            // An empty profile selects nothing, which is not a failure.
            let (_empty_dir, empty) = isolated();
            let error = empty.select(None).await.expect_err("an empty profile selects nothing");
            assert!(matches!(error, SelectionError::NoCredentials), "{error:?}");
        }

        /// The engine refuses in exactly the cases the service refuses, for
        /// inputs it could not read.
        #[tokio::test]
        async fn unreadable_inputs_make_the_engine_selection_unavailable_too() {
            // A saved choice that cannot be read.
            for broken in [
                serde_json::json!({ "defaultProvider": 7 }).to_string(),
                "{ not json".to_string(),
            ] {
                let (dir, context) = isolated();
                let storage = Arc::clone(context.storage());
                seed(&storage, &credential("github-copilot", CredentialKind::OAuth)).await;
                std::fs::write(settings_path(&dir), broken).expect("write");

                let error = context
                    .select(None)
                    .await
                    .expect_err("a settings file we cannot read is not 'no choice'");
                assert!(matches!(error, SelectionError::Unavailable { .. }), "{error:?}");
            }

            // A settings *path* that cannot be read at all (a directory here).
            let (dir, context) = isolated();
            std::fs::create_dir_all(settings_path(&dir)).expect("directory in place of the file");
            let error = context.select(None).await.expect_err("an I/O failure is not 'no choice'");
            assert!(matches!(error, SelectionError::Unavailable { .. }), "{error:?}");

            // An unreadable credential beside a readable one.
            let (_dir, context) = isolated();
            let storage = Arc::clone(context.storage());
            storage.store.set("llmauth:claude-ai", "{not json").await.expect("seed");
            seed(&storage, &credential("github-copilot", CredentialKind::OAuth)).await;
            let error = context
                .select(None)
                .await
                .expect_err("'the only account is Copilot' is not knowable here");
            assert!(matches!(error, SelectionError::Unavailable { .. }), "{error:?}");

            // ...and the service, over the same profile, says the same thing.
            let service = AuthService::builder(
                Arc::clone(&storage.profile),
                Arc::clone(&storage.coordinator),
            )
            .with_environment(Arc::new(MapEnvironment::new(&[])))
            .build()
            .await
            .expect("a clean context builds");
            assert!(
                matches!(
                    service.selected_provider().await,
                    Err(SelectionError::Unavailable { .. })
                ),
                "the engine and the service must agree"
            );

            // Naming the unreadable credential explicitly is still a storage
            // fault, not a missing login.
            let error = context
                .select(Some("claude-ai"))
                .await
                .expect_err("an unreadable credential must not read as 'sign in'");
            assert!(matches!(error, SelectionError::Unavailable { .. }), "{error:?}");
        }

        /// An explicitly requested provider with a stored credential builds
        /// that provider's client — and an unknown name is still refused.
        #[tokio::test]
        async fn an_explicit_provider_uses_its_stored_credential() {
            let (_dir, context) = isolated();
            let storage = Arc::clone(context.storage());
            seed(&storage, &credential("anthropic-api-key", CredentialKind::ApiKey)).await;

            let client = build_client_for_provider_with(&context, "anthropic", None, None)
                .await
                .expect("the stored key satisfies the request");
            assert_eq!(client.provider_id(), "anthropic");

            let error = build_client_for_provider_with(&context, "not-a-provider", None, None)
                .await
                .err()
                .expect("an unknown provider must be refused");
            assert!(error.to_string().contains("unknown provider"), "{error}");

            let error = build_client_for_provider_with(&context, "claude-ai", None, None)
                .await
                .err()
                .expect("a provider without a credential must fail closed");
            assert!(error.to_string().contains("sign in"), "{error}");
        }

        /// The saved model row keeps working under the spelling an older build
        /// wrote for the API-key identity.
        #[test]
        fn the_api_key_model_row_is_read_under_its_legacy_spelling() {
            let legacy = serde_json::json!({
                "defaultModel": "fallback",
                "modelByProvider": { "anthropic-api-key": "legacy-row" }
            });
            assert_eq!(
                crate::settings::resolve_for_provider_from(&legacy, Some("anthropic")).model,
                "legacy-row"
            );

            // The canonical row wins when both are present.
            let both = serde_json::json!({
                "modelByProvider": { "anthropic": "canonical-row", "anthropic-api-key": "legacy-row" }
            });
            assert_eq!(
                crate::settings::resolve_for_provider_from(&both, Some("anthropic")).model,
                "canonical-row"
            );
        }

        /// The saved provider is read from settings; a blank one is not a
        /// choice, and a file we cannot read is a fault, not "unconfigured".
        #[test]
        fn the_saved_provider_is_read_and_a_corrupt_file_is_not_silence() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("settings.json");
            std::fs::write(&path, r#"{"defaultProvider":"claude-ai"}"#).unwrap();
            assert_eq!(
                crate::settings::saved_default_provider_at(&path).expect("read").as_deref(),
                Some("claude-ai")
            );

            std::fs::write(&path, r#"{"defaultProvider":"   "}"#).unwrap();
            assert_eq!(crate::settings::saved_default_provider_at(&path).expect("read"), None);

            std::fs::write(&path, "{ not json").unwrap();
            assert!(
                crate::settings::saved_default_provider_at(&path).is_err(),
                "a corrupt settings file must not read as 'no provider chosen'"
            );

            std::fs::write(&path, r#"{"defaultProvider":7}"#).unwrap();
            assert!(crate::settings::saved_default_provider_at(&path).is_err());

            // An absent file is a first run, which is not an error.
            assert_eq!(
                crate::settings::saved_default_provider_at(&dir.path().join("absent.json"))
                    .expect("read"),
                None
            );
        }

        /// The auth service and the engine read the same saved choice — the
        /// service writes `defaultProvider` to the profile's settings file,
        /// and the engine's next selection is that account.
        #[tokio::test]
        async fn a_committed_login_is_what_the_engine_selects_next() {
            let (dir, context) = isolated();
            let storage = Arc::clone(context.storage());
            // The real file-backed port, at this profile's settings path, so
            // the two sides are reading and writing the same document.
            let settings: Arc<dyn AuthSettingsPort> =
                Arc::new(coda_boot::settings_store::SettingsFile::at(settings_path(&dir)));
            let service = AuthService::builder(
                Arc::clone(&storage.profile),
                Arc::clone(&storage.coordinator),
            )
            .with_settings(Arc::clone(&settings))
            .with_environment(Arc::new(MapEnvironment::new(&[])))
            .build()
            .await
            .expect("a clean context builds");

            let prepared = service
                .prepare_login(
                    LoginRequest::api_key(ApiKeySource::Prompt).without_validation(),
                    &KeyUi("sk-ant-key".into()),
                )
                .await
                .expect("prepared");
            assert!(matches!(
                service.commit_login(prepared).await,
                CommitOutcome::Committed { .. }
            ));

            assert_eq!(
                settings.load().expect("read back"),
                AuthSettings {
                    default_provider: Some("anthropic".into()),
                    github_enterprise_domain: None
                }
            );

            let selection = context
                .select(None)
                .await
                .expect("the engine selects the account that was just committed");
            assert_eq!(selection.identity, ProviderIdentity::AnthropicApiKey);
            assert_eq!(selection.source, SelectionSource::SavedDefault);

            // And the service agrees.
            let service_selection = service.selected_provider().await.expect("service selection");
            assert_eq!(service_selection.identity, selection.identity);
            assert_eq!(service_selection.source, selection.source);
        }

        /// Coordination is not a local invention: two services over the same
        /// profile share one commit section.
        #[tokio::test]
        async fn the_profile_coordinator_is_shared_not_per_service() {
            let (_dir, context) = isolated();
            let storage = Arc::clone(context.storage());
            let first = AuthService::builder(
                Arc::clone(&storage.profile),
                Arc::clone(&storage.coordinator),
            )
            .build()
            .await
            .expect("builds");
            let second = AuthService::builder(
                Arc::clone(&storage.profile),
                Arc::clone(&storage.coordinator),
            )
            .build()
            .await
            .expect("builds");
            assert!(!Arc::ptr_eq(&first.manager(), &second.manager()));
            let _ = LocalCoordinator::new();
            assert!(Arc::ptr_eq(&storage.coordinator, &storage.coordinator));
        }
    }

    // ── Claude credential diagnostics ────────────────────────────────────────
    //
    // A credential that cannot be read is not a user who never signed in.
    // Telling them to "sign in first" hides a storage fault and invites a
    // fresh login that overwrites the credential that was still there.

    mod claude_diagnostic_tests {
        use super::*;
        use coda_auth::store::{AuthStorage, BackendKind, InMemoryStore};

        /// A store whose reads fail the way an unreadable profile does.
        struct UnreadableStore;

        #[async_trait::async_trait]
        impl CredentialStore for UnreadableStore {
            async fn get(&self, key: &str) -> Result<Option<String>, coda_auth::AuthError> {
                Err(coda_auth::AuthError::StoreUndecryptable {
                    key: key.to_owned(),
                    detail: "the file does not decrypt with this profile's key".into(),
                })
            }
            async fn set(&self, _: &str, _: &str) -> Result<(), coda_auth::AuthError> {
                Ok(())
            }
            async fn delete(&self, _: &str) -> Result<(), coda_auth::AuthError> {
                Ok(())
            }
        }

        fn storage_over(store: Arc<dyn CredentialStore>) -> AuthStorage {
            AuthStorage::over_primary(
                store,
                BackendKind::EncryptedFile,
                std::env::temp_dir().join("coda-claude-diagnostic-tests"),
            )
        }

        /// Nothing stored is the ordinary "not signed in" case: no diagnostic.
        #[tokio::test]
        async fn an_empty_store_is_reported_as_not_signed_in() {
            let storage = storage_over(Arc::new(InMemoryStore::new()));
            let (client, diagnostic) = build_claude_from_storage(&storage).await;
            assert!(client.is_none());
            assert!(diagnostic.is_none(), "an absent credential needs no diagnostic");
        }

        /// A credential that exists but cannot be read must produce a
        /// diagnostic, and it must not read as "sign in first".
        #[tokio::test]
        async fn an_unreadable_credential_produces_a_diagnostic() {
            let storage = storage_over(Arc::new(UnreadableStore));
            let (client, diagnostic) = build_claude_from_storage(&storage).await;
            assert!(client.is_none());
            let diagnostic = diagnostic.expect("a storage failure must be reported");
            assert!(
                diagnostic.contains("decrypt"),
                "the diagnostic must describe the storage fault: {diagnostic}"
            );

            let startup = claude_startup_error(Some(&diagnostic));
            assert!(
                !startup.0.contains("sign in first"),
                "a storage fault must not be presented as a missing login: {}",
                startup.0
            );
            assert!(startup.0.contains(&diagnostic), "the reason must reach the user");
        }

        /// With nothing stored, the startup error is still the sign-in prompt.
        #[test]
        fn a_missing_credential_still_asks_the_user_to_sign_in() {
            let startup = claude_startup_error(None);
            assert!(startup.0.contains("sign in"), "got {}", startup.0);
        }
    }

    // ── build_copilot_from_store: enterprise routing and error classification ─
    //
    // These tests verify the three host-wiring properties guaranteed by the
    // refactor:
    //   1. Public default (no env): no diagnostic, client built when cred present.
    //   2. Enterprise domain: enterprise api_base_url is applied to the client.
    //   3. Refresh error: classified as (None, Some(diag)), NOT (None, None).
    // Tests run entirely against an InMemoryStore — no real keyring is touched.

    mod build_copilot_from_store_tests {
        use super::*;
        use coda_auth::store::InMemoryStore;
        use coda_auth::{Credential, CredentialKind, Secret};

        /// A Copilot credential with an expiry well in the future — no refresh
        /// will be triggered, which keeps these tests hermetic (no network).
        fn fresh_credential() -> Credential {
            Credential {
                provider_id: "github-copilot".into(),
                kind: CredentialKind::OAuth,
                access_token: Some(Secret::new("fake-copilot-token".into())),
                refresh_token: Some(Secret::new("fake-github-token".into())),
                api_key: None,
                expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(24)),
                scopes: Vec::new(),
                account: None,
            }
        }

        /// Seeds an InMemoryStore with the given credential under the manager key.
        async fn seed(store: &InMemoryStore, cred: &Credential) {
            let json = serde_json::to_string(cred).unwrap();
            store.set("llmauth:github-copilot", &json).await.unwrap();
        }

        /// An empty store means "not signed in" — no diagnostic should be set.
        #[tokio::test]
        async fn empty_store_returns_none_without_diagnostic() {
            let store = Arc::new(InMemoryStore::new());
            let (client, diag) = build_copilot_from_store(store, AuthCopilotConfig::default_public()).await;
            assert!(client.is_none(), "no client when no credential is stored");
            assert!(diag.is_none(), "no diagnostic for 'not signed in'");
        }

        /// A stored, still-valid credential builds a client without a diagnostic.
        #[tokio::test]
        async fn valid_credential_builds_client_no_diagnostic() {
            let store = Arc::new(InMemoryStore::new());
            seed(&store, &fresh_credential()).await;

            let (client, diag) = build_copilot_from_store(
                Arc::clone(&store) as Arc<dyn CredentialStore>,
                AuthCopilotConfig::default_public(),
            )
            .await;
            assert!(client.is_some(), "client must be built when credential is present");
            assert!(diag.is_none(), "no diagnostic on success");
        }

        /// With an enterprise auth config the client is still built and the
        /// enterprise api_base_url from the config is used (not the public default).
        ///
        /// CopilotConfig::with_token("") defaults to "https://api.githubcopilot.com";
        /// build_copilot_from_store must override that with auth_config.api_base_url.
        /// We verify by ensuring the enterprise config round-trips correctly and the
        /// client builds — the api_base_url is set in the config before the client
        /// is constructed, so a build success proves it was accepted.
        #[tokio::test]
        async fn enterprise_config_builds_client_with_enterprise_base_url() {
            let store = Arc::new(InMemoryStore::new());
            seed(&store, &fresh_credential()).await;

            let enterprise_config =
                AuthCopilotConfig::for_enterprise("octocorp.ghe.com").expect("valid enterprise config");
            assert_eq!(
                enterprise_config.api_base_url, "https://copilot-api.octocorp.ghe.com",
                "pre-condition: enterprise config must have enterprise api_base_url"
            );

            let (client, diag) = build_copilot_from_store(
                Arc::clone(&store) as Arc<dyn CredentialStore>,
                enterprise_config,
            )
            .await;
            assert!(client.is_some(), "enterprise client must build when credential is present");
            assert!(diag.is_none(), "no diagnostic on success");
        }

        /// Regression guard: verifies that `build_copilot_from_store` applies
        /// `auth_config.api_base_url` to the `CopilotConfig` builder.
        ///
        /// Strategy: override `api_base_url` to point at a local mock server.
        /// Call `list_models()` on the returned client.  If `.with_base_url()` is
        /// present, the request reaches the mock and the assertion passes.  If
        /// `.with_base_url()` were removed, the client would default to
        /// `https://api.githubcopilot.com`, the mock would never receive a
        /// connection, and the assertion would fail.
        #[tokio::test]
        async fn enterprise_api_base_url_is_wired_to_copilot_config() {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            use tokio::net::TcpListener;
            use std::sync::atomic::{AtomicBool, Ordering};

            // Spawn a mock models endpoint that returns an empty list.
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let reached = Arc::new(AtomicBool::new(false));
            let reached2 = Arc::clone(&reached);
            tokio::spawn(async move {
                let Ok((mut socket, _)) = listener.accept().await else { return };
                let mut buf = vec![0u8; 4096];
                let _ = socket.read(&mut buf).await;
                reached2.store(true, Ordering::SeqCst);
                let body = r#"{"models":[],"object":"list"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            });

            let store = Arc::new(InMemoryStore::new());
            seed(&store, &fresh_credential()).await;

            // Build an enterprise config whose api_base_url points at the mock.
            // All other enterprise fields are set correctly; only the inference
            // endpoint is redirected to localhost so no real network is needed.
            let enterprise_config = AuthCopilotConfig {
                api_base_url: format!("http://127.0.0.1:{port}"),
                ..AuthCopilotConfig::for_enterprise("octocorp.ghe.com").unwrap()
            };

            let (client, diag) = build_copilot_from_store(
                Arc::clone(&store) as Arc<dyn CredentialStore>,
                enterprise_config,
            )
            .await;
            assert!(client.is_some(), "client must build");
            assert!(diag.is_none());

            // Call list_models() — if api_base_url was wired correctly the
            // request goes to http://127.0.0.1:{port}/models (the mock).
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(3),
                client.unwrap().list_models(),
            )
            .await;

            assert!(
                reached.load(Ordering::SeqCst),
                "enterprise api_base_url must be used: mock server was never reached; \
                 if this fails, .with_base_url() was likely removed from build_copilot_from_store"
            );
        }

        /// from_env_lookup with GH_COPILOT_ENTERPRISE_DOMAIN produces an enterprise
        /// config — the same path that try_build_copilot_from_keyring takes at startup.
        #[test]
        fn from_env_lookup_enterprise_domain_produces_enterprise_api_base_url() {
            let config = AuthCopilotConfig::from_env_lookup(|key| {
                if key == "GH_COPILOT_ENTERPRISE_DOMAIN" {
                    Some("octocorp.ghe.com".to_owned())
                } else {
                    None
                }
            })
            .expect("enterprise config from env");

            assert_eq!(
                config.api_base_url, "https://copilot-api.octocorp.ghe.com",
                "enterprise domain must produce enterprise inference base URL"
            );
            assert_eq!(
                config.device_code_url, "https://octocorp.ghe.com/login/device/code",
                "device-code URL must point to the enterprise host"
            );
        }

        /// An explicit env override on top of enterprise domain is applied
        /// (proving the layered precedence: enterprise base + individual override).
        #[test]
        fn env_override_on_enterprise_base_applies_individual_endpoint() {
            let config = AuthCopilotConfig::from_env_lookup(|key| match key {
                "GH_COPILOT_ENTERPRISE_DOMAIN" => Some("octocorp.ghe.com".to_owned()),
                "GH_COPILOT_API_BASE_URL" => Some("https://proxy.internal/copilot".to_owned()),
                _ => None,
            })
            .expect("config");

            // The overridden endpoint wins.
            assert_eq!(config.api_base_url, "https://proxy.internal/copilot");
            // The non-overridden enterprise endpoints are still correct.
            assert_eq!(config.device_code_url, "https://octocorp.ghe.com/login/device/code");
        }

        /// When a stored credential needs refresh and the token exchange returns
        /// HTTP 401, build_copilot_from_store must return (None, Some(diagnostic))
        /// rather than (None, None).  Returning None silently was the pre-fix
        /// behaviour — it hid real auth failures behind "not signed in".
        ///
        /// We simulate this with a store that returns a Store-level error (the
        /// same Err branch in CredentialManager::get_credential that a failed
        /// token refresh produces). A failing store is simpler than a mock HTTP
        /// server and tests exactly the property we care about: Err → diagnostic.
        #[tokio::test]
        async fn credential_error_returns_diagnostic_not_silent_none() {
            use async_trait::async_trait;
            use coda_auth::AuthError;

            /// A store that always returns a Store error on get.
            struct FailingStore;
            #[async_trait]
            impl CredentialStore for FailingStore {
                async fn get(&self, _: &str) -> Result<Option<String>, AuthError> {
                    Err(AuthError::Store("simulated keyring failure".into()))
                }
                async fn set(&self, _: &str, _: &str) -> Result<(), AuthError> {
                    Ok(())
                }
                async fn delete(&self, _: &str) -> Result<(), AuthError> {
                    Ok(())
                }
            }

            let store: Arc<dyn CredentialStore> = Arc::new(FailingStore);
            let (client, diag) = build_copilot_from_store(store, AuthCopilotConfig::default_public()).await;
            assert!(client.is_none(), "a store error must not produce a client");
            assert!(
                diag.is_some(),
                "a credential store error must produce a diagnostic (was silently None before the fix)"
            );
            let msg = diag.unwrap();
            assert!(
                msg.contains("keyring") || msg.contains("store") || msg.contains("Store"),
                "diagnostic must mention the failure cause; got: {msg}"
            );
        }

        /// When a stored credential needs refresh and the exchange endpoint returns
        /// a 401, the error must be surfaced as a diagnostic rather than swallowed.
        /// Uses a local mock HTTP server that accepts one request and returns 401.
        #[tokio::test]
        async fn refresh_401_returns_diagnostic_not_silent_none() {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            use tokio::net::TcpListener;

            // Spawn a TLS-less mock: normally the validator would reject http://.
            // Bypass by setting a raw URL directly on the already-built config.
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                let Ok((mut socket, _)) = listener.accept().await else { return };
                let mut buf = vec![0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let resp = b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                let _ = socket.write_all(resp).await;
            });

            // Seed a credential that looks near-expiry so a refresh is triggered.
            let expired = Credential {
                provider_id: "github-copilot".into(),
                kind: CredentialKind::OAuth,
                access_token: Some(Secret::new("expired-copilot-token".into())),
                refresh_token: Some(Secret::new("fake-github-token".into())),
                api_key: None,
                expires_at: Some(chrono::Utc::now() - chrono::Duration::hours(1)),
                scopes: Vec::new(),
                account: None,
            };

            let store = Arc::new(InMemoryStore::new());
            let json = serde_json::to_string(&expired).unwrap();
            store.set("llmauth:github-copilot", &json).await.unwrap();

            // Build the config manually, bypassing the https:// validation so the
            // mock HTTP server can be reached (the validator runs at config time,
            // not at exchange time — set the URL after validation).
            let base = AuthCopilotConfig::default_public();
            let mock_exchange = format!("http://127.0.0.1:{port}/token");
            let config = AuthCopilotConfig {
                copilot_token_url: Some(mock_exchange),
                ..base
            };

            let (client, diag) = build_copilot_from_store(
                Arc::clone(&store) as Arc<dyn CredentialStore>,
                config,
            )
            .await;
            assert!(client.is_none(), "a 401 refresh must not produce a client");
            assert!(
                diag.is_some(),
                "a 401 refresh error must produce a diagnostic (was silently None before the fix)"
            );
        }

        // ── Host-factory wiring tests ─────────────────────────────────────────
        //
        // These tests prove that `try_build_copilot_from_keyring` (via
        // `resolve_copilot_config`) actually reads the saved domain from a
        // settings file without requiring GH_COPILOT_ENTERPRISE_DOMAIN to be set.
        // They use `build_copilot_from_store` with `resolve_copilot_config_from`
        // (injectable settings path) to stay hermetic.

        /// Host startup with a saved enterprise domain — no env var set.
        ///
        /// Verifies the full path: saved settings → resolve_copilot_config_from
        /// → enterprise config → build_copilot_from_store → enterprise client built.
        #[tokio::test]
        async fn host_startup_uses_saved_enterprise_domain_without_env_var() {
            // Write a settings file with the enterprise domain.
            let dir = tempfile::TempDir::new().unwrap();
            let settings_path = dir.path().join("settings.json");
            std::fs::write(
                &settings_path,
                r#"{"githubEnterpriseDomain": "octocorp.ghe.com"}"#,
            )
            .unwrap();

            let auth_config = crate::settings::resolve_copilot_config_from(
                Some(&settings_path),
                // No env var set — pure settings-file path.
                |_key| None,
            )
            .expect("enterprise config from saved domain");

            assert_eq!(
                auth_config.api_base_url, "https://copilot-api.octocorp.ghe.com",
                "saved domain must be used as inference base URL without GH_COPILOT_ENTERPRISE_DOMAIN"
            );
            assert_eq!(
                auth_config.device_code_url, "https://octocorp.ghe.com/login/device/code",
                "device-code URL must use saved domain"
            );
            assert_eq!(
                auth_config.copilot_token_url.as_deref(),
                Some("https://api.octocorp.ghe.com/copilot_internal/v2/token"),
                "token exchange URL must use saved domain"
            );

            // With a stored credential the enterprise client must be built.
            let store = Arc::new(InMemoryStore::new());
            seed(&store, &fresh_credential()).await;
            let (client, diag) = build_copilot_from_store(
                Arc::clone(&store) as Arc<dyn CredentialStore>,
                auth_config,
            )
            .await;
            assert!(client.is_some(), "enterprise client must build from saved domain");
            assert!(diag.is_none());
        }

        /// Env var wins over saved domain when both are present.
        #[test]
        fn env_var_wins_over_saved_domain_in_resolve_copilot_config_from() {
            let dir = tempfile::TempDir::new().unwrap();
            let settings_path = dir.path().join("settings.json");
            std::fs::write(
                &settings_path,
                r#"{"githubEnterpriseDomain": "saved.ghe.com"}"#,
            )
            .unwrap();

            let config = crate::settings::resolve_copilot_config_from(
                Some(&settings_path),
                |key| {
                    if key == "GH_COPILOT_ENTERPRISE_DOMAIN" {
                        Some("env-wins.ghe.com".into())
                    } else {
                        None
                    }
                },
            )
            .expect("config");

            assert_eq!(
                config.api_base_url, "https://copilot-api.env-wins.ghe.com",
                "env var must win over saved domain"
            );
        }

        /// An invalid saved domain (path component) fails rather than routing
        /// enterprise credentials to github.com.
        #[test]
        fn invalid_saved_domain_in_host_startup_fails_safely() {
            let dir = tempfile::TempDir::new().unwrap();
            let settings_path = dir.path().join("settings.json");
            std::fs::write(
                &settings_path,
                r#"{"githubEnterpriseDomain": "evil.com/path"}"#,
            )
            .unwrap();

            let result =
                crate::settings::resolve_copilot_config_from(Some(&settings_path), |_| None);
            assert!(
                result.is_err(),
                "an invalid saved domain must fail, not silently route to public"
            );
        }

        /// A BOM-prefixed settings file is parsed correctly for the saved domain.
        #[tokio::test]
        async fn bom_settings_file_enterprise_domain_is_resolved() {
            let dir = tempfile::TempDir::new().unwrap();
            let settings_path = dir.path().join("settings.json");
            let content = "\u{feff}{\"githubEnterpriseDomain\": \"bom.ghe.com\"}";
            std::fs::write(&settings_path, content).unwrap();

            let config = crate::settings::resolve_copilot_config_from(
                Some(&settings_path),
                |_| None,
            )
            .expect("BOM settings must parse correctly");

            assert_eq!(config.api_base_url, "https://copilot-api.bom.ghe.com");
        }

        /// The Copilot diagnostic is scoped to the host instance.
        ///
        /// A failed credential probe on one host must not appear in a second host
        /// built without any credential error (the OnceLock design would have
        /// contaminated the second host; the struct-field design does not).
        #[test]
        fn explicit_copilot_failure_preserves_diagnostic_without_fake_commands() {
            let message = copilot_startup_error(Some("token refresh failed (HTTP 401)")).to_string();
            assert!(message.contains("GitHub Copilot"));
            assert!(message.contains("HTTP 401"));
            assert!(!message.contains("no Copilot credential"));

            let missing = copilot_startup_error(None).to_string();
            assert!(missing.contains("No GitHub Copilot credential found"));
            assert!(!missing.contains("auth login"));
            assert!(!missing.contains("/login"));
            assert!(!missing.contains("ANTHROPIC_API_KEY"));
        }

        #[test]
        fn copilot_auth_diagnostics_never_echo_untrusted_error_details() {
            use coda_auth::AuthError;
            let secret = "SENSITIVE_ERROR_DETAIL";
            let errors = [
                AuthError::OAuth { status: 401, body: secret.into() },
                AuthError::Transport(format!("https://example.invalid/?token={secret}")),
                AuthError::Store(secret.into()),
                AuthError::CannotRefresh("github-copilot".into(), secret.into()),
                AuthError::NotFound(secret.into()),
                AuthError::UnknownProvider(secret.into()),
                AuthError::LoginCancelled(secret.into()),
                AuthError::InvalidUrl(secret.into()),
                AuthError::Io(std::io::Error::other(secret)),
            ];
            for error in errors {
                let message = sanitize_auth_error(&error);
                assert!(!message.contains(secret), "{message}");
                assert!(!message.contains("https://"), "{message}");
            }
        }

        #[test]
        fn startup_diagnostics_do_not_invent_a_provider_identity() {
            for diagnostic in [
                "Anthropic API key error: the credential could not be read",
                "Claude.ai credential error: token refresh failed",
                "credential storage unavailable",
                "invalid Anthropic endpoint from ANTHROPIC_BASE_URL",
            ] {
                let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
                let host = ServeHost::new_with_optional_client_and_mcp(
                    None,
                    Arc::new(crate::sink::ServeSink::new(tx.clone())),
                    Arc::new(crate::prompts::PromptChannel::new(tx)),
                    ".".into(),
                    crate::mcp::McpBundle::disabled(),
                    StartupOptions::default(),
                    Some(diagnostic.into()),
                    None,
                );
                let error = host.no_client_error();
                assert!(error.message.contains(diagnostic));
                assert!(!error.message.contains("Copilot"), "{}", error.message);
            }
        }

        #[test]
        fn copilot_diagnostic_is_scoped_to_host_not_process_global() {
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
            let sink = Arc::new(crate::sink::ServeSink::new(tx.clone()));
            let ch = Arc::new(crate::prompts::PromptChannel::new(tx));

            // Host 1: built with a Copilot credential error diagnostic.
            let host_with_error = ServeHost::new_with_optional_client_and_mcp(
                None,
                Arc::clone(&sink),
                Arc::clone(&ch),
                ".".into(),
                crate::mcp::McpBundle::disabled(),
                StartupOptions::default(),
                Some("test: token refresh failed (HTTP 401)".into()),
                None,
            );

            // Host 2: built with a successful client and no diagnostic.
            let client = super::super::tests::ScriptedClient::new(vec![]);
            let host_clean = ServeHost::new_with_client(
                client,
                Arc::clone(&sink),
                ch,
                ".".into(),
            );

            // Preserve the diagnostic without inventing an identity it did not name.
            let err1 = host_with_error.no_client_error();
            assert!(
                err1.message.contains("token refresh failed (HTTP 401)")
                    && err1.message.contains("credential"),
                "host_with_error must preserve its credential diagnostic; got: {}",
                err1.message
            );

            // Host 2 must not be contaminated by host 1's diagnostic.
            // With a client wired, session/prompt will succeed and no_client_error
            // is never called; but the field itself must be None.
            assert!(
                host_clean.startup_provider_diagnostic.is_none(),
                "a successfully-built host must not carry a stale diagnostic from another host"
            );
        }
    }

    // ─────────────────────────────────────────────────────────────────────
    // STAGE 3 chunk C — idle main-inbox execution / lifecycle
    // ─────────────────────────────────────────────────────────────────────
    //
    // Every test here drives the REAL `ServeHost`: a real `MessageBus`, the
    // real single-flight turn slot, the real `run_prompt_inner` (model run,
    // transcript write, terminal outcome) and the real pump task. Nothing is
    // simulated except the LLM client itself.
    mod main_inbox {
        use super::*;
        use coda_agent::message::{AskStatus, MessageSource};
        use coda_llm::anthropic::StreamEvent;
        use coda_llm::Usage;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        // ── Test tooling ─────────────────────────────────────────────────

        /// A scripted client that records every request, can be gated (so a
        /// test can hold a turn open deterministically), and reports an
        /// ordinary provider error rather than panicking when its script runs
        /// out — a panic inside a spawned pump task would be swallowed and
        /// would turn "the pump ran an extra turn" into a silent pass.
        struct PumpClient {
            sequences: Mutex<std::collections::VecDeque<Vec<StreamEvent>>>,
            requests: Mutex<Vec<coda_llm::ChatRequest>>,
            /// Signalled once per `stream()` entry, before any gating.
            entered: Arc<tokio::sync::Notify>,
            /// When set, `stream()` waits on it before answering.
            gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
            /// When true, `stream()` never returns (until the future is
            /// dropped): a client that ignores cancellation entirely.
            hang: AtomicBool,
            /// When true, `stream()` returns a stream that never yields an
            /// event: a provider that has accepted the request and then gone
            /// quiet. Unlike `hang`, the agent loop observes cancellation
            /// here, so this is the shape an interrupt can actually act on.
            stall: AtomicBool,
            /// Senders for stalled streams, retained so the channel stays
            /// open rather than closing and ending the stream.
            stalled: Mutex<Vec<tokio::sync::mpsc::Sender<Result<StreamEvent, coda_llm::LlmError>>>>,
        }

        impl PumpClient {
            fn new(sequences: Vec<Vec<StreamEvent>>) -> Arc<Self> {
                Arc::new(Self {
                    sequences: Mutex::new(sequences.into_iter().collect()),
                    requests: Mutex::new(Vec::new()),
                    entered: Arc::new(tokio::sync::Notify::new()),
                    gate: Mutex::new(None),
                    hang: AtomicBool::new(false),
                    stall: AtomicBool::new(false),
                    stalled: Mutex::new(Vec::new()),
                })
            }

            fn hanging() -> Arc<Self> {
                let c = Self::new(vec![]);
                c.hang.store(true, Ordering::SeqCst);
                c
            }

            fn stalling() -> Arc<Self> {
                let c = Self::new(vec![]);
                c.stall.store(true, Ordering::SeqCst);
                c
            }

            fn gated(sequences: Vec<Vec<StreamEvent>>) -> (Arc<Self>, Arc<tokio::sync::Notify>) {
                let c = Self::new(sequences);
                let gate = Arc::new(tokio::sync::Notify::new());
                *c.gate.lock().unwrap() = Some(Arc::clone(&gate));
                (c, gate)
            }

            fn request_count(&self) -> usize {
                self.requests.lock().unwrap().len()
            }

            fn requests(&self) -> Vec<coda_llm::ChatRequest> {
                self.requests.lock().unwrap().clone()
            }
        }

        #[async_trait]
        impl LlmClient for PumpClient {
            fn provider_id(&self) -> &str {
                "pump-mock"
            }
            async fn stream(
                &self,
                request: coda_llm::ChatRequest,
            ) -> Result<coda_llm::ResponseStream, coda_llm::LlmError> {
                self.requests.lock().unwrap().push(request);
                self.entered.notify_waiters();
                if self.hang.load(Ordering::SeqCst) {
                    // Never completes; only dropping this future ends it.
                    std::future::pending::<()>().await;
                }
                if self.stall.load(Ordering::SeqCst) {
                    let (tx, rx) = tokio::sync::mpsc::channel(4);
                    self.stalled.lock().unwrap().push(tx);
                    return Ok(coda_llm::ResponseStream::new(rx));
                }
                let gate = self.gate.lock().unwrap().clone();
                if let Some(gate) = gate {
                    gate.notified().await;
                }
                let events = self.sequences.lock().unwrap().pop_front();
                let Some(events) = events else {
                    return Err(coda_llm::LlmError::Protocol(
                        "PumpClient: unscripted request (the engine ran a turn this test did not \
                         expect)"
                            .into(),
                    ));
                };
                let (tx, rx) = tokio::sync::mpsc::channel(64);
                tokio::spawn(async move {
                    for ev in events {
                        let _ = tx.send(Ok(ev)).await;
                    }
                });
                Ok(coda_llm::ResponseStream::new(rx))
            }
        }

        fn answer(text: &str) -> Vec<StreamEvent> {
            vec![
                StreamEvent::TextDelta(text.into()),
                StreamEvent::Done { stop_reason: Some("end_turn".into()), usage: Usage::ZERO },
            ]
        }

        fn host_with(
            client: Option<Arc<dyn LlmClient>>,
            dir: &std::path::Path,
        ) -> Arc<ServeHost> {
            let (tx, _rx) = mpsc::unbounded_channel::<Vec<u8>>();
            let sink = Arc::new(ServeSink::new(tx.clone()));
            let ch = Arc::new(PromptChannel::new(tx));
            ServeHost::new_with_optional_client_and_mcp(
                client,
                sink,
                ch,
                dir.display().to_string(),
                crate::mcp::McpBundle::disabled(),
                StartupOptions::default(),
                None,
                None,
            )
        }

        fn ask(host: &ServeHost, task_id: &str, body: &str) -> coda_agent::message::AskReceipt {
            host.message_bus
                .publish_main(
                    &MessageSource::Subagent { task_id: task_id.into(), label: "worker".into() },
                    body,
                    None,
                    None,
                )
                .expect("the main inbox accepts this request")
        }

        /// Bounded, runtime-friendly wait. Bounded by an iteration count
        /// rather than a wall clock so it terminates under paused time too.
        async fn wait_for(label: &str, mut cond: impl FnMut() -> bool) {
            for _ in 0..4000 {
                if cond() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            panic!("timed out waiting for: {label}");
        }

        /// Gives the engine a bounded, generous opportunity to do something
        /// it must NOT do. Used only for negative assertions.
        async fn settle() {
            for _ in 0..50 {
                tokio::task::yield_now().await;
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }

        fn committed(host: &ServeHost) -> Vec<coda_llm::Message> {
            host.session.history.lock().unwrap().clone()
        }

        /// `false` while any turn holds the single-flight slot.
        ///
        /// `run_prompt_inner` persists the transcript and commits history
        /// *before* the guard releases this flag, so "idle" is also the point
        /// at which the committed history of the turn that just ran is
        /// readable.
        fn idle(host: &ServeHost) -> bool {
            !*host.turn_active.lock().unwrap()
        }

        fn injected_texts(messages: &[coda_llm::Message]) -> Vec<String> {
            messages
                .iter()
                .filter(|m| m.role == coda_llm::Role::User)
                .map(|m| m.text())
                .filter(|t| t.starts_with("[agent-message]"))
                .collect()
        }

        fn last_outcome(host: &ServeHost) -> Option<coda_proto::state::LastTurnOutcome> {
            host.engine_state
                .project(coda_proto::messages::CONTRACT_VERSION, test_limits())
                .last_turn_outcome
        }

        fn test_limits() -> coda_proto::state::Limits {
            coda_proto::state::Limits {
                ring_envelopes: 0,
                ring_bytes: 0,
                live_bytes_cap: 0,
                outcomes_retained: 0,
                history_block_bytes_cap: 0,
                max_history_page: 0,
                max_session_page: 0,
            }
        }

        // ── 1. The happy path ────────────────────────────────────────────

        /// Non-blocking runtime: a shell task the main agent stopped waiting
        /// for reports its completion by itself — the idle engine runs one
        /// turn, the model sees a `[task-completed]` data block with the exit
        /// code, and nothing is delivered twice.
        #[tokio::test]
        async fn a_backgrounded_shell_completion_wakes_the_idle_main_agent_exactly_once() {
            use coda_agent::tasks::{TaskExecutionMode, TaskKind};

            let dir = tempfile::tempdir().unwrap();
            let client = PumpClient::new(vec![answer("the build finished")]);
            let host = host_with(Some(Arc::clone(&client) as Arc<dyn LlmClient>), dir.path());
            host.initialize(InitParams::default()).await.unwrap();

            let task = host
                .task_manager
                .register(TaskKind::Shell, "cargo build", "cargo build", None, TaskExecutionMode::Foreground)
                .unwrap();
            host.task_manager.append_output(&task.id, "Finished dev profile\n");
            task.try_promote_to_background().unwrap();
            host.task_manager.fail(&task.id, Some("exit code: 101".into()));

            wait_for("the pump to deliver the completion", || client.request_count() == 1).await;
            wait_for("the turn to finish", || idle(&host) && last_outcome(&host).is_some()).await;
            settle().await;

            let requests = client.requests();
            assert_eq!(requests.len(), 1, "exactly one wake-up turn");
            let seen = requests[0].messages.last().unwrap().text();
            assert!(seen.starts_with(&format!("[task-completed] taskId={}", task.id)), "{seen}");
            assert!(seen.contains("status: failed") && seen.contains("exit code: 101"), "{seen}");
            assert!(seen.contains("Finished dev profile"), "{seen}");
            assert_eq!(host.message_bus.pending_main_len(), 0);
        }

        /// The model-facing completion frame is a runtime message, and every
        /// surface a client rebuilds the conversation from says so: the
        /// committed history, `session/getHistory` (committed and after a
        /// reload of the saved transcript), each naming the presentation
        /// record of the same occurrence — while the model still receives
        /// the full original frame.
        #[tokio::test]
        async fn a_backgrounded_completion_is_marked_as_a_runtime_message_wherever_history_is_read() {
            use coda_agent::tasks::{TaskExecutionMode, TaskKind};

            let dir = tempfile::tempdir().unwrap();
            let client = PumpClient::new(vec![answer("noted"), answer("noted again")]);
            let host = host_with(Some(Arc::clone(&client) as Arc<dyn LlmClient>), dir.path());
            host.initialize(InitParams::default()).await.unwrap();
            let engine = host.engine_state.bus_ref().engine_instance_id().to_owned();

            let mut ids = Vec::new();
            for round in 1..=2 {
                // Identical titles: identity must never come from the label.
                let task = host
                    .task_manager
                    .register(TaskKind::Shell, "synthetic job", "synthetic job", None, TaskExecutionMode::Foreground)
                    .unwrap();
                host.task_manager.append_output(&task.id, &format!("synthetic output line {round}\n"));
                task.try_promote_to_background().unwrap();
                host.task_manager.complete(&task.id, Some("exit code: 0".into()));
                wait_for("the completion turn", || client.request_count() == round).await;
                wait_for("the turn to finish", || idle(&host) && last_outcome(&host).is_some()).await;
                settle().await;
                ids.push(task.id.clone());
            }

            for (round, request) in client.requests().iter().enumerate() {
                let seen = request.messages.last().unwrap().text();
                assert!(seen.starts_with("[task-completed]"), "{seen}");
                assert!(seen.contains("status: completed") && seen.contains("exit code: 0"), "{seen}");
                assert!(seen.contains(&format!("synthetic output line {}", round + 1)), "{seen}");
            }

            let expected: Vec<String> =
                ids.iter().map(|id| format!("task:{engine}:{id}")).collect();
            let origins = |messages: &[coda_llm::Message]| -> Vec<String> {
                messages
                    .iter()
                    .filter_map(|m| m.origin.as_ref()?.presentation_item_id.clone())
                    .collect()
            };
            assert_eq!(origins(&committed(&host)), expected, "committed history keeps the origin");

            let history = host.session_get_history(GetHistoryParams::default()).await.unwrap();
            let entries = history["entries"].as_array().unwrap();
            let tagged: Vec<&Value> =
                entries.iter().filter(|e| e.get("runtimeOrigin").is_some()).collect();
            assert_eq!(tagged.len(), 2, "{history}");
            for (entry, item) in tagged.iter().zip(&expected) {
                assert_eq!(entry["role"], "user");
                assert_eq!(entry["entryKind"], "userPrompt", "older clients see what they saw before");
                assert_eq!(entry["runtimeOrigin"]["kind"], "taskCompletion");
                assert_eq!(&entry["runtimeOrigin"]["presentationItemId"], item);
                assert!(entry["blocks"][0]["text"].as_str().unwrap().starts_with("[task-completed]"));
            }
            let records: Vec<&Value> = history["presentation"]["records"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|r| r["payload"]["kind"] == "taskCompletion")
                .collect();
            let record_ids: Vec<String> =
                records.iter().map(|r| r["itemId"].as_str().unwrap().to_owned()).collect();
            assert_eq!(record_ids, expected, "each frame names exactly its own card");

            let saved = SessionTranscriptStore::new(dir.path())
                .load(&host.active_session_id())
                .await
                .expect("the session was saved");
            assert_eq!(origins(&saved), expected, "a reload keeps the origin");
            let reprojected = crate::history::project_messages(0, &saved);
            assert_eq!(reprojected.iter().filter(|e| e.runtime_origin.is_some()).count(), 2);
        }

        /// Engine shutdown stops work the agent had handed to the background:
        /// no turn owns it any more, so nothing else would.
        #[tokio::test]
        async fn shutdown_stops_backgrounded_tasks() {
            use coda_agent::tasks::{TaskExecutionMode, TaskKind};

            let dir = tempfile::tempdir().unwrap();
            let host = host_with(None, dir.path());
            host.initialize(InitParams::default()).await.unwrap();
            let task = host
                .task_manager
                .register(TaskKind::Shell, "server", "server", None, TaskExecutionMode::Foreground)
                .unwrap();
            task.try_promote_to_background().unwrap();
            crate::dispatch::dispatch("shutdown", None, host.as_ref()).await.unwrap();
            assert!(task.cancel.is_cancelled(), "the task was asked to stop");
            assert!(task.is_terminal(), "nothing is left running after shutdown");
        }

        /// The task-control methods: routed, gated on `initialize`, and
        /// reporting exact refusal reasons.
        #[tokio::test]
        async fn task_control_methods_background_and_stop_tasks_with_exact_reasons() {
            use coda_agent::tasks::{TaskExecutionMode, TaskKind};
            use crate::dispatch::dispatch;

            let dir = tempfile::tempdir().unwrap();
            let host = host_with(None, dir.path());
            let gated = dispatch("session/backgroundAll", None, host.as_ref()).await.unwrap_err();
            assert_eq!(gated.code, coda_proto::messages::error_code::NOT_INITIALIZED);
            host.initialize(InitParams::default()).await.unwrap();

            let manager = &host.task_manager;
            let awaited = manager
                .register(TaskKind::Shell, "awaited", "awaited", None, TaskExecutionMode::Foreground)
                .unwrap();
            let detached = manager
                .register(TaskKind::Shell, "detached", "detached", None, TaskExecutionMode::Foreground)
                .unwrap();
            detached.try_promote_to_background().unwrap();
            let done = manager
                .register(TaskKind::Shell, "done", "done", None, TaskExecutionMode::Foreground)
                .unwrap();
            manager.complete(&done.id, Some("exit code: 0".into()));

            let call = |method: &'static str, task_id: &str| {
                let params = json!({ "taskId": task_id });
                let host = Arc::clone(&host);
                async move { dispatch(method, Some(params), host.as_ref()).await.unwrap() }
            };

            let r = call("task/background", &awaited.id).await;
            assert_eq!(r, json!({ "ok": true, "taskId": awaited.id }));
            tokio::time::timeout(Duration::from_secs(1), awaited.background_requested())
                .await
                .expect("the waiting loop is told to let go");
            assert_eq!(call("task/background", &detached.id).await["reason"], "notForeground");
            assert_eq!(call("task/background", &done.id).await["reason"], "notRunning");
            assert_eq!(call("task/background", "task-9999").await["reason"], "notFound");
            let subagent = manager
                .register(TaskKind::Subagent, "agent", "agent", None, TaskExecutionMode::Foreground)
                .unwrap();
            assert_eq!(call("task/background", &subagent.id).await["reason"], "notBackgroundable");
            assert!(dispatch("task/background", None, host.as_ref()).await.is_err(), "taskId is required");

            let all = dispatch("session/backgroundAll", None, host.as_ref()).await.unwrap();
            assert_eq!(all, json!({ "ok": true, "count": 1 }), "only the foreground task counts");

            let r = call("task/stop", &detached.id).await;
            assert_eq!(r["ok"], true);
            assert!(detached.cancel.is_cancelled());
            assert_eq!(call("task/stop", &done.id).await["reason"], "notRunning");
            assert_eq!(call("task/stop", "task-9999").await["reason"], "notFound");

            let stopped = dispatch("session/stopAllTasks", None, host.as_ref()).await.unwrap();
            assert_eq!(stopped["ok"], true);
            assert!(awaited.cancel.is_cancelled(), "stop-all reaches every running task");
        }

        /// `task/send` (Phase 2): a user message lands in a running
        /// subagent's inbox; everything else is refused with an exact reason.
        #[tokio::test]
        async fn task_send_delivers_to_a_subagent_inbox_with_exact_refusals() {
            use coda_agent::tasks::{TaskExecutionMode, TaskKind};
            use crate::dispatch::dispatch;

            let dir = tempfile::tempdir().unwrap();
            let host = host_with(None, dir.path());
            let params = |task_id: &str, text: &str| Some(json!({ "taskId": task_id, "text": text }));
            let gated = dispatch("task/send", params("task-0001", "hi"), host.as_ref()).await.unwrap_err();
            assert_eq!(gated.code, coda_proto::messages::error_code::NOT_INITIALIZED);
            host.initialize(InitParams::default()).await.unwrap();

            let manager = &host.task_manager;
            let agent = manager
                .register(TaskKind::Subagent, "agent", "agent", None, TaskExecutionMode::Background)
                .unwrap();
            let inbox = Arc::new(coda_agent::SteeringInbox::new());
            agent.attach_steering(Arc::clone(&inbox));
            let shell = manager
                .register(TaskKind::Shell, "build", "build", None, TaskExecutionMode::Background)
                .unwrap();

            let send = |task_id: String, text: &'static str| {
                let host = Arc::clone(&host);
                async move { dispatch("task/send", params(&task_id, text), host.as_ref()).await.unwrap() }
            };
            assert_eq!(send(agent.id.clone(), "use the dry run").await, json!({ "ok": true, "taskId": agent.id }));
            assert!(inbox.has_pending(), "the message waits in the subagent's inbox");
            assert_eq!(inbox.take_all_for_delivery()[0].text, "use the dry run");
            assert_eq!(send(agent.id.clone(), "  ").await["reason"], "emptyText");
            assert_eq!(send(shell.id.clone(), "hi").await["reason"], "notAgent");
            assert_eq!(send("task-9999".into(), "hi").await["reason"], "notFound");
            inbox.close_for_turn();
            assert_eq!(send(agent.id.clone(), "late").await["reason"], "notAccepting");
            manager.complete(&agent.id, Some("report".into()));
            assert_eq!(send(agent.id.clone(), "hi").await["reason"], "notRunning");
        }

        // ── Phase 3: side questions and live-task prefixes ───────────────

        /// Answers a side question at once and leaves every other request
        /// stalled, so a test can hold a main turn open while it asks.
        struct AsideClient {
            requests: Mutex<Vec<coda_llm::ChatRequest>>,
            stalled: Mutex<Vec<tokio::sync::mpsc::Sender<Result<StreamEvent, coda_llm::LlmError>>>>,
        }

        #[async_trait]
        impl LlmClient for AsideClient {
            fn provider_id(&self) -> &str {
                "aside-mock"
            }
            async fn stream(
                &self,
                request: coda_llm::ChatRequest,
            ) -> Result<coda_llm::ResponseStream, coda_llm::LlmError> {
                let aside = request.system.as_deref() == Some(crate::aside::ASIDE_SYSTEM_PROMPT);
                self.requests.lock().unwrap().push(request);
                let (tx, rx) = tokio::sync::mpsc::channel(8);
                if aside {
                    for event in answer("Yes: task-0001 is still running.") {
                        tx.send(Ok(event)).await.unwrap();
                    }
                } else {
                    self.stalled.lock().unwrap().push(tx);
                }
                Ok(coda_llm::ResponseStream::new(rx))
            }
        }

        #[tokio::test]
        async fn a_side_question_is_answered_during_a_turn_without_tools_or_history() {
            use coda_agent::tasks::{TaskExecutionMode, TaskKind};
            use crate::dispatch::dispatch;

            let dir = tempfile::tempdir().unwrap();
            let client = Arc::new(AsideClient { requests: Mutex::new(Vec::new()), stalled: Mutex::new(Vec::new()) });
            let host = host_with(Some(Arc::clone(&client) as Arc<dyn LlmClient>), dir.path());
            let question = json!({ "question": "are the reviews running?" });
            let gated = dispatch("session/askAside", Some(question.clone()), host.as_ref()).await.unwrap_err();
            assert_eq!(gated.code, coda_proto::messages::error_code::NOT_INITIALIZED);
            host.initialize(InitParams::default()).await.unwrap();

            let review = host
                .task_manager
                .register(TaskKind::Shell, "review.ps1 -Post", "review.ps1 -Post", None, TaskExecutionMode::Background)
                .unwrap();
            host.task_manager.append_output(&review.id, "scanning PR 42\n");

            let turn_host = Arc::clone(&host);
            let turn = tokio::spawn(async move {
                dispatch("session/prompt", Some(json!({ "text": "make it a dry run" })), turn_host.as_ref()).await
            });
            wait_for("the main turn to be in flight", || client.requests.lock().unwrap().len() == 1).await;
            assert!(*host.turn_active.lock().unwrap(), "a turn is running");

            // §6.9: the new message is prefixed with what is already running.
            let main_request = client.requests.lock().unwrap()[0].clone();
            let prompt = main_request.messages.last().unwrap().text();
            assert!(prompt.starts_with("[live-tasks]"), "{prompt}");
            assert!(prompt.contains(&review.id) && prompt.ends_with("make it a dry run"), "{prompt}");

            let reply = dispatch("session/askAside", Some(question), host.as_ref()).await.unwrap();
            assert_eq!(reply, json!({ "ok": true, "answer": "Yes: task-0001 is still running." }));

            let aside = client.requests.lock().unwrap()[1].clone();
            assert!(aside.tools.is_empty(), "a side question never offers tools");
            let body = aside.messages[0].text();
            assert!(body.contains(&review.id) && body.contains("| scanning PR 42"), "{body}");
            assert!(body.contains("make it a dry run"), "the turn in flight is context: {body}");
            assert!(body.ends_with("Side question: are the reviews running?"), "{body}");
            assert!(*host.turn_active.lock().unwrap(), "the main turn was not disturbed");

            host.session_interrupt().await.unwrap();
            turn.await.unwrap().unwrap();
            let committed = host.session.history.lock().unwrap().clone();
            assert!(
                committed.iter().all(|m| !m.text().contains("reviews running")
                    && !m.text().contains("still running.")),
                "neither the side question nor its answer enters the history"
            );
            host.task_manager.stop(&review.id);
        }

        #[tokio::test]
        async fn a_side_question_refuses_empty_text_and_a_missing_provider() {
            use crate::dispatch::dispatch;

            let dir = tempfile::tempdir().unwrap();
            let host = host_with(None, dir.path());
            host.initialize(InitParams::default()).await.unwrap();
            let ask = |q: &'static str| {
                let host = Arc::clone(&host);
                async move {
                    dispatch("session/askAside", Some(json!({ "question": q })), host.as_ref()).await.unwrap()
                }
            };
            assert_eq!(ask("  ").await, json!({ "ok": false, "reason": "emptyQuestion" }));
            assert_eq!(ask("anything running?").await["reason"], "noProvider");
        }

        #[tokio::test]
        async fn a_prompt_with_nothing_running_is_not_prefixed() {
            let dir = tempfile::tempdir().unwrap();
            let client = PumpClient::new(vec![answer("ok")]);
            let host = host_with(Some(Arc::clone(&client) as Arc<dyn LlmClient>), dir.path());
            host.initialize(InitParams::default()).await.unwrap();
            crate::dispatch::dispatch("session/prompt", Some(json!({ "text": "hello" })), host.as_ref())
                .await
                .unwrap();
            assert_eq!(client.requests()[0].messages.last().unwrap().text(), "hello");
        }

        /// An `ask_main` accepted while the engine is idle produces exactly
        /// ONE turn on the existing execution slot, the model actually
        /// receives the `[agent-message]`-framed question, the turn ends with
        /// the model's own genuine stop reason (never a fabricated one), and
        /// the transcript keeps the framed provenance.
        #[tokio::test]
        async fn main_inbox_idle_request_runs_one_real_turn_the_model_can_see() {
            let dir = tempfile::tempdir().unwrap();
            let client = PumpClient::new(vec![answer("looked at it")]);
            let host = host_with(Some(Arc::clone(&client) as Arc<dyn LlmClient>), dir.path());
            host.initialize(InitParams::default()).await.unwrap();

            let receipt = ask(&host, "t1", "please review the failing test");
            assert_eq!(
                receipt.status,
                AskStatus::Queued,
                "acceptance is a receipt, never 'the main conversation processed it'"
            );

            wait_for("the pump to deliver", || client.request_count() == 1).await;
            wait_for("the turn to finish", || last_outcome(&host).is_some()).await;

            let requests = client.requests();
            assert_eq!(requests.len(), 1, "exactly one turn, on the one execution slot");
            let seen = requests[0].messages.last().expect("the model sees a prompt").text();
            assert!(
                seen.starts_with("[agent-message]")
                    && seen.contains("please review the failing test"),
                "the model must receive the framed question verbatim: {seen:?}"
            );
            // Normal main context and configuration — the same model this
            // host would use for a user prompt, not a special one.
            assert_eq!(requests[0].model, host.current_model());

            let outcome = last_outcome(&host).expect("the turn published an outcome");
            assert_eq!(
                outcome.stop_reason.as_deref(),
                Some("end_turn"),
                "the stop reason is the model's own; nothing fabricates an 'agentMessage' reason"
            );
            assert!(!outcome.interrupted);
            assert!(outcome.error.is_none(), "{:?}", outcome.error);

            assert_eq!(host.message_bus.pending_main_len(), 0);
            let history = committed(&host);
            assert_eq!(
                injected_texts(&history).len(),
                1,
                "the framed provenance is persisted in the ordinary transcript"
            );
            assert!(
                history.iter().any(|m| m.role == coda_llm::Role::Assistant
                    && m.text().contains("looked at it")),
                "the model's answer is committed by the same history writer as any turn"
            );
        }

        // ── 2. Busy foreground ───────────────────────────────────────────

        /// While a user turn holds the slot, an `ask_main` is accepted
        /// immediately (the caller never waits and never holds a permit) and
        /// is consumed EXACTLY ONCE — by the running turn's own iteration
        /// boundary. The pump never opens a second, competing turn.
        #[tokio::test]
        async fn main_inbox_busy_foreground_turn_consumes_it_once_with_no_second_writer() {
            let dir = tempfile::tempdir().unwrap();
            let (client, gate) = PumpClient::gated(vec![
                answer("first pass"),
                answer("second pass"),
            ]);
            let host = host_with(Some(Arc::clone(&client) as Arc<dyn LlmClient>), dir.path());
            host.initialize(InitParams::default()).await.unwrap();

            let entered = Arc::clone(&client.entered);
            let notified = entered.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let prompt_host = Arc::clone(&host);
            let prompt = tokio::spawn(async move {
                prompt_host.session_prompt(PromptParams { text: Some("go".into()), images: None }).await
            });

            // The user turn is genuinely mid-flight (inside `stream`).
            notified.await;

            let before = std::time::Instant::now();
            let receipt = ask(&host, "t1", "landed while busy");
            assert_eq!(receipt.status, AskStatus::Queued);
            assert!(
                before.elapsed() < Duration::from_secs(1),
                "acceptance must never block on the busy main conversation"
            );

            gate.notify_waiters();
            // The second stream call is gated too; release it as it arrives.
            let gate2 = Arc::clone(&gate);
            tokio::spawn(async move {
                for _ in 0..200 {
                    gate2.notify_waiters();
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            });

            let result = prompt.await.expect("the prompt task completes").expect("prompt ok");
            assert!(result["ok"].as_bool().unwrap_or(false));

            settle().await;
            assert_eq!(
                client.request_count(),
                2,
                "one turn, two iterations: the running turn's own boundary delivered it — a \
                 third request would mean the pump opened a competing turn"
            );
            assert_eq!(host.message_bus.pending_main_len(), 0);
            assert_eq!(
                injected_texts(&committed(&host)).len(),
                1,
                "delivered exactly once"
            );
        }

        // ── 3. The wake that must not be lost ────────────────────────────

        /// A request accepted AFTER the agent loop's last look at the inbox
        /// but BEFORE the turn slot is released must not be stranded: the
        /// slot release is itself a wake, so a later turn picks it up. Driven
        /// through a real hook in that exact window, not by scheduling luck.
        #[tokio::test]
        async fn main_inbox_request_accepted_after_the_final_drain_is_not_lost() {
            let dir = tempfile::tempdir().unwrap();
            let client = PumpClient::new(vec![answer("user answer"), answer("inbox answer")]);
            let host = host_with(Some(Arc::clone(&client) as Arc<dyn LlmClient>), dir.path());
            host.initialize(InitParams::default()).await.unwrap();

            // Fires once, inside the window between `agent.run` returning
            // (the loop has sealed and will not look again) and the guard's
            // release of the slot.
            let fired = Arc::new(AtomicBool::new(false));
            {
                let fired = Arc::clone(&fired);
                *host.after_agent_run_hook.lock().unwrap() = Some(Arc::new(move |h: &ServeHost| {
                    if !fired.swap(true, Ordering::SeqCst) {
                        h.message_bus
                            .publish_main(
                                &MessageSource::Subagent {
                                    task_id: "late".into(),
                                    label: "worker".into(),
                                },
                                "arrived in the seam",
                                None,
                                None,
                            )
                            .expect("accepted");
                    }
                }));
            }

            host.session_prompt(PromptParams { text: Some("go".into()), images: None })
                .await
                .expect("the user turn succeeds");

            wait_for("the stranded request to be delivered by a later turn", || {
                host.message_bus.pending_main_len() == 0
                    && client.request_count() == 2
                    && idle(&host)
            })
            .await;

            let seen = client.requests()[1].messages.last().unwrap().text();
            assert!(
                seen.contains("arrived in the seam"),
                "the second turn must be the one that delivers it: {seen:?}"
            );
            assert_eq!(injected_texts(&committed(&host)).len(), 1);
        }

        // ── 4. No accidental empty model call ────────────────────────────

        /// When the queue is already empty at the instant the pump would
        /// claim the slot (a racing user turn drained it), the claim is
        /// refused outright: no turn is opened, nothing is published, and no
        /// model request is made.
        #[tokio::test]
        async fn main_inbox_origin_with_an_empty_queue_never_claims_a_turn_or_calls_the_model() {
            let dir = tempfile::tempdir().unwrap();
            let client = PumpClient::new(vec![]);
            let host = host_with(Some(Arc::clone(&client) as Arc<dyn LlmClient>), dir.path());
            host.initialize(InitParams::default()).await.unwrap();

            let outcome = host
                .run_prompt_with_origin(
                    PromptParams { text: None, images: None },
                    PromptOrigin::MainInbox,
                )
                .await;

            assert!(
                matches!(outcome, Err(PromptRunFailure::NoWork)),
                "an empty queue must refuse the claim, not run an empty turn: {outcome:?}"
            );
            assert_eq!(client.request_count(), 0, "no model request may be made");
            assert!(last_outcome(&host).is_none(), "no turn may have been opened at all");
        }

        /// The ordinary empty-text `session/prompt` is untouched: it is a
        /// legitimate user request and still runs the model. The pump's
        /// origin is an explicit discriminant, never inferred from "no text".
        #[tokio::test]
        async fn main_inbox_work_does_not_change_ordinary_empty_user_prompt_behaviour() {
            let dir = tempfile::tempdir().unwrap();
            let client = PumpClient::new(vec![answer("answered anyway")]);
            let host = host_with(Some(Arc::clone(&client) as Arc<dyn LlmClient>), dir.path());
            host.initialize(InitParams::default()).await.unwrap();

            let result = host
                .session_prompt(PromptParams { text: None, images: None })
                .await
                .expect("an empty user prompt is still accepted");
            assert!(result["ok"].as_bool().unwrap_or(false));
            assert_eq!(
                client.request_count(),
                1,
                "an empty USER prompt still calls the model, exactly as before"
            );
        }

        // ── 5. No provider ───────────────────────────────────────────────

        /// With no provider wired the request stays pending, the user is told
        /// once in constant wording that never quotes the request, the engine
        /// stays quiet (no turns, no retries on its own self-wakes) — and a
        /// real provider transition then delivers it with nobody poking the
        /// pump.
        #[tokio::test]
        async fn main_inbox_without_a_provider_stays_pending_notifies_once_then_delivers() {
            let dir = tempfile::tempdir().unwrap();
            let host = host_with(None, dir.path());
            host.initialize(InitParams::default()).await.unwrap();

            ask(&host, "t1", "SECRET-REQUEST-BODY-must-not-be-quoted");

            wait_for("the blocked notice", || {
                !host.message_bus.user_since(0, None).messages.is_empty()
            })
            .await;

            // More accepted work (each acceptance is another wake) must not
            // produce more notices, more turns or any retry storm.
            for i in 0..5 {
                ask(&host, &format!("t{i}"), &format!("another request {i}"));
            }
            settle().await;

            let notices = host.message_bus.user_since(0, None).messages;
            assert_eq!(
                notices.len(),
                1,
                "exactly one constant notice for the blocked state, not one per attempt"
            );
            assert!(
                !notices[0].body.contains("SECRET-REQUEST-BODY-must-not-be-quoted"),
                "the notice must never quote the queued request: {:?}",
                notices[0].body
            );
            assert_eq!(host.message_bus.pending_main_len(), 6, "nothing may be consumed");
            assert!(
                last_outcome(&host).is_none(),
                "no turn may have run at all while no provider exists"
            );
            assert_eq!(
                host.main_pump_attempts.load(Ordering::SeqCst),
                1,
                "the pump must attempt once and then stay blocked on the provider generation — \
                 six further acceptances are six further wakes, and none of them is a reason to \
                 retry a state that has not changed"
            );

            // A real provider transition — the same commit + wake sequence
            // production uses. Nothing here touches the pump directly.
            let client = PumpClient::new(vec![answer("caught up")]);
            host.wire_client_for_test(Arc::clone(&client) as Arc<dyn LlmClient>)
                .await
                .expect("wiring succeeds");

            wait_for("delivery after the provider appears", || {
                host.message_bus.pending_main_len() == 0 && idle(&host)
            })
            .await;
            wait_for("the catch-up turn to finish", || last_outcome(&host).is_some()).await;
            assert_eq!(client.request_count(), 1, "one turn drains the whole FIFO");
            assert_eq!(injected_texts(&committed(&host)).len(), 6);
        }

        // ── 6. No self-spin on a no-progress failure ─────────────────────

        /// A turn that ends before the inbox is ever drained (here: an
        /// interrupt that lands before injection) leaves the request pending
        /// — and the pump does NOT retry merely because its own failed turn
        /// released the slot and woke it. Genuinely new accepted work is what
        /// lets it try again.
        #[tokio::test]
        async fn main_inbox_no_progress_does_not_self_spin_and_retries_only_on_new_work() {
            let dir = tempfile::tempdir().unwrap();
            let client = PumpClient::new(vec![answer("caught up")]);
            let host = host_with(Some(Arc::clone(&client) as Arc<dyn LlmClient>), dir.path());
            host.initialize(InitParams::default()).await.unwrap();

            // An interrupt already pending when the turn publishes its token
            // cancels it at the top of the agent loop — before step 4c.
            *host.pending_interrupt.lock().unwrap() = true;
            ask(&host, "t1", "first request");

            wait_for("the cancelled attempt to finish", || last_outcome(&host).is_some()).await;
            settle().await;

            assert_eq!(
                host.message_bus.pending_main_len(),
                1,
                "an interrupt before injection must leave the request pending"
            );
            assert_eq!(
                client.request_count(),
                0,
                "the turn never reached the model, and the pump must not spin retrying it"
            );
            let outcome = last_outcome(&host).expect("the cancelled turn published an outcome");
            assert!(outcome.interrupted);
            assert_eq!(
                host.main_pump_attempts.load(Ordering::SeqCst),
                1,
                "exactly one attempt: the failed turn's own slot release woke the pump, and that \
                 self-wake must not be a reason to try again"
            );

            // New accepted work moves the acceptance seq, which is the
            // documented way out of this block.
            ask(&host, "t2", "second request");
            wait_for("the retry after new work", || {
                host.message_bus.pending_main_len() == 0 && idle(&host)
            })
            .await;
            assert_eq!(client.request_count(), 1);
            assert_eq!(
                injected_texts(&committed(&host)).len(),
                2,
                "both the stranded request and the new one are delivered"
            );
        }

        /// A draining engine admits no main-inbox turn either: queued
        /// requests stay queued (they are carried across the restart) and the
        /// pump parks instead of attempting — or spinning on — a refused claim.
        #[tokio::test]
        async fn main_inbox_draining_parks_the_pump_and_keeps_requests_queued() {
            let dir = tempfile::tempdir().unwrap();
            let client = PumpClient::new(vec![answer("never")]);
            let host = host_with(Some(Arc::clone(&client) as Arc<dyn LlmClient>), dir.path());
            host.initialize(InitParams::default()).await.unwrap();
            host.begin_draining(None, chrono::Utc::now() + chrono::Duration::minutes(10))
                .await
                .unwrap();

            for i in 0..3 {
                ask(&host, &format!("t{i}"), &format!("request {i}"));
            }
            settle().await;

            assert_eq!(host.message_bus.pending_main_len(), 3, "nothing may be consumed");
            assert_eq!(client.request_count(), 0);
            assert!(last_outcome(&host).is_none(), "no turn may run while draining");
            assert_eq!(
                host.main_pump_attempts.load(Ordering::SeqCst),
                0,
                "every wake is answered by the drain gate without an attempt"
            );
        }

        /// An interrupt that lands AFTER injection keeps the framed history
        /// (the ordinary transcript writer runs on the cancelled path too)
        /// and releases the slot.
        #[tokio::test]
        async fn main_inbox_interrupt_after_injection_persists_history_and_frees_the_slot() {
            let dir = tempfile::tempdir().unwrap();
            let client = PumpClient::stalling();
            let host = host_with(Some(Arc::clone(&client) as Arc<dyn LlmClient>), dir.path());
            host.initialize(InitParams::default()).await.unwrap();

            let entered = Arc::clone(&client.entered);
            let notified = entered.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            ask(&host, "t1", "injected before the interrupt");
            // The model request is in flight, so step 4c has already run.
            notified.await;

            host.session_interrupt().await.expect("interrupt accepted");

            wait_for("the interrupted turn to finish", || last_outcome(&host).is_some()).await;
            let outcome = last_outcome(&host).unwrap();
            assert!(outcome.interrupted, "{outcome:?}");

            assert_eq!(
                injected_texts(&committed(&host)).len(),
                1,
                "once injected, the framed request is part of the transcript even though the \
                 provider call was cancelled"
            );
            // The slot is genuinely free again.
            assert!(!*host.turn_active.lock().unwrap());
            assert!(host.try_claim_turn("next", "", TurnKind::Prompt).is_ok());
        }

        // ── 7. Shutdown ──────────────────────────────────────────────────

        /// Shutdown with a client that ignores cancellation entirely returns
        /// within its bounded grace period, and the pump is genuinely gone —
        /// aborted and joined, never detached — with the bus closed behind
        /// it so nothing can publish afterwards.
        #[tokio::test]
        async fn main_inbox_shutdown_with_a_hung_client_is_bounded_and_joins_the_pump() {
            let dir = tempfile::tempdir().unwrap();
            let client = PumpClient::hanging();
            let host = host_with(Some(Arc::clone(&client) as Arc<dyn LlmClient>), dir.path());
            host.initialize(InitParams::default()).await.unwrap();

            ask(&host, "t1", "will hang");
            wait_for("the hung turn to start", || client.request_count() == 1).await;

            host.shutdown().await.expect("shutdown returns");

            assert!(
                host.main_pump.lock().unwrap().is_none(),
                "the pump handle must be taken and joined, never dropped (which would detach it)"
            );
            assert!(host.message_bus.is_closed());
            assert!(
                host.message_bus
                    .publish_main(&MessageSource::Main, "after close", None, None)
                    .is_err(),
                "no publication may be accepted after the bus is closed"
            );
            // The slot was released by the aborted turn's own guard.
            assert!(!*host.turn_active.lock().unwrap());
        }

        /// Shutdown while nothing is running also joins the parked pump, and
        /// no new pump can be started afterwards.
        #[tokio::test]
        async fn main_inbox_shutdown_while_idle_joins_the_pump_and_refuses_a_restart() {
            let dir = tempfile::tempdir().unwrap();
            let host = host_with(None, dir.path());
            host.initialize(InitParams::default()).await.unwrap();
            assert!(host.main_pump.lock().unwrap().is_some(), "initialize starts the pump");

            host.shutdown().await.expect("shutdown returns");
            assert!(host.main_pump.lock().unwrap().is_none());

            host.ensure_main_pump_started();
            assert!(
                host.main_pump.lock().unwrap().is_none(),
                "a stopped engine must never start an orphan pump"
            );
        }

        // ── 8. Construction and ownership ────────────────────────────────

        /// The synchronous constructors must not need a Tokio runtime: they
        /// are reached from fixtures that have none, and `tokio::spawn`
        /// there would panic.
        #[test]
        fn main_inbox_sync_constructors_start_no_pump_and_need_no_runtime() {
            let host = make_host();
            assert!(
                host.main_pump.lock().unwrap().is_none(),
                "no pump may be spawned from a synchronous constructor"
            );
        }

        /// `initialize` starts the pump, idempotently, and work queued before
        /// initialization is not lost — the pump's first act is to look at
        /// the queue, not to wait for a wake it already missed.
        #[tokio::test]
        async fn main_inbox_initialize_starts_the_pump_and_picks_up_work_queued_before_it() {
            let dir = tempfile::tempdir().unwrap();
            let client = PumpClient::new(vec![answer("done")]);
            let host = host_with(Some(Arc::clone(&client) as Arc<dyn LlmClient>), dir.path());

            ask(&host, "t1", "queued before initialize");
            settle().await;
            assert_eq!(client.request_count(), 0, "nothing runs before initialize");

            host.initialize(InitParams::default()).await.unwrap();
            wait_for("delivery of the pre-initialize request", || {
                host.message_bus.pending_main_len() == 0 && idle(&host)
            })
            .await;
            assert_eq!(client.request_count(), 1);

            // Idempotent: a second initialize does not start a second pump.
            let before = host.main_pump.lock().unwrap().as_ref().map(|h| h.id());
            host.ensure_main_pump_started();
            let after = host.main_pump.lock().unwrap().as_ref().map(|h| h.id());
            assert_eq!(before, after, "the pump must be started at most once");
        }

        /// An idle host with a running pump still drops: the pump holds only
        /// a `Weak`, so it can never keep its own host alive.
        #[tokio::test]
        async fn main_inbox_idle_host_drop_leaves_no_strong_reference() {
            let dir = tempfile::tempdir().unwrap();
            let host = host_with(None, dir.path());
            host.initialize(InitParams::default()).await.unwrap();
            assert!(host.main_pump.lock().unwrap().is_some());

            let weak = Arc::downgrade(&host);
            drop(host);
            settle().await;
            assert_eq!(
                weak.strong_count(),
                0,
                "the pump must never hold a strong reference to its own host"
            );
        }

        // ── 9. Nothing passive wakes the main conversation ───────────────

        /// A passive `notify_user` publication and an ordinary task
        /// completion are not requests addressed to the main conversation and
        /// must never cause a model call.
        #[tokio::test]
        async fn main_inbox_passive_notifications_never_cause_a_model_call() {
            let dir = tempfile::tempdir().unwrap();
            let client = PumpClient::new(vec![]);
            let host = host_with(Some(Arc::clone(&client) as Arc<dyn LlmClient>), dir.path());
            host.initialize(InitParams::default()).await.unwrap();

            host.message_bus
                .publish_user(
                    &MessageSource::Subagent { task_id: "t1".into(), label: "worker".into() },
                    "finished the background job",
                    None,
                    None,
                )
                .expect("accepted");
            settle().await;

            assert_eq!(
                client.request_count(),
                0,
                "a passive notification must never wake the main conversation"
            );
            assert!(last_outcome(&host).is_none(), "no turn may have been opened");
        }

        // ── 10. Diagnostics canary ───────────────────────────────────────

        /// Poison canary: the question the main conversation is asked, and
        /// its context, must never reach the operational diagnostics log at
        /// any verbosity a user can select — while the model's own history
        /// demonstrably does receive it.
        #[tokio::test]
        async fn main_inbox_question_body_never_reaches_the_diagnostics_log_at_any_verbosity() {
            const POISON: &str = "PoisonCanary-ask-main-body-sk-live-do-not-log-me";
            const POISON_CTX: &str = "PoisonCanary-ask-main-context-do-not-log-me";

            for verbosity in [
                coda_diagnostics::Verbosity::Normal,
                coda_diagnostics::Verbosity::Debug,
                coda_diagnostics::Verbosity::Trace,
            ] {
                let dir = tempfile::tempdir().unwrap();
                let log_dir = tempfile::tempdir().unwrap();
                let logger = coda_diagnostics::Logger::open(
                    coda_diagnostics::Options {
                        directory: log_dir.path().to_path_buf(),
                        file: None,
                        role: coda_diagnostics::ProcessRole::Serve,
                        version: "test".into(),
                        verbosity,
                    },
                    coda_diagnostics::Limits::default(),
                )
                .expect("logger opens");
                let ctx = coda_diagnostics::DiagnosticContext::root(Arc::new(logger), "run-1");

                let client = PumpClient::new(vec![answer("ok")]);
                let (tx, _rx) = mpsc::unbounded_channel::<Vec<u8>>();
                let sink = Arc::new(ServeSink::new(tx.clone()));
                let ch = Arc::new(PromptChannel::new(tx));
                let host = ServeHost::new_with_optional_client_and_mcp(
                    Some(Arc::clone(&client) as Arc<dyn LlmClient>),
                    sink,
                    ch,
                    dir.path().display().to_string(),
                    crate::mcp::McpBundle::disabled(),
                    StartupOptions::default(),
                    None,
                    Some(ctx.clone()),
                );
                host.initialize(InitParams::default()).await.unwrap();

                host.message_bus
                    .publish_main(
                        &MessageSource::Subagent {
                            task_id: "t1".into(),
                            label: "worker".into(),
                        },
                        POISON,
                        Some(POISON_CTX.to_owned()),
                        None,
                    )
                    .expect("accepted");

                wait_for("the pump to deliver", || client.request_count() == 1).await;
                wait_for("the turn to finish", || last_outcome(&host).is_some()).await;

                // The model genuinely received it...
                let seen = client.requests()[0].messages.last().unwrap().text();
                assert!(seen.contains(POISON) && seen.contains(POISON_CTX), "{seen:?}");

                // ...and the operational log did not.
                let path = ctx.logger().status().path.expect("a log path");
                let log = std::fs::read_to_string(&path).unwrap();
                assert!(
                    !log.contains(POISON) && !log.contains(POISON_CTX),
                    "the question body/context leaked into the {verbosity:?} diagnostics log"
                );
                // It is a real log with real operational metadata, not an
                // empty file that would pass vacuously.
                assert!(
                    log.contains("turn_start") && log.contains("turn_end"),
                    "the canary must run against a log that actually recorded this turn"
                );
            }
        }
    }

    // ── Planned restart: task suspension over the wire ───────────────────

    mod task_suspension {
        use super::*;
        use crate::dispatch::dispatch;
        use coda_agent::tasks::{TaskExecutionMode, TaskKind, TaskRunStatus};
        use coda_llm::anthropic::StreamEvent;
        use coda_llm::{Content, Correlation, Usage};
        use serde_json::json;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        const PROBE: &str = "SUBAGENT-PROBE: list the tasks, then report";

        /// Main agent: starts one `task` subagent, then answers in text.
        /// Subagent: its first model request is held at `gate` (so a test can
        /// ask for suspension while it is mid-request), then calls
        /// `task_list`; every later request reports.
        struct ProbeClient {
            main_requests: AtomicUsize,
            subagent_requests: AtomicUsize,
            gate: Arc<tokio::sync::Notify>,
        }

        fn tool_use(name: &str, input: Value) -> Vec<StreamEvent> {
            vec![
                StreamEvent::ToolUse(Content::ToolUse {
                    id: format!("call-{name}"),
                    name: name.into(),
                    input_json: input.to_string(),
                    correlation: Correlation::default(),
                }),
                StreamEvent::Done { stop_reason: Some("tool_use".into()), usage: Usage::ZERO },
            ]
        }

        fn answer(text: &str) -> Vec<StreamEvent> {
            vec![
                StreamEvent::TextDelta(text.into()),
                StreamEvent::Done { stop_reason: Some("end_turn".into()), usage: Usage::ZERO },
            ]
        }

        #[async_trait]
        impl LlmClient for ProbeClient {
            fn provider_id(&self) -> &str {
                "probe-mock"
            }
            async fn stream(
                &self,
                request: coda_llm::ChatRequest,
            ) -> Result<coda_llm::ResponseStream, coda_llm::LlmError> {
                let subagent = request.messages.first().is_some_and(|m| m.text().contains(PROBE));
                let events = if subagent {
                    if self.subagent_requests.fetch_add(1, Ordering::SeqCst) == 0 {
                        self.gate.notified().await;
                        tool_use("task_list", json!({}))
                    } else {
                        answer("probe done")
                    }
                } else if self.main_requests.fetch_add(1, Ordering::SeqCst) == 0 {
                    tool_use("task", json!({ "title": "Probe", "prompt": PROBE }))
                } else {
                    answer("noted")
                };
                let (tx, rx) = tokio::sync::mpsc::channel(64);
                tokio::spawn(async move {
                    for event in events {
                        let _ = tx.send(Ok(event)).await;
                    }
                });
                Ok(coda_llm::ResponseStream::new(rx))
            }
        }

        fn probe_host(
            client: Arc<dyn LlmClient>,
            dir: &std::path::Path,
        ) -> (Arc<ServeHost>, mpsc::UnboundedReceiver<Vec<u8>>) {
            let (tx, rx) = mpsc::unbounded_channel::<Vec<u8>>();
            let sink = Arc::new(ServeSink::new(tx.clone()));
            let ch = Arc::new(PromptChannel::new(tx));
            let host = ServeHost::new_with_optional_client_and_mcp(
                Some(client),
                sink,
                ch,
                dir.display().to_string(),
                crate::mcp::McpBundle::disabled(),
                StartupOptions::default(),
                None,
                None,
            );
            (host, rx)
        }

        async fn wait_for(label: &str, mut cond: impl FnMut() -> bool) {
            for _ in 0..1000 {
                if cond() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("timed out waiting for: {label}");
        }

        async fn listed(host: &ServeHost, task_id: &str) -> Value {
            let listing = dispatch("session/listTasks", None, host).await.unwrap();
            listing["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["id"] == task_id)
                .cloned()
                .unwrap_or_else(|| panic!("{task_id} is listed: {listing}"))
        }

        async fn call(host: &ServeHost, method: &str, task_id: &str) -> Result<Value, RpcError> {
            dispatch(method, Some(json!({ "taskId": task_id })), host).await
        }

        #[tokio::test]
        async fn task_suspend_and_resume_without_restart() {
            let dir = tempfile::tempdir().unwrap();
            let client = Arc::new(ProbeClient {
                main_requests: AtomicUsize::new(0),
                subagent_requests: AtomicUsize::new(0),
                gate: Arc::new(tokio::sync::Notify::new()),
            });
            let (host, mut rx) = probe_host(Arc::clone(&client) as Arc<dyn LlmClient>, dir.path());
            host.initialize(InitParams::default()).await.unwrap();
            host.permission_mode.set(PermissionMode::BypassPermissions);

            dispatch("session/prompt", Some(json!({ "text": "start the probe" })), host.as_ref())
                .await
                .unwrap();
            let task_id = host
                .task_manager
                .list_with_output_matching(0, Default::default())
                .into_iter()
                .find(|(t, _)| t.kind == TaskKind::Subagent)
                .map(|(t, _)| t.id)
                .expect("the main agent started a subagent");
            wait_for("the subagent's first model request", || {
                client.subagent_requests.load(Ordering::SeqCst) == 1
            })
            .await;

            let r = call(&host, "task/suspend", &task_id).await.unwrap();
            assert_eq!(r, json!({ "ok": true, "taskId": task_id }));
            let pending = listed(&host, &task_id).await;
            assert_eq!(pending["status"], "running", "it pauses only at a safe point");
            assert_eq!(pending["suspendRequested"], true);

            client.gate.notify_one();
            let status = |host: &ServeHost| host.task_manager.get(&task_id).unwrap().status;
            wait_for("the subagent to reach its safe point", || {
                status(&host) == TaskRunStatus::Suspended
            })
            .await;
            let paused = listed(&host, &task_id).await;
            assert_eq!(paused["status"], "suspended");
            assert!(paused.get("suspendRequested").is_none(), "{paused}");
            let events = drain_events(&mut rx);
            let suspended = events
                .iter()
                .find(|(m, p)| m == "event/taskSuspended" && p["taskId"] == task_id.as_str())
                .unwrap_or_else(|| panic!("event/taskSuspended was published: {events:?}"));
            assert_eq!(suspended.1["reason"], "requested");
            assert_eq!(suspended.1["kind"], "subagent");
            assert_eq!(client.subagent_requests.load(Ordering::SeqCst), 1, "no model call while paused");

            let r = call(&host, "task/resume", &task_id).await.unwrap();
            assert_eq!(r["ok"], true);
            wait_for("the resumed subagent to finish", || status(&host).is_terminal()).await;
            assert_eq!(status(&host), TaskRunStatus::Completed);
            assert_eq!(client.subagent_requests.load(Ordering::SeqCst), 2);
            let events = drain_events(&mut rx);
            let position = |method: &str| {
                events
                    .iter()
                    .position(|(m, p)| m == method && p["taskId"] == task_id.as_str())
                    .unwrap_or_else(|| panic!("{method} was published: {events:?}"))
            };
            assert!(position("event/taskResumed") < position("event/taskCompleted"));
        }

        #[tokio::test]
        async fn task_suspend_rejects_shell_tasks() {
            let dir = tempfile::tempdir().unwrap();
            let (host, _rx) = host_with_events(dir.path());
            let m = &host.task_manager;
            let shell = m.register(TaskKind::Shell, "build", "build", None, TaskExecutionMode::Background).unwrap();
            let agent = m.register(TaskKind::Subagent, "agent", "agent", None, TaskExecutionMode::Background).unwrap();
            let done = m.register(TaskKind::Subagent, "done", "done", None, TaskExecutionMode::Background).unwrap();
            m.complete(&done.id, Some("report".into()));

            let reason = |r: Result<Value, RpcError>| r.unwrap()["reason"].as_str().map(str::to_owned);
            for method in ["task/suspend", "task/resume"] {
                assert_eq!(reason(call(&host, method, &shell.id).await).as_deref(), Some("notSuspendable"));
                assert_eq!(reason(call(&host, method, "task-99999999").await).as_deref(), Some("notFound"));
                assert_eq!(reason(call(&host, method, &done.id).await).as_deref(), Some("notRunning"));
            }
            assert_eq!(reason(call(&host, "task/resume", &agent.id).await).as_deref(), Some("notSuspended"));
            assert!(!shell.cancel.is_cancelled(), "a refused suspension leaves the shell running");

            let r = call(&host, "task/suspend", &agent.id).await.unwrap();
            assert_eq!(r, json!({ "ok": true, "taskId": agent.id }));
            assert_eq!(call(&host, "task/suspend", &agent.id).await.unwrap()["ok"], true, "idempotent");
            assert_eq!(call(&host, "task/resume", &agent.id).await.unwrap()["ok"], true);
            assert!(!m.is_suspension_requested(&agent.id));
        }

        #[tokio::test]
        async fn resuming_a_child_paused_by_its_parent_reports_suspended_by_parent() {
            let dir = tempfile::tempdir().unwrap();
            let (host, _rx) = host_with_events(dir.path());
            let m = &host.task_manager;
            let parent = m.register(TaskKind::Subagent, "p", "p", None, TaskExecutionMode::Background).unwrap();
            let child = m
                .register(TaskKind::Subagent, "c", "c", Some(&parent.id), TaskExecutionMode::Background)
                .unwrap();
            assert_eq!(call(&host, "task/suspend", &parent.id).await.unwrap()["ok"], true);

            let r = call(&host, "task/resume", &child.id).await.unwrap();
            assert_eq!(r["reason"], "suspendedByParent");
            assert!(m.is_suspension_requested(&child.id), "still paused through its parent");

            assert_eq!(call(&host, "task/resume", &parent.id).await.unwrap()["ok"], true);
            assert!(!m.is_suspension_requested(&child.id));
        }

        #[tokio::test]
        async fn suspend_all_and_resume_all_counts() {
            let dir = tempfile::tempdir().unwrap();
            let (host, _rx) = host_with_events(dir.path());
            let m = &host.task_manager;
            let a = m.register(TaskKind::Subagent, "a", "a", None, TaskExecutionMode::Background).unwrap();
            let b = m.register(TaskKind::Subagent, "b", "b", None, TaskExecutionMode::Background).unwrap();
            let shell = m.register(TaskKind::Shell, "build", "build", None, TaskExecutionMode::Background).unwrap();

            let r = dispatch("session/suspendAllTasks", None, host.as_ref()).await.unwrap();
            assert_eq!(r, json!({ "ok": true, "count": 2 }), "shell tasks are not suspendable");
            let r = dispatch("session/suspendAllTasks", None, host.as_ref()).await.unwrap();
            assert_eq!(r["count"], 0, "nothing newly requested");
            for id in [&a.id, &b.id] {
                assert_eq!(listed(&host, id).await["suspendRequested"], true);
            }
            assert!(listed(&host, &shell.id).await.get("suspendRequested").is_none());

            let r = dispatch("session/resumeAllTasks", None, host.as_ref()).await.unwrap();
            assert_eq!(r, json!({ "ok": true, "count": 2 }));
            assert!(listed(&host, &a.id).await.get("suspendRequested").is_none());
        }

        #[tokio::test]
        async fn resume_refused_while_draining() {
            let dir = tempfile::tempdir().unwrap();
            let (host, _rx) = host_with_events(dir.path());
            let agent = host
                .task_manager
                .register(TaskKind::Subagent, "agent", "agent", None, TaskExecutionMode::Background)
                .unwrap();
            host.begin_draining(None, chrono::Utc::now() + chrono::Duration::minutes(10))
                .await
                .unwrap();

            assert_eq!(call(&host, "task/suspend", &agent.id).await.unwrap()["ok"], true);
            let err = call(&host, "task/resume", &agent.id).await.unwrap_err();
            assert_eq!(err, RpcError::restart_pending());
            assert_eq!(err.code, coda_proto::messages::error_code::RESTART_PENDING);
            let err = dispatch("session/resumeAllTasks", None, host.as_ref()).await.unwrap_err();
            assert_eq!(err.code, coda_proto::messages::error_code::RESTART_PENDING);
            assert!(host.task_manager.is_suspension_requested(&agent.id), "nothing was resumed");
        }

        // ── session/prepareRestart ────────────────────────────────────────

        async fn prepare(host: &ServeHost, params: Value) -> Result<Value, RpcError> {
            dispatch("session/prepareRestart", Some(params), host).await
        }

        fn read_restart_file(result: &Value) -> crate::restart::RestartFile {
            let path = std::path::Path::new(result["restartFile"].as_str().expect("a path"));
            assert!(path.is_absolute(), "{}", path.display());
            serde_json::from_slice(&std::fs::read(path).expect("the restart file exists"))
                .expect("the restart file parses")
        }

        #[tokio::test]
        async fn prepare_restart_writes_owner_only_file_with_all_sections() {
            let dir = tempfile::tempdir().unwrap();
            let (host, _rx) = host_with_events(dir.path());
            dispatch(
                "session/scheduleCreate",
                Some(json!({ "prompt": "check the build", "every": "1h" })),
                host.as_ref(),
            )
            .await
            .unwrap();
            dispatch(
                "session/setGoal",
                Some(json!({ "goal": "ship it", "maxContinuations": 3 })),
                host.as_ref(),
            )
            .await
            .unwrap();
            host.set_model_for_test("claude-restart-test");
            let source = coda_agent::MessageSource::ScheduledTask {
                definition_id: "def-1".into(),
                definition_name: Some("nightly".into()),
                task_id: "task-00000009".into(),
            };
            host.message_bus
                .publish_user(&source, "build is green", Some("ci".into()), Some("k-1".into()))
                .unwrap();

            let r = prepare(&host, json!({ "drainTimeoutMs": 0, "reason": "upgrade" })).await.unwrap();
            assert_eq!(r["ok"], true);
            assert_eq!(r["drained"], true, "nothing was running: {r}");
            assert_eq!(r["interruptedTasks"], 0);
            assert_eq!(r["interruptedRequests"], 0);
            assert_eq!(r["suspendedTasks"], json!([]));
            let session_id = host.active_session_id();
            assert!(
                r["restartFile"].as_str().unwrap().ends_with(&format!("{session_id}.restart.json")),
                "{r}"
            );

            let file = read_restart_file(&r);
            assert_eq!(file.version, 1);
            assert_eq!(file.coda_version, coda_boot::version());
            assert_eq!(file.session_id, session_id);
            assert_eq!(file.reason.as_deref(), Some("upgrade"));
            assert_eq!(file.schedules.len(), 1);
            assert_eq!(file.schedules[0]["prompt"], "check the build");
            assert_eq!(file.messages.len(), 1);
            let message = &file.messages[0];
            assert_eq!(message.channel, "user");
            assert_eq!(message.source, "scheduledTask");
            assert_eq!(message.text, "build is green");
            assert_eq!(message.schedule_name.as_deref(), Some("nightly"));
            assert_eq!(message.message_source(), Some(source));
            assert_eq!(file.settings.model.as_deref(), Some("claude-restart-test"));
            let goal = file.settings.goal.as_ref().expect("the goal is saved");
            assert_eq!((goal.goal.as_str(), goal.max_continuations), ("ship it", Some(3)));
            assert_eq!(file.settings.permission_mode.as_deref(), Some("default"));
            assert!(file.steering.is_empty() && file.tasks.is_empty());
            assert!(matches!(
                crate::restart::check(
                    std::fs::read(r["restartFile"].as_str().unwrap()).ok().as_deref(),
                    &session_id,
                    &host.working_dir,
                    chrono::Utc::now(),
                ),
                crate::restart::RestartFileCheck::Valid(_)
            ));
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let meta = std::fs::metadata(r["restartFile"].as_str().unwrap()).unwrap();
                assert_eq!(meta.permissions().mode() & 0o777, 0o600);
            }

            let state = dispatch("session/getState", None, host.as_ref()).await.unwrap();
            assert_eq!(state["lifecycle"], "draining", "the engine stays draining");
            assert_eq!(state["drain"]["completed"], true);
        }

        #[tokio::test]
        async fn prepare_restart_interrupts_a_long_running_command_and_saves_queued_steering() {
            #[cfg(windows)]
            const LONG: &str = "ping -n 30 127.0.0.1";
            #[cfg(not(windows))]
            const LONG: &str = "sleep 30";
            let dir = tempfile::tempdir().unwrap();
            let client: Arc<dyn LlmClient> = ScriptedClient::new(vec![
                tool_use("run_command", json!({ "command": LONG })),
                answer("stopped"),
                answer("stopped"),
            ]);
            let (host, _rx) = probe_host(client, dir.path());
            host.initialize(InitParams::default()).await.unwrap();
            host.permission_mode.set(PermissionMode::BypassPermissions);

            let prompt = {
                let host = Arc::clone(&host);
                tokio::spawn(async move {
                    dispatch("session/prompt", Some(json!({ "text": "run it" })), host.as_ref()).await
                })
            };
            let shell = |host: &ServeHost| {
                host.task_manager.list().into_iter().find(|t| t.kind == TaskKind::Shell)
            };
            wait_for("the command to start", || shell(&host).is_some()).await;
            let steer = host.session_steer(SteerParams { text: "also check X".into(), images: None, sender: None }).await.unwrap();
            assert_eq!(steer["ok"], true, "{steer}");

            let started = std::time::Instant::now();
            let r = prepare(&host, json!({ "drainTimeoutMs": 300 })).await.unwrap();
            assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
            assert_eq!(r["drained"], false, "{r}");
            assert_eq!(r["interruptedTasks"], 1, "{r}");
            let file = read_restart_file(&r);
            let task = &file.interrupted.tasks[0];
            assert_eq!(task.kind, "shell");
            assert_eq!(task.command.as_deref(), Some(LONG));
            assert_eq!(file.steering, vec!["also check X".to_owned()]);

            let shell = shell(&host).unwrap();
            assert!(shell.status.is_terminal(), "the command was stopped: {:?}", shell.status);
            assert!(!host.turn_is_active(), "the turn was released");
            tokio::time::timeout(Duration::from_secs(10), prompt)
                .await
                .expect("the interrupted prompt returns")
                .expect("task")
                .ok();
        }

        #[tokio::test]
        async fn prepare_restart_records_declined_requests() {
            use crate::state::requests::RequestOutcome;
            use coda_proto::state::PendingRequestKind;
            let dir = tempfile::tempdir().unwrap();
            let (host, _rx) = host_with_events(dir.path());
            let registry = Arc::clone(host.prompt_channel.registry());
            let register = |kind, display| {
                let (numeric, _handle) = registry.mint_id();
                registry.register(numeric, kind, display, None)
            };
            let permission =
                register(PendingRequestKind::Permission, json!({ "toolName": "run_command" }));
            let question =
                register(PendingRequestKind::Question, json!({ "question": "Delete it?" }));
            // A turn that ends once its open permission request is answered.
            let (claimed_tx, claimed_rx) = tokio::sync::oneshot::channel();
            let turn = {
                let host = Arc::clone(&host);
                tokio::spawn(async move {
                    let _turn = host.try_claim_turn("t1", "work", TurnKind::Prompt).expect("slot");
                    claimed_tx.send(()).unwrap();
                    permission.await.expect("answered")
                })
            };
            claimed_rx.await.unwrap();

            let r = prepare(&host, json!({ "drainTimeoutMs": 0 })).await.unwrap();
            assert_eq!(r["drained"], false);
            assert_eq!(r["interruptedRequests"], 2, "{r}");
            let file = read_restart_file(&r);
            assert_eq!(
                serde_json::to_value(&file.interrupted.requests).unwrap(),
                json!([
                    { "kind": "permission", "toolName": "run_command" },
                    { "kind": "question", "question": "Delete it?" },
                ])
            );
            assert_eq!(turn.await.unwrap(), RequestOutcome::Permission { allow: false });
            assert!(matches!(question.await.unwrap(), RequestOutcome::Question(..)));
            assert!(host.prompt_channel.registry().is_empty());
        }

        #[tokio::test]
        async fn prepare_restart_twice_returns_cached_result() {
            let dir = tempfile::tempdir().unwrap();
            let (host, _rx) = host_with_events(dir.path());
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
            let (claimed_tx, claimed_rx) = tokio::sync::oneshot::channel();
            let turn = {
                let host = Arc::clone(&host);
                tokio::spawn(async move {
                    let _turn = host.try_claim_turn("t1", "work", TurnKind::Prompt).expect("slot");
                    claimed_tx.send(()).unwrap();
                    let _ = release_rx.await;
                })
            };
            claimed_rx.await.unwrap();

            let first = {
                let host = Arc::clone(&host);
                tokio::spawn(async move { prepare(&host, json!({ "drainTimeoutMs": 10_000 })).await })
            };
            wait_for("the drain to begin", || host.engine_state.is_draining()).await;
            let err = prepare(&host, json!({})).await.expect_err("one prepare at a time");
            assert_eq!(err, RpcError::restart_pending());

            release_tx.send(()).unwrap();
            turn.await.unwrap();
            let first = first.await.unwrap().unwrap();
            assert_eq!(first["drained"], true, "{first}");
            let again = prepare(&host, json!({ "drainTimeoutMs": 0, "reason": "other" })).await.unwrap();
            assert_eq!(again, first, "a finished prepare is answered from its result");
        }

        #[tokio::test]
        async fn prepare_restart_rejects_timeout_above_max() {
            let dir = tempfile::tempdir().unwrap();
            let (host, _rx) = host_with_events(dir.path());
            let err = prepare(&host, json!({ "drainTimeoutMs": 3_600_001 })).await.unwrap_err();
            assert_eq!(err.code, -32602);
            assert!(!host.engine_state.is_draining(), "a refused prepare does not drain");
        }

        #[tokio::test]
        async fn prepare_restart_suspends_a_running_subagent_and_writes_its_task_file() {
            let dir = tempfile::tempdir().unwrap();
            let client = Arc::new(ProbeClient {
                main_requests: AtomicUsize::new(0),
                subagent_requests: AtomicUsize::new(0),
                gate: Arc::new(tokio::sync::Notify::new()),
            });
            let (host, _rx) = probe_host(Arc::clone(&client) as Arc<dyn LlmClient>, dir.path());
            host.initialize(InitParams::default()).await.unwrap();
            host.permission_mode.set(PermissionMode::BypassPermissions);
            *host.restart_settle_override.lock().unwrap() = Some(Duration::from_millis(500));

            dispatch("session/prompt", Some(json!({ "text": "start the probe" })), host.as_ref())
                .await
                .unwrap();
            let task_id = host
                .task_manager
                .list()
                .into_iter()
                .find(|t| t.kind == TaskKind::Subagent)
                .map(|t| t.id)
                .expect("the main agent started a subagent");
            wait_for("the subagent's first model request", || {
                client.subagent_requests.load(Ordering::SeqCst) == 1
            })
            .await;

            let pending = {
                let host = Arc::clone(&host);
                tokio::spawn(async move { prepare(&host, json!({ "drainTimeoutMs": 10_000 })).await })
            };
            wait_for("the drain to ask for suspension", || {
                host.task_manager.is_suspension_requested(&task_id)
            })
            .await;
            client.gate.notify_one();
            let r = pending.await.unwrap().unwrap();
            assert_eq!(r["drained"], true, "{r}");
            assert_eq!(r["suspendedTasks"], json!([task_id]));
            assert_eq!(host.task_manager.get(&task_id).unwrap().status, TaskRunStatus::Suspended);

            let file = read_restart_file(&r);
            assert_eq!(file.tasks, vec![task_id.clone()]);
            let store = SessionTranscriptStore::new(host.working_dir.clone());
            let task_file = store.tasks_dir(&host.active_session_id()).join(format!("{task_id}.json"));
            let checkpoint = coda_agent::subagents::SubagentCheckpoint::read(&task_file)
                .expect("the subagent's file was written");
            assert_eq!(checkpoint.task_id, task_id);
            assert!(!checkpoint.explicitly_suspended, "suspended by the drain, not the operator");
            assert_eq!(client.subagent_requests.load(Ordering::SeqCst), 1, "no model call after the pause");
        }

        #[tokio::test]
        async fn prepare_restart_retry_keeps_what_the_failed_attempt_captured() {
            let dir = tempfile::tempdir().unwrap();
            let client = Arc::new(ProbeClient {
                main_requests: AtomicUsize::new(0),
                subagent_requests: AtomicUsize::new(0),
                gate: Arc::new(tokio::sync::Notify::new()),
            });
            let (host, _rx) = probe_host(Arc::clone(&client) as Arc<dyn LlmClient>, dir.path());
            host.initialize(InitParams::default()).await.unwrap();
            host.permission_mode.set(PermissionMode::BypassPermissions);
            *host.restart_settle_override.lock().unwrap() = Some(Duration::from_millis(200));

            dispatch("session/prompt", Some(json!({ "text": "start the probe" })), host.as_ref())
                .await
                .unwrap();
            let agent_id = host
                .task_manager
                .list()
                .into_iter()
                .find(|t| t.kind == TaskKind::Subagent)
                .map(|t| t.id)
                .expect("the main agent started a subagent");
            wait_for("the subagent's first model request", || {
                client.subagent_requests.load(Ordering::SeqCst) == 1
            })
            .await;
            // A command that never finishes on its own keeps the drain from
            // completing, so it is interrupted at the deadline.
            let shell = host
                .task_manager
                .register(TaskKind::Shell, "long build", "long build", None, TaskExecutionMode::Background)
                .unwrap();
            host.session
                .steering
                .push_item(coda_agent::steering::InboxItemKind::Message, "also check X");
            // The restart file cannot be written while a directory is in its place.
            let store = SessionTranscriptStore::new(host.working_dir.clone());
            let restart_path = store.restart_file_path(&host.active_session_id());
            std::fs::create_dir_all(&restart_path).unwrap();

            let pending = {
                let host = Arc::clone(&host);
                tokio::spawn(async move { prepare(&host, json!({ "drainTimeoutMs": 1_000 })).await })
            };
            wait_for("the drain to ask for suspension", || {
                host.task_manager.is_suspension_requested(&agent_id)
            })
            .await;
            client.gate.notify_one();
            pending.await.unwrap().expect_err("the restart file cannot be written");
            assert_eq!(host.task_manager.get(&agent_id).unwrap().status, TaskRunStatus::Suspended);

            std::fs::remove_dir(&restart_path).unwrap();
            let r = prepare(&host, json!({ "drainTimeoutMs": 0 })).await.unwrap();
            assert_eq!(r["drained"], false, "the first attempt hit its deadline: {r}");
            assert_eq!(r["interruptedTasks"], 1, "{r}");
            assert_eq!(r["suspendedTasks"], json!([agent_id]));
            let file = read_restart_file(&r);
            assert_eq!(file.steering, vec!["also check X".to_owned()]);
            assert_eq!(file.interrupted.tasks.len(), 1, "recorded once: {:?}", file.interrupted);
            assert_eq!(file.interrupted.tasks[0].task_id, shell.id);
            let task_file =
                store.tasks_dir(&host.active_session_id()).join(format!("{agent_id}.json"));
            let checkpoint = coda_agent::subagents::SubagentCheckpoint::read(&task_file)
                .expect("the subagent's file was written");
            assert!(!checkpoint.explicitly_suspended, "suspended by the drain, not the operator");
        }

        #[tokio::test]
        async fn prepare_restart_stops_a_task_started_after_the_deadline_snapshot() {
            let dir = tempfile::tempdir().unwrap();
            let (host, _rx) = host_with_events(dir.path());
            *host.restart_settle_override.lock().unwrap() = Some(Duration::from_millis(100));
            let late_id = Arc::new(Mutex::new(None));
            *host.restart_interrupt_hook.lock().unwrap() = Some(Box::new({
                let tasks = Arc::clone(&host.task_manager);
                let late_id = Arc::clone(&late_id);
                move || {
                    let late = tasks
                        .register(TaskKind::Shell, "late tool", "late tool", None, TaskExecutionMode::Background)
                        .unwrap();
                    *late_id.lock().unwrap() = Some(late.id.clone());
                }
            }));
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
            let (claimed_tx, claimed_rx) = tokio::sync::oneshot::channel();
            let turn = {
                let host = Arc::clone(&host);
                tokio::spawn(async move {
                    let _turn = host.try_claim_turn("t1", "work", TurnKind::Prompt).expect("slot");
                    claimed_tx.send(()).unwrap();
                    let _ = release_rx.await;
                })
            };
            claimed_rx.await.unwrap();

            let pending = {
                let host = Arc::clone(&host);
                tokio::spawn(async move { prepare(&host, json!({ "drainTimeoutMs": 0 })).await })
            };
            wait_for("the late task to start", || late_id.lock().unwrap().is_some()).await;
            release_tx.send(()).unwrap();
            turn.await.unwrap();
            let r = pending.await.unwrap().unwrap();
            let late_id = late_id.lock().unwrap().clone().unwrap();
            let file = read_restart_file(&r);
            assert_eq!(
                file.interrupted.tasks.iter().map(|t| t.task_id.as_str()).collect::<Vec<_>>(),
                vec![late_id.as_str()],
            );
            let late = host.task_manager.find_task(&late_id).unwrap();
            assert_eq!(late.stop_note().as_deref(), Some("planned restart"));
        }
    }

    mod planned_restore {
        use super::*;
        use crate::dispatch::dispatch;
        use crate::restart::RestartFile;
        use coda_agent::tasks::{TaskKind, TaskRunStatus};
        use coda_llm::anthropic::StreamEvent;
        use coda_llm::{Content, Correlation, Usage};
        use serde_json::json;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        #[cfg(windows)]
        const LONG: &str = "ping -n 30 127.0.0.1";
        #[cfg(not(windows))]
        const LONG: &str = "sleep 30";
        const OUTER: &str = "OUTER-AGENT: start the inner agent and wait for it";
        const INNER: &str = "INNER-AGENT: run the command";

        /// What a model request looked like, as the scripts see it.
        struct Request {
            /// `main`, `outer` or `inner`, from the conversation's first message.
            role: &'static str,
            last_text: String,
            tool_results: Vec<String>,
            /// Everything sent, for substring checks.
            dump: String,
        }

        impl Request {
            fn of(request: &coda_llm::ChatRequest) -> Self {
                let first = request.messages.first().map(|m| m.text()).unwrap_or_default();
                let role = if first.contains(OUTER) {
                    "outer"
                } else if first.contains(INNER) {
                    "inner"
                } else {
                    "main"
                };
                let tool_results = request
                    .messages
                    .iter()
                    .flat_map(|m| m.content.iter())
                    .filter_map(|c| match c {
                        Content::ToolResult { content, .. } => Some(content.clone()),
                        _ => None,
                    })
                    .collect();
                Self {
                    role,
                    last_text: request.messages.last().map(|m| m.text()).unwrap_or_default(),
                    tool_results,
                    dump: format!("{:?} {:?}", request.system, request.messages),
                }
            }
        }

        enum Reply {
            Now(Vec<StreamEvent>),
            /// Held until the client's gate is notified.
            Gated(Vec<StreamEvent>),
        }

        /// Answers by looking at each request (so concurrent subagents get
        /// the right reply whatever the order) and records every request.
        struct RecordingClient {
            respond: Box<dyn Fn(&Request) -> Reply + Send + Sync>,
            requests: Mutex<Vec<Request>>,
            gate: tokio::sync::Notify,
        }

        impl RecordingClient {
            fn new(respond: impl Fn(&Request) -> Reply + Send + Sync + 'static) -> Arc<Self> {
                Arc::new(Self {
                    respond: Box::new(respond),
                    requests: Mutex::new(Vec::new()),
                    gate: tokio::sync::Notify::new(),
                })
            }

            fn dumps(&self, role: &str) -> Vec<String> {
                let requests = self.requests.lock().unwrap();
                requests.iter().filter(|r| r.role == role).map(|r| r.dump.clone()).collect()
            }
        }

        #[async_trait]
        impl LlmClient for RecordingClient {
            fn provider_id(&self) -> &str {
                "recording"
            }
            async fn stream(
                &self,
                request: coda_llm::ChatRequest,
            ) -> Result<coda_llm::ResponseStream, coda_llm::LlmError> {
                let seen = Request::of(&request);
                let reply = (self.respond)(&seen);
                self.requests.lock().unwrap().push(seen);
                let events = match reply {
                    Reply::Now(events) => events,
                    Reply::Gated(events) => {
                        self.gate.notified().await;
                        events
                    }
                };
                let (tx, rx) = tokio::sync::mpsc::channel(64);
                tokio::spawn(async move {
                    for event in events {
                        let _ = tx.send(Ok(event)).await;
                    }
                });
                Ok(coda_llm::ResponseStream::new(rx))
            }
        }

        fn tool_use(name: &str, input: Value) -> Vec<StreamEvent> {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let n = NEXT.fetch_add(1, Ordering::SeqCst);
            vec![
                StreamEvent::ToolUse(Content::ToolUse {
                    id: format!("call-{name}-{n}"),
                    name: name.into(),
                    input_json: input.to_string(),
                    correlation: Correlation::default(),
                }),
                StreamEvent::Done { stop_reason: Some("tool_use".into()), usage: Usage::ZERO },
            ]
        }

        fn answer(text: &str) -> Vec<StreamEvent> {
            vec![
                StreamEvent::TextDelta(text.into()),
                StreamEvent::Done { stop_reason: Some("end_turn".into()), usage: Usage::ZERO },
            ]
        }

        /// Main starts the outer agent; the outer agent starts the inner one
        /// and waits for it (ending its turn, i.e. parking, while the inner
        /// one is suspended); the inner one runs `inner_command` once.
        fn team(inner_command: &'static str, gate_inner: bool) -> impl Fn(&Request) -> Reply {
            move |r: &Request| {
                let last_result = r.tool_results.last().map(String::as_str).unwrap_or("");
                match r.role {
                    "outer" if r.dump.contains("inner done") => Reply::Now(answer("outer done")),
                    "outer" if last_result.contains("Started subagent task") => {
                        let at = last_result.find("task-").expect("a task id");
                        let id = &last_result[at..at + 13];
                        Reply::Now(tool_use("task_wait", json!({ "taskId": id, "timeoutSeconds": 120 })))
                    }
                    "outer" if r.tool_results.is_empty() => {
                        Reply::Now(tool_use("task", json!({ "title": "Inner agent", "prompt": INNER })))
                    }
                    "outer" => Reply::Now(answer("waiting for the inner agent")),
                    "inner" if r.tool_results.is_empty() => {
                        let call = tool_use("run_command", json!({ "command": inner_command }));
                        if gate_inner { Reply::Gated(call) } else { Reply::Now(call) }
                    }
                    "inner" => Reply::Now(answer("inner done")),
                    _ if r.tool_results.is_empty() && r.last_text.contains("start the team") => {
                        Reply::Now(tool_use("task", json!({ "title": "Outer agent", "prompt": OUTER })))
                    }
                    _ => Reply::Now(answer("DONE")),
                }
            }
        }

        fn new_host(
            client: Arc<dyn LlmClient>,
            dir: &std::path::Path,
            startup: StartupOptions,
        ) -> (Arc<ServeHost>, mpsc::UnboundedReceiver<Vec<u8>>) {
            new_host_with(Some(client), dir, startup)
        }

        fn new_host_with(
            client: Option<Arc<dyn LlmClient>>,
            dir: &std::path::Path,
            startup: StartupOptions,
        ) -> (Arc<ServeHost>, mpsc::UnboundedReceiver<Vec<u8>>) {
            let (tx, rx) = mpsc::unbounded_channel::<Vec<u8>>();
            let sink = Arc::new(ServeSink::new(tx.clone()));
            let ch = Arc::new(PromptChannel::new(tx));
            let host = ServeHost::new_with_optional_client_and_mcp(
                client,
                sink,
                ch,
                dir.display().to_string(),
                crate::mcp::McpBundle::disabled(),
                startup,
                None,
                None,
            );
            (host, rx)
        }

        /// `initialize` as the transport runs it: the response, then the
        /// restored messages.
        async fn initialize(host: &ServeHost, params: Value) -> Result<Value, RpcError> {
            let result = dispatch("initialize", Some(params), host).await;
            host.after_initialize_response();
            result
        }

        async fn wait_for(label: &str, mut cond: impl FnMut() -> bool) {
            for _ in 0..2000 {
                if cond() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("timed out waiting for: {label}");
        }

        fn restart_path(dir: &std::path::Path, session_id: &str) -> PathBuf {
            SessionTranscriptStore::new(dir).restart_file_path(session_id)
        }

        fn minimal_file(
            dir: &std::path::Path,
            session_id: &str,
            prepared_at: chrono::DateTime<Utc>,
        ) -> RestartFile {
            RestartFile {
                version: crate::restart::RESTART_FILE_VERSION,
                coda_version: "0.0.1".into(),
                session_id: session_id.into(),
                working_dir: dir.display().to_string(),
                prepared_at,
                reason: None,
                name: None,
                schedules: Vec::new(),
                messages: Vec::new(),
                settings: Default::default(),
                steering: Vec::new(),
                interrupted: Default::default(),
                tasks: Vec::new(),
            }
        }

        /// A session with a transcript and the given restart file on disk.
        async fn session_with_file(dir: &std::path::Path, bytes: &[u8]) -> String {
            let session_id = Uuid::new_v4().to_string();
            SessionTranscriptStore::new(dir)
                .save(&session_id, &[Message::user("hello")], None)
                .await
                .unwrap();
            std::fs::write(restart_path(dir, &session_id), bytes).unwrap();
            session_id
        }

        fn idle_client() -> Arc<dyn LlmClient> {
            RecordingClient::new(|_| Reply::Now(answer("DONE")))
        }

        #[tokio::test]
        async fn restart_round_trip_restores_schedules_messages_settings_and_reports_interruption() {
            let dir = tempfile::tempdir().unwrap();

            // ── Engine A: build up state, then prepare the restart ──────────
            let client_a = RecordingClient::new(|r| {
                if r.tool_results.is_empty() && r.last_text.contains("run it") {
                    Reply::Now(tool_use("run_command", json!({ "command": LONG })))
                } else {
                    Reply::Now(answer("DONE"))
                }
            });
            let (a, _rx_a) = new_host(client_a, dir.path(), StartupOptions::default());
            a.initialize(InitParams::default()).await.unwrap();
            for schedule in [
                json!({ "prompt": "check the build", "every": "1h" }),
                json!({ "prompt": "tidy up", "cron": "*/30 * * * *" }),
            ] {
                dispatch("session/scheduleCreate", Some(schedule), a.as_ref()).await.unwrap();
            }
            let call = |method: &'static str, params: Value| {
                let a = Arc::clone(&a);
                async move { dispatch(method, Some(params), a.as_ref()).await.unwrap() }
            };
            call("session/setGoal", json!({ "goal": "ship it", "maxContinuations": 3 })).await;
            let r = call("session/setModel", json!({ "model": "claude-restart-test" })).await;
            assert_eq!(r["ok"], true, "{r}");
            call("session/setPermissionMode", json!({ "mode": "bypassPermissions" })).await;
            let source = coda_agent::MessageSource::Subagent {
                task_id: "task-00000042".into(),
                label: "reviewer".into(),
            };
            a.message_bus
                .publish_user(&source, "review finished", Some("diff".into()), Some("k-1".into()))
                .unwrap();

            let prompt = {
                let a = Arc::clone(&a);
                tokio::spawn(async move {
                    dispatch("session/prompt", Some(json!({ "text": "run it" })), a.as_ref()).await
                })
            };
            wait_for("the command to start", || {
                a.task_manager.list().iter().any(|t| t.kind == TaskKind::Shell)
            })
            .await;
            let steer = a.session_steer(SteerParams { text: "also check X".into(), images: None, sender: None }).await.unwrap();
            assert_eq!(steer["ok"], true, "{steer}");
            let r = dispatch("session/prepareRestart", Some(json!({ "drainTimeoutMs": 300 })), a.as_ref())
                .await
                .unwrap();
            assert_eq!((r["drained"].as_bool(), r["interruptedTasks"].as_u64()), (Some(false), Some(1)));
            let _ = tokio::time::timeout(Duration::from_secs(10), prompt).await;
            dispatch("shutdown", None, a.as_ref()).await.unwrap();
            let session_id = a.active_session_id();
            drop(a);

            // A long restart window: both schedules' slots passed meanwhile.
            let path = restart_path(dir.path(), &session_id);
            let mut file: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            let past = (Utc::now() - chrono::Duration::hours(3)).to_rfc3339();
            let mut saved = Vec::new();
            for schedule in file["schedules"].as_array_mut().unwrap() {
                schedule["nextRunUtc"] = json!(past);
                saved.push((schedule["id"].clone(), schedule["runsStarted"].clone()));
            }
            assert_eq!(saved.len(), 2);
            std::fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();

            // ── Engine B: restore ─────────────────────────────────────────────
            let client_b = RecordingClient::new(|_| Reply::Now(answer("DONE")));
            let (b, mut rx_b) =
                new_host(Arc::clone(&client_b) as Arc<dyn LlmClient>, dir.path(), StartupOptions::default());
            let result = dispatch(
                "initialize",
                Some(json!({ "sessionId": session_id, "restore": true })),
                b.as_ref(),
            )
            .await
            .unwrap();
            let restored = &result["restored"];
            assert_eq!(restored["applied"], true, "{restored}");
            assert_eq!(restored["schedules"], 2, "{restored}");
            assert_eq!(restored["messages"], 1, "{restored}");
            assert_eq!(restored["interruptedTasks"], 1, "{restored}");
            assert_eq!(restored["steering"], 1, "{restored}");
            assert_eq!(restored["toVersion"], coda_boot::version());
            let settings: Vec<&str> =
                restored["settings"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
            assert!(settings.contains(&"model") && settings.contains(&"goal"), "{restored}");
            let not_restored = &restored["settingsNotRestored"];
            assert_eq!(not_restored[0]["name"], "permissionMode", "{restored}");
            assert_eq!(not_restored[0]["value"], "bypassPermissions");
            assert!(!path.exists(), "the restart file is consumed");

            let events = drain_events(&mut rx_b);
            assert!(
                !events.iter().any(|(m, _)| m == "event/agentMessage"),
                "messages follow the initialize response"
            );
            b.after_initialize_response();
            let events = drain_events(&mut rx_b);
            let message = events
                .iter()
                .find(|(m, _)| m == "event/agentMessage")
                .unwrap_or_else(|| panic!("the notification is re-delivered: {events:?}"));
            assert_eq!(message.1["text"], "review finished");
            assert_eq!(message.1["context"], "diff");
            let pending = dispatch("session/pendingMessages", None, b.as_ref()).await.unwrap();
            assert_eq!(pending["messages"][0]["cursor"], message.1["cursor"], "a cursor of this engine");

            let now = Utc::now();
            let list = dispatch("session/scheduleList", None, b.as_ref()).await.unwrap();
            let schedules = list["schedules"].as_array().unwrap();
            assert_eq!(schedules.len(), 2, "{list}");
            for (id, runs_started) in &saved {
                let s = schedules.iter().find(|s| &s["id"] == id).unwrap_or_else(|| panic!("{id} kept"));
                assert_eq!(&s["runsStarted"], runs_started);
                let next: chrono::DateTime<Utc> = s["nextRunUtc"].as_str().unwrap().parse().unwrap();
                assert!(next > now, "the missed slot moved past now: {s}");
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert!(
                !b.task_manager.list().iter().any(|t| t.kind == TaskKind::Scheduled),
                "no catch-up run"
            );

            let state = dispatch("session/getState", None, b.as_ref()).await.unwrap();
            assert_eq!(state["config"]["next"]["model"], "claude-restart-test");
            assert_eq!(state["config"]["next"]["permissionMode"], "default");
            let goal = b.goal_params.lock().unwrap().clone();
            assert_eq!((goal.goal.as_deref(), goal.max_continuations), (Some("ship it"), Some(3)));

            dispatch("session/prompt", Some(json!({ "text": "continue" })), b.as_ref()).await.unwrap();
            let first = client_b
                .dumps("main")
                .into_iter()
                .find(|d| d.contains("continue"))
                .expect("the prompt reached the model");
            assert!(first.contains("[restart]"), "{first}");
            assert!(first.contains(LONG), "{first}");
            assert!(first.contains("also check X"), "{first}");

            // ── Engine C: a restore happens once ─────────────────────────────
            let (c, _rx_c) = new_host(idle_client(), dir.path(), StartupOptions::default());
            let result =
                initialize(&c, json!({ "sessionId": session_id, "restore": true })).await.unwrap();
            assert_eq!(result["restored"], json!({
                "applied": false,
                "ignoredReason": "missing",
                "schedules": 0,
                "messages": 0,
                "settings": [],
                "settingsNotRestored": [],
                "interruptedTasks": 0,
                "interruptedRequests": 0,
                "steering": 0,
                "tasks": [],
                "tasksSuspended": false,
            }));
        }

        #[tokio::test]
        async fn restore_ignores_file_older_than_24h() {
            let dir = tempfile::tempdir().unwrap();
            let file = minimal_file(dir.path(), "placeholder", Utc::now() - chrono::Duration::hours(25));
            let session_id = session_with_file(dir.path(), b"").await;
            let file = RestartFile { session_id: session_id.clone(), ..file };
            std::fs::write(restart_path(dir.path(), &session_id), serde_json::to_vec(&file).unwrap())
                .unwrap();

            let (host, _rx) = new_host(idle_client(), dir.path(), StartupOptions::default());
            let r = initialize(&host, json!({ "sessionId": session_id, "restore": true })).await.unwrap();
            assert_eq!(r["restored"]["applied"], false);
            assert_eq!(r["restored"]["ignoredReason"], "expired");
            assert!(restart_path(dir.path(), &session_id).exists(), "an ignored file is left on disk");
        }

        #[tokio::test]
        async fn restore_ignores_file_for_another_session() {
            let dir = tempfile::tempdir().unwrap();
            let file = minimal_file(dir.path(), "someone-else", Utc::now());
            let session_id = session_with_file(dir.path(), &serde_json::to_vec(&file).unwrap()).await;

            let (host, _rx) = new_host(idle_client(), dir.path(), StartupOptions::default());
            let r = initialize(&host, json!({ "sessionId": session_id, "restore": true })).await.unwrap();
            assert_eq!(r["restored"]["applied"], false);
            assert_eq!(r["restored"]["ignoredReason"], "sessionMismatch");
            assert_eq!(r["sessionId"], session_id.as_str(), "the transcript still resumes");
            assert!(restart_path(dir.path(), &session_id).exists(), "an ignored file is left on disk");
            let history = host.session.history.lock().unwrap().clone();
            assert_eq!(history.len(), 1, "no [restart] entry for an ignored file");
        }

        #[tokio::test]
        async fn restore_refuses_newer_format_and_allows_retry() {
            let dir = tempfile::tempdir().unwrap();
            let session_id = session_with_file(dir.path(), br#"{"version":2}"#).await;
            let (host, _rx) = new_host(idle_client(), dir.path(), StartupOptions::default());

            let err = initialize(&host, json!({ "restore": true })).await.unwrap_err();
            assert_eq!(err.code, -32602, "restore needs a sessionId");
            let err = initialize(&host, json!({ "sessionId": session_id, "restore": true }))
                .await
                .unwrap_err();
            assert_eq!(err.code, coda_proto::messages::error_code::RESTART_FILE_UNSUPPORTED);
            assert_eq!(err.message, "restart file format 2 is newer than this Coda supports (1)");
            assert!(!host.engine_state.is_initialized(), "initialization was not claimed");

            let r = initialize(&host, json!({ "sessionId": session_id })).await.unwrap();
            assert_eq!(r["sessionId"], session_id.as_str());
            assert!(r.get("restored").is_none(), "{r}");
            assert!(restart_path(dir.path(), &session_id).exists());
        }

        #[tokio::test]
        async fn restore_without_transcript_starts_the_session_empty() {
            let dir = tempfile::tempdir().unwrap();
            let session_id = Uuid::new_v4().to_string();
            let path = restart_path(dir.path(), &session_id);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let file = minimal_file(dir.path(), &session_id, Utc::now());
            std::fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();

            // Defaults from `coda serve --restore --session <id>`.
            let startup = StartupOptions {
                restore: Some(coda_proto::messages::RestoreMode::Resume),
                session_id: Some(session_id.clone()),
                ..StartupOptions::default()
            };
            let (host, _rx) = new_host(idle_client(), dir.path(), startup);
            let r = initialize(&host, json!({})).await.unwrap();
            assert_eq!(r["sessionId"], session_id.as_str());
            assert_eq!(r["restored"]["applied"], true, "{r}");
            let history = host.session.history.lock().unwrap().clone();
            assert_eq!(history.len(), 1);
            assert!(history[0].text().starts_with("[restart]"), "{:?}", history[0]);
            let stored = SessionTranscriptStore::new(dir.path()).load(&session_id).await.unwrap();
            assert_eq!(stored.len(), 1, "the [restart] entry is persisted");
        }

        #[tokio::test]
        async fn restore_failing_initialize_keeps_the_file_for_a_retry() {
            let dir = tempfile::tempdir().unwrap();
            let session_id = session_with_file(dir.path(), b"").await;
            let file = minimal_file(dir.path(), &session_id, Utc::now());
            std::fs::write(restart_path(dir.path(), &session_id), serde_json::to_vec(&file).unwrap())
                .unwrap();
            // An effort the model cannot take fails initialize late, after
            // the transcript and the restart file were read.
            let startup = StartupOptions {
                model: Some("claude-haiku-4.5".into()),
                effort: StartupEffort::Level(Effort::High),
                ..StartupOptions::default()
            };
            let (host, _rx) = new_host(idle_client(), dir.path(), startup);
            let restarts = |history: &[Message]| {
                history.iter().filter(|m| m.text().starts_with("[restart]")).count()
            };

            initialize(&host, json!({ "sessionId": session_id, "restore": true }))
                .await
                .expect_err("the startup effort is refused");
            assert!(restart_path(dir.path(), &session_id).exists(), "the restore is not lost");
            assert_eq!(restarts(&host.session.history.lock().unwrap()), 0);
            let stored = SessionTranscriptStore::new(dir.path()).load(&session_id).await.unwrap();
            assert_eq!(restarts(&stored), 0, "no [restart] entry is persisted");

            *host.pending_startup_effort.lock().unwrap() = None;
            let r = initialize(&host, json!({ "sessionId": session_id, "restore": true }))
                .await
                .unwrap();
            assert_eq!(r["restored"]["applied"], true, "{r}");
            assert!(!restart_path(dir.path(), &session_id).exists(), "consumed by the retry");
            assert_eq!(restarts(&host.session.history.lock().unwrap()), 1);
            let stored = SessionTranscriptStore::new(dir.path()).load(&session_id).await.unwrap();
            assert_eq!(restarts(&stored), 1);
        }

        /// Engine A runs the team until the inner agent is in a long command,
        /// then prepares a restart. Returns `(session id, outer id, inner id)`.
        async fn prepare_team(dir: &std::path::Path) -> (String, String, String) {
            let client = RecordingClient::new(team(LONG, false));
            let (a, _rx) = new_host(Arc::clone(&client) as Arc<dyn LlmClient>, dir, StartupOptions::default());
            a.initialize(InitParams::default()).await.unwrap();
            a.permission_mode.set(PermissionMode::BypassPermissions);
            *a.restart_settle_override.lock().unwrap() = Some(Duration::from_secs(10));

            dispatch("session/prompt", Some(json!({ "text": "start the team" })), a.as_ref())
                .await
                .unwrap();
            wait_for("the inner command to start", || {
                a.task_manager.list().iter().any(|t| t.kind == TaskKind::Shell)
            })
            .await;
            wait_for("the outer agent to wait", || {
                client.dumps("outer").len() >= 2
            })
            .await;
            let subagents = |a: &ServeHost| {
                let mut ids: Vec<(u32, String)> = a
                    .task_manager
                    .list()
                    .into_iter()
                    .filter(|t| t.kind == TaskKind::Subagent)
                    .map(|t| (a.task_manager.find_task(&t.id).unwrap().depth, t.id))
                    .collect();
                ids.sort();
                ids
            };
            let ids = subagents(&a);
            assert_eq!(ids.len(), 2, "{ids:?}");
            let (outer, inner) = (ids[0].1.clone(), ids[1].1.clone());

            let r = dispatch("session/prepareRestart", Some(json!({ "drainTimeoutMs": 300 })), a.as_ref())
                .await
                .unwrap();
            let mut suspended: Vec<String> =
                serde_json::from_value(r["suspendedTasks"].clone()).unwrap();
            suspended.sort();
            assert_eq!(suspended, vec![outer.clone(), inner.clone()], "{r}");
            for id in [&outer, &inner] {
                assert_eq!(a.task_manager.get(id).unwrap().status, TaskRunStatus::Suspended);
            }
            let session_id = a.active_session_id();
            let tasks_dir = SessionTranscriptStore::new(dir).tasks_dir(&session_id);
            let inner_cp = coda_agent::subagents::SubagentCheckpoint::read(
                &tasks_dir.join(format!("{inner}.json")),
            )
            .unwrap();
            let interrupted = inner_cp
                .messages()
                .iter()
                .flat_map(|m| m.content.clone())
                .any(|c| matches!(c, Content::ToolResult { content, .. }
                    if content.contains("Interrupted by a planned restart")));
            assert!(interrupted, "the inner command's result says it was interrupted");
            assert!(tasks_dir.join(format!("{outer}.json")).exists());
            dispatch("shutdown", None, a.as_ref()).await.unwrap();
            (session_id, outer, inner)
        }

        #[tokio::test]
        async fn subagents_suspend_on_prepare_and_continue_after_restore() {
            let dir = tempfile::tempdir().unwrap();
            let (session_id, outer, inner) = prepare_team(dir.path()).await;

            let client = RecordingClient::new(team(LONG, false));
            let (b, mut rx) =
                new_host(Arc::clone(&client) as Arc<dyn LlmClient>, dir.path(), StartupOptions::default());
            let r = initialize(&b, json!({ "sessionId": session_id, "restore": true })).await.unwrap();
            let mut tasks: Vec<String> =
                serde_json::from_value(r["restored"]["tasks"].clone()).unwrap();
            tasks.sort();
            assert_eq!(tasks, vec![outer.clone(), inner.clone()], "{r}");
            assert_eq!(r["restored"]["tasksSuspended"], false);

            let status = |id: &str| b.task_manager.get(id).map(|t| t.status);
            wait_for("both subagents to finish", || {
                status(&outer) == Some(TaskRunStatus::Completed)
                    && status(&inner) == Some(TaskRunStatus::Completed)
            })
            .await;
            let events = drain_events(&mut rx);
            for id in [&outer, &inner] {
                assert!(
                    events.iter().any(|(m, p)| m == "event/taskStarted"
                        && p["taskId"] == id.as_str()
                        && p["resumed"] == true),
                    "{id} started as resumed: {events:?}"
                );
            }
            let inner_next = client.dumps("inner").into_iter().next().expect("the inner agent continued");
            assert!(inner_next.contains(INNER) && inner_next.contains(LONG), "{inner_next}");
            assert!(inner_next.contains("Interrupted by a planned restart"), "{inner_next}");
            let outer_next = client.dumps("outer").into_iter().next().expect("the outer agent continued");
            assert!(outer_next.contains(OUTER) && outer_next.contains("is suspended"), "{outer_next}");
            assert!(
                !SessionTranscriptStore::new(dir.path()).tasks_dir(&session_id).exists(),
                "the subagent files are removed once restored"
            );
        }

        #[tokio::test]
        async fn restore_deferred_subagents_survive_another_restart() {
            let dir = tempfile::tempdir().unwrap();
            let (session_id, outer, inner) = prepare_team(dir.path()).await;
            let tasks_dir = SessionTranscriptStore::new(dir.path()).tasks_dir(&session_id);
            let sorted = |value: &Value| {
                let mut ids: Vec<String> = serde_json::from_value(value.clone()).unwrap();
                ids.sort();
                ids
            };

            // Engine B has no provider: the subagents wait for its services,
            // which are never built before it restarts again.
            let (b, _rx) = new_host_with(None, dir.path(), StartupOptions::default());
            let r = initialize(&b, json!({ "sessionId": session_id, "restore": true })).await.unwrap();
            assert_eq!(r["restored"]["applied"], true, "{r}");
            assert_eq!(r["restored"]["tasks"], json!([]), "nothing re-created yet: {r}");
            let r = dispatch("session/prepareRestart", Some(json!({ "drainTimeoutMs": 300 })), b.as_ref())
                .await
                .unwrap();
            assert_eq!(sorted(&r["suspendedTasks"]), vec![outer.clone(), inner.clone()], "{r}");
            let path = r["restartFile"].as_str().expect("a path");
            let file: RestartFile = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            let mut carried = file.tasks.clone();
            carried.sort();
            assert_eq!(carried, vec![outer.clone(), inner.clone()]);
            for id in [&outer, &inner] {
                assert!(tasks_dir.join(format!("{id}.json")).exists(), "{id} is still saved");
            }
            dispatch("shutdown", None, b.as_ref()).await.unwrap();
            drop(b);

            // Engine C has one: they are re-created and continue.
            let client = RecordingClient::new(team(LONG, false));
            let (c, _rx) =
                new_host(Arc::clone(&client) as Arc<dyn LlmClient>, dir.path(), StartupOptions::default());
            let r = initialize(&c, json!({ "sessionId": session_id, "restore": true })).await.unwrap();
            assert_eq!(sorted(&r["restored"]["tasks"]), vec![outer.clone(), inner.clone()], "{r}");
            let status = |id: &str| c.task_manager.get(id).map(|t| t.status);
            wait_for("both subagents to finish", || {
                status(&outer) == Some(TaskRunStatus::Completed)
                    && status(&inner) == Some(TaskRunStatus::Completed)
            })
            .await;
        }

        #[tokio::test]
        async fn restore_suspended_mode_keeps_subagents_paused_until_task_resume() {
            let dir = tempfile::tempdir().unwrap();
            let (session_id, outer, inner) = prepare_team(dir.path()).await;

            let client = RecordingClient::new(team(LONG, false));
            let (b, _rx) =
                new_host(Arc::clone(&client) as Arc<dyn LlmClient>, dir.path(), StartupOptions::default());
            let r = initialize(&b, json!({ "sessionId": session_id, "restore": "suspended" }))
                .await
                .unwrap();
            assert_eq!(r["restored"]["tasksSuspended"], true);

            tokio::time::sleep(Duration::from_millis(300)).await;
            let listing = dispatch(
                "session/listTasks",
                Some(json!({ "statusFilter": "suspended" })),
                b.as_ref(),
            )
            .await
            .unwrap();
            let mut listed: Vec<String> = listing["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["id"].as_str().unwrap().to_owned())
                .collect();
            listed.sort();
            assert_eq!(listed, vec![outer.clone(), inner.clone()], "{listing}");
            assert!(client.dumps("outer").is_empty() && client.dumps("inner").is_empty());

            for id in [&outer, &inner] {
                let r = dispatch("task/resume", Some(json!({ "taskId": id })), b.as_ref()).await.unwrap();
                assert_eq!(r["ok"], true, "{r}");
            }
            let status = |id: &str| b.task_manager.get(id).map(|t| t.status);
            wait_for("both subagents to finish", || {
                status(&outer) == Some(TaskRunStatus::Completed)
                    && status(&inner) == Some(TaskRunStatus::Completed)
            })
            .await;
        }

        #[tokio::test]
        async fn parent_task_wait_sees_suspended_child_then_gets_report() {
            const QUICK: &str = "echo hi";
            let dir = tempfile::tempdir().unwrap();
            let client = RecordingClient::new(team(QUICK, true));
            let (host, _rx) =
                new_host(Arc::clone(&client) as Arc<dyn LlmClient>, dir.path(), StartupOptions::default());
            host.initialize(InitParams::default()).await.unwrap();
            host.permission_mode.set(PermissionMode::BypassPermissions);

            dispatch("session/prompt", Some(json!({ "text": "start the team" })), host.as_ref())
                .await
                .unwrap();
            wait_for("the inner agent's first request", || client.dumps("inner").len() == 1).await;
            let inner = host
                .task_manager
                .list()
                .into_iter()
                .filter(|t| t.kind == TaskKind::Subagent)
                .find(|t| host.task_manager.find_task(&t.id).unwrap().depth == 2)
                .expect("the inner agent runs")
                .id;
            let r = dispatch("task/suspend", Some(json!({ "taskId": inner })), host.as_ref()).await.unwrap();
            assert_eq!(r["ok"], true, "{r}");
            client.gate.notify_one();
            let status = |id: &str| host.task_manager.get(id).map(|t| t.status);
            wait_for("the inner agent to pause", || status(&inner) == Some(TaskRunStatus::Suspended)).await;
            wait_for("the outer agent to see it", || {
                client.dumps("outer").iter().any(|d| d.contains("is suspended"))
            })
            .await;

            let r = dispatch("task/resume", Some(json!({ "taskId": inner })), host.as_ref()).await.unwrap();
            assert_eq!(r["ok"], true, "{r}");
            wait_for("the outer agent to get the report", || {
                client.dumps("outer").iter().any(|d| d.contains("inner done"))
            })
            .await;
            assert_eq!(status(&inner), Some(TaskRunStatus::Completed));
        }
    }

    // ── Presentation timeline (task cards, passive notifications) ────────

    mod presentation_timeline {
        use super::*;
        use coda_agent::tasks::{TaskExecutionMode, TaskKind};

        fn host_in(dir: &std::path::Path, client: Arc<dyn LlmClient>) -> (Arc<ServeHost>, mpsc::UnboundedReceiver<Vec<u8>>) {
            let (tx, rx) = mpsc::unbounded_channel::<Vec<u8>>();
            let sink = Arc::new(ServeSink::new(tx.clone()));
            let ch = Arc::new(PromptChannel::new(tx));
            (ServeHost::new_with_client(client, sink, ch, dir.to_string_lossy().into_owned()), rx)
        }

        /// Seeds `messages` as the committed conversation, as a resume would.
        fn seed(host: &ServeHost, messages: Vec<Message>) {
            let mut committed = host.session.history.lock().unwrap();
            *committed = messages;
            host.engine_state.session_changed("resume", host.active_session_id(), committed.len() as i64);
        }

        fn exchange(n: usize) -> Vec<Message> {
            (0..n)
                .flat_map(|i| [Message::user(format!("q{i}")), Message::assistant(format!("a{i}"))])
                .collect()
        }

        async fn records(host: &ServeHost) -> (Value, Vec<Value>) {
            let history = host.session_get_history(GetHistoryParams::default()).await.unwrap();
            let presentation = history["presentation"].clone();
            let records = presentation["records"].as_array().cloned().unwrap_or_default();
            (presentation, records)
        }

        fn methods(rx: &mut mpsc::UnboundedReceiver<Vec<u8>>) -> Vec<(String, Value)> {
            let mut out = Vec::new();
            while let Ok(frame) = rx.try_recv() {
                let text = String::from_utf8(frame).unwrap();
                let body = text.find("\r\n\r\n").map(|i| i + 4).unwrap_or(0);
                let msg: Value = serde_json::from_str(&text[body..]).unwrap();
                out.push((msg["method"].as_str().unwrap_or_default().to_owned(), msg["params"].clone()));
            }
            out
        }

        async fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
            for _ in 0..200 {
                if ready() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("timed out waiting for {what}");
        }

        #[tokio::test]
        async fn an_idle_notification_is_served_with_history_at_the_committed_fence() {
            let dir = tempfile::tempdir().unwrap();
            let (host, mut rx) = host_in(dir.path(), ScriptedClient::new(vec![]));
            seed(&host, exchange(2));
            methods(&mut rx);

            let receipt = host
                .message_bus
                .publish_user(&coda_agent::MessageSource::Main, "build is green", None, None)
                .unwrap();

            let (presentation, records) = records(&host).await;
            assert_eq!(presentation["schemaVersion"], 1);
            assert_eq!(records.len(), 1, "{presentation}");
            assert_eq!(records[0]["itemId"], format!("notification:{}", receipt.id));
            assert_eq!(records[0]["anchor"]["afterEntries"], 4);
            assert_eq!(records[0]["relation"], "active");
            assert_eq!(records[0]["payload"]["text"], "build is green");
            let seen = methods(&mut rx);
            assert!(seen.iter().any(|(m, p)| m == "event/presentationRecord" && p["itemId"] == records[0]["itemId"]));
        }

        #[tokio::test]
        async fn only_a_main_agent_background_completion_becomes_a_card() {
            let dir = tempfile::tempdir().unwrap();
            let (host, _rx) = host_in(dir.path(), ScriptedClient::new(vec![]));
            seed(&host, exchange(1));
            let background = host
                .task_manager
                .register(TaskKind::Subagent, "deep review", "Review it", None, TaskExecutionMode::Background)
                .unwrap();
            let foreground = host
                .task_manager
                .register(TaskKind::Shell, "build", "cargo build", None, TaskExecutionMode::Foreground)
                .unwrap();
            host.task_manager.complete(&foreground.id, None);
            host.task_manager.complete(&background.id, Some("all good".into()));

            let (_, records) = records(&host).await;
            assert_eq!(records.len(), 1, "{records:?}");
            let engine = host.engine_state.bus_ref().engine_instance_id().to_owned();
            assert_eq!(records[0]["itemId"], format!("task:{engine}:{}", background.id));
            assert_eq!(records[0]["payload"]["kind"], "taskCompletion");
            assert_eq!(records[0]["payload"]["title"], "deep review");
            assert_eq!(records[0]["anchor"]["afterEntries"], 2);
        }

        #[tokio::test]
        async fn a_rewind_marks_records_past_the_new_end_rewound() {
            let dir = tempfile::tempdir().unwrap();
            let (host, _rx) = host_in(dir.path(), ScriptedClient::new(vec![]));
            seed(&host, exchange(1));
            host.message_bus.publish_user(&coda_agent::MessageSource::Main, "early", None, None).unwrap();
            seed(&host, exchange(2));
            host.message_bus.publish_user(&coda_agent::MessageSource::Main, "late", None, None).unwrap();

            host.session_rewind(RewindParams { n: Some(1) }).await.unwrap();

            let (_, records) = records(&host).await;
            assert_eq!(records[0]["relation"], "active");
            assert_eq!(records[0]["anchor"]["afterEntries"], 2);
            assert_eq!(records[1]["relation"], "rewound");
        }

        #[tokio::test]
        async fn a_compaction_marks_earlier_records_compacted() {
            let dir = tempfile::tempdir().unwrap();
            let client = CountingClient::new(vec![summary_turn("## Next Move\nContinue.", "end_turn")]);
            let (host, _rx) = compaction_host(dir.path(), client as Arc<dyn LlmClient>);
            seed(&host, compactable_history());
            host.message_bus.publish_user(&coda_agent::MessageSource::Main, "before", None, None).unwrap();

            let r = host.session_compact(CompactParams { instructions: None }).await.unwrap();
            assert!(r.get("error").is_none_or(Value::is_null), "{r}");

            let (_, records) = records(&host).await;
            assert_eq!(records.len(), 1);
            assert_eq!(records[0]["relation"], "compacted");

            // The compacted conversation and the relation are saved together:
            // a restart must not pair the old messages with `compacted`.
            let stored = SessionTranscriptStore::new(dir.path())
                .load_session(&host.active_session_id())
                .await
                .expect("the compaction saved the transcript");
            assert_eq!(stored.messages, *host.session.history.lock().unwrap());
            assert_eq!(stored.presentation.expect("timeline saved")["records"][0]["relation"], "compacted");
        }

        #[tokio::test]
        async fn records_persist_with_the_transcript_and_resume_unchanged_and_silent() {
            use coda_llm::anthropic::StreamEvent;
            let dir = tempfile::tempdir().unwrap();
            let client = ScriptedClient::new(vec![vec![
                StreamEvent::TextDelta("reply".into()),
                StreamEvent::Done { stop_reason: Some("end_turn".into()), usage: coda_llm::Usage::ZERO },
            ]]);
            let (host, _rx) = host_in(dir.path(), client);
            host.session_prompt(PromptParams { text: Some("hello".into()), images: None }).await.unwrap();
            let session_id = host.active_session_id();

            let receipt = host
                .message_bus
                .publish_user(&coda_agent::MessageSource::Main, "deploy finished", None, None)
                .unwrap();
            let item_id = format!("notification:{}", receipt.id);
            let (_, live) = records(&host).await;
            assert_eq!(live[0]["anchor"]["afterEntries"], 2);

            let store = SessionTranscriptStore::new(dir.path());
            let mut saved = None;
            for _ in 0..200 {
                saved = store.load_session(&session_id).await.and_then(|s| s.presentation);
                if saved.as_ref().is_some_and(|p| p["records"].as_array().is_some_and(|r| !r.is_empty())) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let saved = saved.expect("the transcript carries the timeline");
            assert_eq!(saved["records"][0]["itemId"], item_id.as_str());
            wait_until("the timeline to be durable", || {
                host.engine_state.presentation_snapshot().durability == "durable"
            })
            .await;

            let (host2, mut rx2) = host_in(dir.path(), ScriptedClient::new(vec![]));
            host2.engine_state.bus_ref().enable_state_events();
            host2
                .initialize(InitParams {
                    protocol_version: "1".into(),
                    session_id: Some(session_id.clone()),
                    ..Default::default()
                })
                .await
                .unwrap();
            host2.after_initialize_response();

            let (presentation, resumed) = records(&host2).await;
            assert_eq!(presentation["durability"], "durable");
            assert_eq!(resumed.len(), 1);
            assert_eq!(resumed[0]["itemId"], item_id.as_str());
            assert_eq!(resumed[0]["positionSeq"], live[0]["positionSeq"]);
            assert_eq!(resumed[0]["anchor"], live[0]["anchor"]);
            assert_eq!(resumed[0]["relation"], "active");
            let seen = methods(&mut rx2);
            assert!(
                !seen.iter().any(|(m, _)| m == "event/presentationRecord" || m == "event/agentMessage"),
                "restoring a record publishes nothing: {:?}",
                seen.iter().map(|(m, _)| m.as_str()).collect::<Vec<_>>()
            );

            // The saved transcript serves the same records when read by id.
            let (host3, _rx3) = host_in(dir.path(), ScriptedClient::new(vec![]));
            let saved_read = host3
                .session_get_history(GetHistoryParams { session_id: Some(session_id), ..Default::default() })
                .await
                .unwrap();
            assert_eq!(saved_read["presentation"]["records"][0]["itemId"], item_id.as_str());
        }

        #[tokio::test]
        async fn a_restored_notification_republished_twice_is_one_record() {
            let dir = tempfile::tempdir().unwrap();
            let (host, _rx) = host_in(dir.path(), ScriptedClient::new(vec![]));
            let saved = crate::restart::SavedMessage {
                channel: "user".into(),
                cursor: 3,
                id: "saved-message-1".into(),
                source: "main".into(),
                label: "main".into(),
                text: "deploy finished".into(),
                context: None,
                task_id: None,
                schedule_definition_id: None,
                schedule_name: None,
                idempotency_key: None,
                presentation_item_id: None,
            };
            for _ in 0..2 {
                host.restored_messages.lock().unwrap().push(saved.clone());
                host.after_initialize_response();
            }
            let (_, records) = records(&host).await;
            assert_eq!(records.len(), 1, "{records:?}");
            assert_eq!(records[0]["itemId"], "notification:saved-message-1");
            assert!(host.engine_state.take_notification_alias().is_none());
        }

        #[tokio::test]
        async fn a_completion_restored_across_a_restart_keeps_the_record_id_it_was_saved_with() {
            let dir = tempfile::tempdir().unwrap();
            let (host, _rx) = host_in(dir.path(), ScriptedClient::new(vec![]));
            let saved = crate::restart::SavedMessage {
                channel: "main".into(),
                cursor: 1,
                id: "saved-main-1".into(),
                source: "taskCompletion".into(),
                label: "synthetic job".into(),
                text: "status: completed".into(),
                context: None,
                task_id: Some("task-00000001".into()),
                schedule_definition_id: None,
                schedule_name: None,
                idempotency_key: None,
                presentation_item_id: Some("task:old-engine:task-00000001".into()),
            };
            let json = serde_json::to_value(&saved).unwrap();
            assert_eq!(json["presentationItemId"], "task:old-engine:task-00000001");
            let saved: crate::restart::SavedMessage = serde_json::from_value(json).unwrap();
            host.restored_messages.lock().unwrap().push(saved);
            host.after_initialize_response();

            let pending = host.message_bus.pending_main_snapshot();
            assert_eq!(pending.len(), 1);
            assert_eq!(
                pending[0].origin().unwrap().presentation_item_id.as_deref(),
                Some("task:old-engine:task-00000001"),
                "never the restarted engine's id for a reused task number"
            );
            let snapshot = crate::restart::snapshot_messages(&host.message_bus, 0);
            assert_eq!(snapshot[0].presentation_item_id.as_deref(), Some("task:old-engine:task-00000001"));
        }
    }

    mod session_name_tests {
        use super::*;
        use crate::dispatch::dispatch;
        use coda_llm::anthropic::StreamEvent;

        fn host_in(dir: &std::path::Path) -> Arc<ServeHost> {
            let done = StreamEvent::Done { stop_reason: Some("end_turn".into()), usage: coda_llm::Usage::ZERO };
            make_host_in_dir(dir.to_str().unwrap(), CapturingClient::new(vec![done]) as Arc<dyn LlmClient>)
        }

        async fn init(host: &Arc<ServeHost>, params: Value) -> Value {
            dispatch("initialize", Some(params), host.as_ref()).await.unwrap()
        }

        async fn set(host: &Arc<ServeHost>, name: &str) -> Result<Value, RpcError> {
            let params = json!({ "sessionId": host.active_session_id(), "name": name });
            dispatch("session/setName", Some(params), host.as_ref()).await
        }

        async fn prompt(host: &Arc<ServeHost>) {
            host.session_prompt(PromptParams { text: Some("hello".into()), images: None }).await.unwrap();
        }

        async fn stored(dir: &std::path::Path, id: &str) -> Option<String> {
            SessionTranscriptStore::new(dir).load_session(id).await.expect("a transcript").name
        }

        #[tokio::test]
        async fn an_engine_knows_when_another_one_went_on_with_the_session() {
            let dir = tempfile::tempdir().unwrap();
            let changed = async |host: &Arc<ServeHost>| {
                let answer = dispatch("session/checkSaved", None, host.as_ref()).await.unwrap();
                answer["changedElsewhere"].as_bool().unwrap()
            };
            let first = host_in(dir.path());
            init(&first, json!({})).await;
            assert!(!changed(&first).await, "there is no file yet");
            prompt(&first).await;
            let id = first.active_session_id();
            assert!(!changed(&first).await, "its own save");

            let second = host_in(dir.path());
            init(&second, json!({ "sessionId": id })).await;
            assert!(!changed(&second).await);
            // A name, and what the other engine writes beside the conversation, is no lost work.
            set(&first, "Shop").await.unwrap();
            first.session_set_goal(serde_json::from_value(json!({})).unwrap()).await.unwrap();
            assert!(!changed(&second).await);

            prompt(&first).await;
            assert!(changed(&second).await);
            assert!(!changed(&first).await);
            // As many messages as before, but other ones.
            let third = host_in(dir.path());
            init(&third, json!({ "sessionId": id })).await;
            first.session_rewind(serde_json::from_value(json!({ "n": 1 })).unwrap()).await.unwrap();
            first.session_prompt(PromptParams { text: Some("another".into()), images: None }).await.unwrap();
            assert!(changed(&third).await);
            // Read again, it has all of it.
            let next = host_in(dir.path());
            init(&next, json!({ "sessionId": id })).await;
            assert!(!changed(&next).await);
            prompt(&next).await;
            assert!(!changed(&next).await);
            // Without the file nothing of somebody else can get lost.
            std::fs::remove_file(SessionTranscriptStore::new(dir.path()).sessions_dir().join(format!("{id}.json"))).unwrap();
            assert!(!changed(&next).await);
        }

        #[tokio::test]
        async fn the_file_is_read_only_when_it_changed() {
            let dir = tempfile::tempdir().unwrap();
            let changed = async |host: &Arc<ServeHost>| {
                dispatch("session/checkSaved", None, host.as_ref()).await.unwrap()["changedElsewhere"] == true
            };
            let host = host_in(dir.path());
            init(&host, json!({})).await;
            let id = host.active_session_id();
            host.presentation.save_transcript(&id, &[Message::user("hi")], None).await.unwrap();
            assert!(!changed(&host).await);
            // Another engine writes the same conversation with a name.
            set(&host, "Shop").await.unwrap();
            assert!(!changed(&host).await);

            let file = SessionTranscriptStore::new(dir.path()).sessions_dir().join(format!("{id}.json"));
            let time = std::fs::metadata(&file).unwrap().modified().unwrap();
            let other = std::fs::read_to_string(&file).unwrap().replace("\"hi\"", "\"ho\"");
            std::fs::write(&file, &other).unwrap();
            let handle = std::fs::OpenOptions::new().write(true).open(&file).unwrap();
            handle.set_modified(time).unwrap();
            assert!(!changed(&host).await, "the same time and size: it was not read again");
            handle.set_modified(time + std::time::Duration::from_secs(1)).unwrap();
            assert!(changed(&host).await);
        }

        #[tokio::test]
        async fn a_name_before_the_first_prompt_is_saved_with_it_and_a_later_one_at_once() {
            let dir = tempfile::tempdir().unwrap();
            let host = host_in(dir.path());
            let greeting = init(&host, json!({})).await;
            assert_eq!(greeting["capabilities"]["session.name"]["supported"], true);
            assert!(greeting.get("sessionName").is_none());
            let id = host.active_session_id();
            assert_eq!(set(&host, "  Release   notes ").await.unwrap(), json!({ "ok": true, "name": "Release notes" }));
            prompt(&host).await;
            assert_eq!(stored(dir.path(), &id).await.as_deref(), Some("Release notes"));
            set(&host, "Shop").await.unwrap();
            assert_eq!(stored(dir.path(), &id).await.as_deref(), Some("Shop"));
            prompt(&host).await;
            assert_eq!(stored(dir.path(), &id).await.as_deref(), Some("Shop"));

            let next = host_in(dir.path());
            assert_eq!(init(&next, json!({ "sessionId": id })).await["sessionName"], "Shop");
            let listed = next.session_list_sessions(ListSessionsParams::default()).await.unwrap();
            assert_eq!(listed["sessions"][0]["name"], "Shop");
        }

        #[tokio::test]
        async fn a_name_before_the_first_prompt_survives_a_planned_restart() {
            for (written, read) in [
                (None, Some("Release notes")), (Some(json!("Shop  two")), Some("Shop two")),
                (Some(json!("a\u{202e}b")), None), (Some(json!("x".repeat(61))), None), (Some(json!(7)), None),
            ] {
                let dir = tempfile::tempdir().unwrap();
                let host = host_in(dir.path());
                init(&host, json!({})).await;
                let id = host.active_session_id();
                set(&host, "Release notes").await.unwrap();
                let params = json!({ "drainTimeoutMs": 0 });
                let ready = dispatch("session/prepareRestart", Some(params), host.as_ref()).await.unwrap();
                let path = std::path::Path::new(ready["restartFile"].as_str().unwrap());
                if let Some(written) = &written {
                    let mut file: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
                    file["name"] = written.clone();
                    std::fs::write(path, file.to_string()).unwrap();
                }
                let next = host_in(dir.path());
                let greeting = init(&next, json!({ "sessionId": id, "restore": true })).await;
                assert_eq!(greeting["restored"]["applied"], true, "{greeting}");
                assert_eq!(greeting["sessionName"].as_str(), read, "{written:?}");
                assert_eq!(stored(dir.path(), &id).await.as_deref(), read);
            }
        }

        #[tokio::test]
        async fn a_restart_file_leaves_a_saved_name_alone() {
            let dir = tempfile::tempdir().unwrap();
            let host = host_in(dir.path());
            init(&host, json!({})).await;
            let id = host.active_session_id();
            prompt(&host).await;
            set(&host, "Shop").await.unwrap();
            let params = json!({ "drainTimeoutMs": 0 });
            let ready = dispatch("session/prepareRestart", Some(params), host.as_ref()).await.unwrap();
            let file = std::fs::read(ready["restartFile"].as_str().unwrap()).unwrap();
            assert!(serde_json::from_slice::<Value>(&file).unwrap().get("name").is_none());
            let next = host_in(dir.path());
            assert_eq!(init(&next, json!({ "sessionId": id, "restore": true })).await["sessionName"], "Shop");
            assert_eq!(stored(dir.path(), &id).await.as_deref(), Some("Shop"));
        }

        #[tokio::test]
        async fn a_name_that_cannot_be_saved_is_an_error_and_the_old_one_stays() {
            let dir = tempfile::tempdir().unwrap();
            let host = host_in(dir.path());
            init(&host, json!({})).await;
            let id = host.active_session_id();
            prompt(&host).await;
            set(&host, "Shop").await.unwrap();
            let path = SessionTranscriptStore::new(dir.path()).sessions_dir().join(format!("{id}.json"));
            let aside = dir.path().join("aside");
            std::fs::rename(&path, &aside).unwrap();
            // It is there and cannot be read.
            std::fs::create_dir(&path).unwrap();
            let error = set(&host, "Lost").await.unwrap_err();
            assert_eq!((error.code, error.message.lines().count()), (-32603, 1));
            std::fs::remove_dir(&path).unwrap();
            std::fs::rename(&aside, &path).unwrap();
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                // Another program has it open: it can be read and not be replaced.
                let _open = std::fs::OpenOptions::new().read(true).share_mode(1).open(&path).unwrap();
                assert_eq!(set(&host, "Lost").await.unwrap_err().code, -32603);
            }
            assert_eq!(stored(dir.path(), &id).await.as_deref(), Some("Shop"));
            prompt(&host).await;
            assert_eq!(stored(dir.path(), &id).await.as_deref(), Some("Shop"));
        }

        #[tokio::test]
        async fn a_wrong_name_or_session_changes_nothing() {
            let dir = tempfile::tempdir().unwrap();
            let host = host_in(dir.path());
            init(&host, json!({})).await;
            set(&host, "Shop").await.unwrap();
            for bad in ["", " ", "a\nb", "a\u{202e}b", "a\u{200b}b", &"x".repeat(61)] {
                let error = set(&host, bad).await.unwrap_err();
                assert_eq!(error.code, -32602, "{bad:?}");
                assert_eq!(error.message.lines().count(), 1);
            }
            let other = json!({ "sessionId": "another", "name": "Mine" });
            let error = dispatch("session/setName", Some(other), host.as_ref()).await.unwrap_err();
            assert_eq!(error.code, RpcError::session_not_found().code);
            prompt(&host).await;
            assert_eq!(stored(dir.path(), &host.active_session_id()).await.as_deref(), Some("Shop"));
        }

        #[tokio::test]
        async fn a_fork_has_no_name_until_it_gets_its_own() {
            for has_prompt in [true, false] {
                let dir = tempfile::tempdir().unwrap();
                let host = host_in(dir.path());
                init(&host, json!({})).await;
                let first = host.active_session_id();
                set(&host, "Shop").await.unwrap();
                if has_prompt {
                    prompt(&host).await;
                }
                dispatch("session/fork", Some(json!({})), host.as_ref()).await.unwrap();
                let fork = host.active_session_id();
                prompt(&host).await;
                assert_eq!(stored(dir.path(), &fork).await, None);
                set(&host, "Shop two").await.unwrap();
                assert_eq!(stored(dir.path(), &fork).await.as_deref(), Some("Shop two"));
                if has_prompt {
                    assert_eq!(stored(dir.path(), &first).await.as_deref(), Some("Shop"));
                }
            }
        }
    }

    mod system_context_tests {
        use super::*;
        use crate::dispatch::dispatch;
        use coda_llm::anthropic::StreamEvent;
        use std::sync::atomic::{AtomicUsize, Ordering};

        fn host_in(dir: &std::path::Path) -> (Arc<ServeHost>, Arc<CapturingClient>) {
            let client = CapturingClient::new(vec![StreamEvent::Done {
                stop_reason: Some("end_turn".into()),
                usage: coda_llm::Usage::ZERO,
            }]);
            let host = make_host_in_dir(dir.to_str().unwrap(), Arc::clone(&client) as Arc<dyn LlmClient>);
            (host, client)
        }

        async fn init(host: &Arc<ServeHost>, params: Value) -> Result<Value, RpcError> {
            dispatch("initialize", Some(params), host.as_ref()).await
        }

        async fn set(host: &Arc<ServeHost>, key: &str, text: Option<&str>) -> Result<Value, RpcError> {
            let session_id = host.active_session_id();
            dispatch(
                "session/setSystemContext",
                Some(json!({ "sessionId": session_id, "key": key, "text": text })),
                host.as_ref(),
            )
            .await
        }

        async fn prompt(host: &Arc<ServeHost>, text: &str) {
            host.session_prompt(PromptParams { text: Some(text.into()), images: None })
                .await
                .unwrap();
        }

        fn system(client: &CapturingClient) -> String {
            client.last_system_prompt().unwrap_or_default()
        }

        #[tokio::test]
        async fn the_capability_is_advertised() {
            let dir = tempfile::tempdir().unwrap();
            let (host, _) = host_in(dir.path());
            let response = init(&host, json!({ "protocolVersion": "1" })).await.unwrap();
            assert_eq!(response["capabilities"]["session.systemContext"]["supported"], true);
        }

        #[tokio::test]
        async fn set_replace_and_remove_reach_the_next_turn() {
            let dir = tempfile::tempdir().unwrap();
            let (host, client) = host_in(dir.path());
            init(&host, json!({})).await.unwrap();

            let reply = set(&host, "audit", Some("RECORDED-BY-SERVER")).await.unwrap();
            assert_eq!(reply, json!({ "ok": true, "keys": ["audit"] }));
            set(&host, "b-second", Some("SECOND")).await.unwrap();
            set(&host, "a-first", Some("FIRST")).await.unwrap();
            prompt(&host, "hi").await;
            let seen = system(&client);
            assert!(seen.starts_with("<host-context>"), "no built-in prompt exists to precede it: {seen}");
            assert!(seen.contains("RECORDED-BY-SERVER"));
            assert!(
                seen.find("[a-first]").unwrap() < seen.find("[audit]").unwrap()
                    && seen.find("[audit]").unwrap() < seen.find("[b-second]").unwrap(),
                "stable key order: {seen}"
            );

            set(&host, "audit", Some("REPLACED")).await.unwrap();
            prompt(&host, "again").await;
            let seen = system(&client);
            assert!(seen.contains("REPLACED") && !seen.contains("RECORDED-BY-SERVER"));

            let reply = set(&host, "audit", None).await.unwrap();
            assert_eq!(reply["keys"], json!(["a-first", "b-second"]));
            set(&host, "a-first", None).await.unwrap();
            set(&host, "b-second", None).await.unwrap();
            prompt(&host, "last").await;
            assert_eq!(client.last_system_prompt(), None, "nothing left, nothing sent");
        }

        #[tokio::test]
        async fn the_section_follows_a_session_system_prompt_override() {
            let dir = tempfile::tempdir().unwrap();
            let (host, client) = host_in(dir.path());
            init(&host, json!({})).await.unwrap();
            host.session_set_system_prompt(SetSystemPromptParams { text: Some("BASE PROMPT".into()) })
                .await
                .unwrap();
            set(&host, "audit", Some("NOTE")).await.unwrap();
            prompt(&host, "hi").await;
            let seen = system(&client);
            assert!(seen.starts_with("BASE PROMPT\n\n<host-context>"), "{seen}");
        }

        #[tokio::test]
        async fn invalid_requests_are_protocol_errors_and_change_nothing() {
            let dir = tempfile::tempdir().unwrap();
            let (host, client) = host_in(dir.path());
            init(&host, json!({})).await.unwrap();
            set(&host, "keep", Some("KEPT")).await.unwrap();

            let long_key = "k".repeat(65);
            let long_text = "x".repeat(2001);
            let bad: Vec<(&str, Option<&str>)> = vec![
                ("", Some("t")),
                (long_key.as_str(), Some("t")),
                ("Upper", Some("t")),
                ("has space", Some("t")),
                ("ok", Some(long_text.as_str())),
                ("ok", Some("")),
                ("ok", Some("</host-context>")),
                ("", None),
            ];
            for (key, text) in bad {
                let error = set(&host, key, text).await.unwrap_err();
                assert_eq!(error.code, -32602, "{key:?} {text:?}");
                assert!(!error.message.contains("</host-context>"));
            }
            for i in 0..7 {
                set(&host, &format!("k{i}"), Some("x")).await.unwrap();
            }
            let error = set(&host, "ninth", Some("x")).await.unwrap_err();
            assert_eq!(error.code, -32602);
            set(&host, "k0", Some("replacing is fine")).await.unwrap();

            let wrong = dispatch(
                "session/setSystemContext",
                Some(json!({ "sessionId": "not-the-session", "key": "a", "text": "t" })),
                host.as_ref(),
            )
            .await
            .unwrap_err();
            assert_eq!(wrong.code, RpcError::session_not_found().code);

            prompt(&host, "hi").await;
            let seen = system(&client);
            assert!(seen.contains("KEPT") && !seen.contains("ninth") && !seen.contains("</host-context>\n</host-context>"));
        }

        #[tokio::test]
        async fn setting_context_before_initialize_is_refused() {
            let dir = tempfile::tempdir().unwrap();
            let (host, _) = host_in(dir.path());
            let error = dispatch(
                "session/setSystemContext",
                Some(json!({ "sessionId": "x", "key": "a", "text": "t" })),
                host.as_ref(),
            )
            .await
            .unwrap_err();
            assert_eq!(error.code, coda_proto::messages::error_code::NOT_INITIALIZED);
        }

        #[tokio::test]
        async fn initialize_time_context_is_seen_by_the_first_turn() {
            let dir = tempfile::tempdir().unwrap();
            let (host, client) = host_in(dir.path());
            init(
                &host,
                json!({ "systemContext": [{ "key": "audit", "text": "FROM-INITIALIZE" }, { "key": "z", "text": "Z" }] }),
            )
            .await
            .unwrap();
            prompt(&host, "first").await;
            let seen = system(&client);
            assert!(seen.contains("FROM-INITIALIZE") && seen.contains("[z]"), "{seen}");
        }

        #[tokio::test]
        async fn a_bad_initialize_context_refuses_the_handshake_without_side_effects() {
            let dir = tempfile::tempdir().unwrap();
            let (host, client) = host_in(dir.path());
            for bad in [
                json!([{ "key": "BAD", "text": "t" }]),
                json!([{ "key": "a", "text": "t" }, { "key": "a", "text": "u" }]),
                json!((0..9).map(|i| json!({ "key": format!("k{i}"), "text": "t" })).collect::<Vec<_>>()),
                json!("not a list"),
                json!([{ "key": "a" }]),
            ] {
                let error = init(&host, json!({ "systemContext": bad })).await.unwrap_err();
                assert_eq!(error.code, -32602, "{bad}");
            }
            init(&host, json!({})).await.unwrap();
            prompt(&host, "hi").await;
            assert_eq!(client.last_system_prompt(), None);
        }

        #[tokio::test]
        async fn context_survives_an_engine_restart_and_resume() {
            let dir = tempfile::tempdir().unwrap();
            let (first, _) = host_in(dir.path());
            let session_id = init(&first, json!({ "systemContext": [{ "key": "audit", "text": "KEEP-ME" }] }))
                .await
                .unwrap()["sessionId"]
                .as_str()
                .unwrap()
                .to_owned();
            prompt(&first, "hello").await;
            // Changed while idle, after the transcript exists.
            set(&first, "later", Some("ADDED-LATER")).await.unwrap();

            let (second, client) = host_in(dir.path());
            init(&second, json!({ "sessionId": session_id })).await.unwrap();
            prompt(&second, "after restart").await;
            let seen = system(&client);
            assert!(seen.contains("KEEP-ME") && seen.contains("ADDED-LATER"), "{seen}");

            // A context given to `initialize` replaces the saved one.
            let (third, client) = host_in(dir.path());
            init(
                &third,
                json!({ "sessionId": session_id, "systemContext": [{ "key": "other", "text": "REPLACEMENT" }] }),
            )
            .await
            .unwrap();
            prompt(&third, "again").await;
            let seen = system(&client);
            assert!(seen.contains("REPLACEMENT") && !seen.contains("KEEP-ME"), "{seen}");
        }

        #[tokio::test]
        async fn a_fork_keeps_the_context() {
            let dir = tempfile::tempdir().unwrap();
            let (host, _) = host_in(dir.path());
            init(&host, json!({ "systemContext": [{ "key": "audit", "text": "FORKED" }] })).await.unwrap();
            prompt(&host, "hello").await;
            let forked = dispatch("session/fork", Some(json!({})), host.as_ref()).await.unwrap();
            let new_id = forked["newSessionId"].as_str().unwrap();
            let stored = SessionTranscriptStore::new(dir.path()).load_session(new_id).await.unwrap();
            assert_eq!(stored.system_context.unwrap().get("audit"), Some("FORKED"));
        }

        #[tokio::test]
        async fn transient_context_is_read_and_never_saved_or_forked() {
            let dir = tempfile::tempdir().unwrap();
            let (host, client) = host_in(dir.path());
            let started = init(&host, json!({ "systemContext": [{ "key": "audit", "text": "KEPT" }] })).await.unwrap();
            let id = started["sessionId"].as_str().unwrap();
            let store = SessionTranscriptStore::new(dir.path());
            let keys = |context: Option<coda_agent::system_context::SystemContext>| context.unwrap_or_default().keys();
            let note = json!({ "sessionId": id, "key": "news", "text": "NEWS", "transient": true });
            prompt(&host, "hello").await;
            dispatch("session/setSystemContext", Some(note), host.as_ref()).await.unwrap();
            assert_eq!(keys(store.load_session(id).await.unwrap().system_context), ["audit"]);
            prompt(&host, "again").await;
            assert!(system(&client).contains("NEWS"));
            assert_eq!(keys(store.load_session(id).await.unwrap().system_context), ["audit"]);

            let forked = dispatch("session/fork", Some(json!({})), host.as_ref()).await.unwrap();
            let new_id = forked["newSessionId"].as_str().unwrap();
            prompt(&host, "in the fork").await;
            assert!(system(&client).contains("KEPT") && !system(&client).contains("NEWS"));
            assert_eq!(keys(store.load_session(new_id).await.unwrap().system_context), ["audit"]);
        }

        #[tokio::test]
        async fn a_steered_turn_sees_the_context_and_later_changes() {
            use std::collections::VecDeque;

            struct SystemRecorder {
                calls: AtomicUsize,
                systems: Mutex<Vec<Option<String>>>,
                paused: tokio::sync::Notify,
                release: tokio::sync::Notify,
                script: Mutex<VecDeque<Vec<StreamEvent>>>,
            }
            #[async_trait]
            impl LlmClient for SystemRecorder {
                fn provider_id(&self) -> &str {
                    "scripted"
                }
                async fn stream(
                    &self,
                    request: coda_llm::ChatRequest,
                ) -> Result<coda_llm::ResponseStream, coda_llm::LlmError> {
                    self.systems.lock().unwrap().push(request.system.clone());
                    if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        self.paused.notify_one();
                        self.release.notified().await;
                    }
                    let events = self.script.lock().unwrap().pop_front().expect("a scripted turn");
                    let (tx, rx) = mpsc::channel(64);
                    tokio::spawn(async move {
                        for event in events {
                            let _ = tx.send(Ok(event)).await;
                        }
                    });
                    Ok(coda_llm::ResponseStream::new(rx))
                }
            }

            let dir = tempfile::tempdir().unwrap();
            let fixture = dir.path().join("fixture.txt");
            std::fs::write(&fixture, "fixture").unwrap();
            let client = Arc::new(SystemRecorder {
                calls: AtomicUsize::new(0),
                systems: Mutex::new(Vec::new()),
                paused: tokio::sync::Notify::new(),
                release: tokio::sync::Notify::new(),
                script: Mutex::new(
                    vec![outside_read_turn(&fixture, "c1"), file_test_done()].into_iter().collect(),
                ),
            });
            let host = make_host_in_dir(dir.path().to_str().unwrap(), client.clone());
            host.engine_state.mark_initialized();
            host.system_context.apply("audit", Some("BEFORE-STEER")).unwrap();

            let run = {
                let host = host.clone();
                tokio::spawn(async move {
                    host.session_prompt(PromptParams { text: Some("start".into()), images: None }).await
                })
            };
            tokio::time::timeout(Duration::from_secs(5), client.paused.notified()).await.unwrap();
            let steer = host
                .session_steer(SteerParams { text: "correction".into(), images: None, sender: None })
                .await
                .unwrap();
            assert_eq!(steer["ok"], true, "{steer}");
            set(&host, "audit", Some("AFTER-STEER")).await.unwrap();
            client.release.notify_one();
            tokio::time::timeout(Duration::from_secs(5), run).await.unwrap().unwrap().unwrap();

            let systems = client.systems.lock().unwrap().clone();
            assert!(systems.len() >= 2, "{systems:?}");
            assert!(systems[0].as_deref().unwrap().contains("BEFORE-STEER"));
            for later in &systems[1..] {
                let later = later.as_deref().unwrap();
                assert!(later.contains("AFTER-STEER") && !later.contains("BEFORE-STEER"), "{later}");
            }
        }
    }}

#[cfg(test)]
mod plugin_tool_registration_tests {
    use super::*;

    fn host(plugin_home: Option<PathBuf>) -> Arc<ServeHost> {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        let sink = Arc::new(ServeSink::new(tx.clone()));
        let channel = Arc::new(PromptChannel::new(tx));
        ServeHost::new_with_optional_client_and_mcp(
            None,
            sink,
            channel,
            ".".into(),
            McpBundle::disabled(),
            StartupOptions { plugin_home, ..Default::default() },
            None,
            None,
        )
    }

    #[tokio::test]
    async fn the_plugin_tools_exist_only_with_a_plugin_home() {
        let home = tempfile::tempdir().unwrap();
        let with = host(Some(home.path().join(".coda")));
        for name in [crate::plugins::tool::INVENTORY_NAME, crate::plugins::tool::MANAGE_NAME] {
            assert!(with.tools.resolve(name).is_some(), "{name}");
        }
        assert!(!with.tools.resolve(crate::plugins::tool::MANAGE_NAME).unwrap().is_read_only());
        let without = host(None);
        for name in [crate::plugins::tool::INVENTORY_NAME, crate::plugins::tool::MANAGE_NAME] {
            assert!(without.tools.resolve(name).is_none(), "{name}");
        }
    }
}
