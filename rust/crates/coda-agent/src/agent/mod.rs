//! The agent control loop and its builder.
//!
//! `AgentLoop::run` is the single entry point.  It mutates `history` in place
//! (appending assistant turns, tool-result user turns, and synthetic
//! injections), emits events to `sink`, and returns when the turn completes
//! naturally or due to a limit / cancellation.
//!
//! # Builder
//! `AgentLoopBuilder` constructs the loop from mandatory fields (client,
//! permissions, tools) plus a set of optional extras.  This replaces the C#
//! 20-parameter constructor.
//!
//! # Optional seams
//! Where the loop needs hooks, compaction, subagents, LSP, or task
//! management (later phases), the builder accepts `Option<Arc<…>>` fields and
//! the loop skips those paths when they are absent.

use std::sync::Arc;
use std::time::Duration;

use coda_llm::{
    ChatRequest, Content, Correlation as LlmCorrelation, Effort, Message, Role,
};
use tokio_util::sync::CancellationToken;

use crate::compaction::{
    CompactionLimits, CompactionOutcome, CompactionPolicy, CompactionRequest, CompactionService,
    CompactionTriggerKind, TokenEstimator, DEFAULT_CONTEXT_WINDOW,
};
use crate::events::{AgentEvent, AgentSink};
use crate::autonomy::{GoalStatus, AutonomySupervisor, last_assistant_text};
use crate::lsp::LspServerManager;
use crate::permission::{OwnWork, PermissionMode, PermissionModeState, PermissionPrompt};
use crate::scheduling::ScheduledTaskStore;
use crate::steering::SteeringInbox;
use crate::subagents::SubagentFactory;
use crate::tasks::TaskManager;
use crate::todos::TodoStore;
use crate::tool::{PlanApprover, ScheduleOrigin, ToolQuarantine, ToolRegistry, UserQuestion};

pub mod occupancy;
pub mod output_budget;
pub mod park;
pub mod stop;
pub mod stream;
mod suspend;
pub mod tools;

use occupancy::{OccupancyTracker, Projection, request_fingerprint, request_overhead_tokens};
use stop::{StopAction, UserQuestionPrompt, decide_stop};
use stream::{
    is_context_overflow_error, stream_with_retries, OutageRetryPolicy, RetryConfig,
    SharedOutagePolicy,
};
use tools::{BatchContext, ToolBatchResult, run_tools};

// ─────────────────────────────────────────────────────────────────────────────
// Error type
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error("operation cancelled")]
    Cancelled,
    #[error("LLM error: {0}")]
    Llm(#[from] coda_llm::LlmError),
    /// A tool raised [`coda_tool::ToolControl::AbortRun`]: the run stopped
    /// with a typed failure and no follow-up model request was issued.
    ///
    /// This is deliberately a distinct variant rather than `Other`: every
    /// caller that must not report success after an operator question went
    /// unanswered has to match on something specific, and a stringly-typed
    /// `Other` would let a future edit lose that meaning silently.
    #[error("run aborted: {reason}")]
    Aborted { reason: String },
    #[error("{0}")]
    Other(#[from] anyhow::Error),
}

impl AgentError {
    /// `true` when the run ended because a tool demanded it stop — as opposed
    /// to a provider fault or an explicit cancellation.
    pub fn is_aborted(&self) -> bool {
        matches!(self, AgentError::Aborted { .. })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Correlation / activity tracking
// ─────────────────────────────────────────────────────────────────────────────

/// Generates correlation IDs for a tool-call batch, stamped on each
/// `Content::ToolUse` before it is appended to history.
pub(crate) struct ToolActivity {
    root_turn_id: String,
    activity_id: String,
}

impl ToolActivity {
    pub fn new() -> Self {
        Self {
            root_turn_id: uuid::Uuid::new_v4().to_string(),
            activity_id: uuid::Uuid::new_v4().to_string(),
        }
    }

    pub fn for_call(&self, call_id: &str) -> LlmCorrelation {
        LlmCorrelation {
            root_turn_id: Some(self.root_turn_id.clone()),
            activity_id: Some(self.activity_id.clone()),
            source_id: Some(call_id.to_owned()),
        }
    }

    /// The per-batch id (equals `activity_id`, aliased on the wire as
    /// `batchId` — see `events::to_proto_correlation`).
    pub fn batch_id(&self) -> &str {
        &self.activity_id
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// AgentLoop
// ─────────────────────────────────────────────────────────────────────────────

/// Instructions of the host that can change while the loop runs.
pub type LiveInstructions = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// The immutable configuration of an agent run loop.
///
/// Build with [`AgentLoopBuilder`]; call [`AgentLoop::run`] to start a turn.
pub struct AgentLoop {
    // Core services (always present).
    client: Arc<dyn coda_llm::LlmClient>,
    permission_prompt: Arc<dyn PermissionPrompt>,
    tools: Arc<ToolRegistry>,
    quarantine: Arc<ToolQuarantine>,

    // Permissions.
    permission_mode: PermissionMode,
    permission_mode_state: Option<Arc<PermissionModeState>>,

    // Optional services.
    steering: Option<Arc<SteeringInbox>>,
    // Seam: user-question prompt for goal escalation (stop-decision ladder).
    user_question: Option<Arc<dyn UserQuestionPrompt>>,
    /// Hook runner: fires lifecycle hooks (PreToolUse, PostToolUse, AgentResponse, Stop, …).
    /// `None` means no hooks are configured for this run.
    hook_runner: Option<Arc<crate::hooks::HookRunner>>,
    /// Compaction service: summarises history to free context space.
    compaction_service: Option<Arc<CompactionService>>,
    /// Policy controlling when proactive compaction fires.
    compaction_policy: CompactionPolicy,
    /// Measured-usage anchor the compaction trigger projects from.
    occupancy: Arc<OccupancyTracker>,

    // ── Stateful service handles forwarded into ToolContext on every batch ────
    // Without these the built-in tools that need a store or factory all silently
    // no-op or return "not available" errors (CRITICAL 1).
    /// Session todo list; wired via `with_todos`.
    todos: Option<Arc<TodoStore>>,
    /// Multiple-choice question seam for the `ask_user_question` tool.
    tool_user_question: Option<Arc<dyn UserQuestion>>,
    /// Plan-approval seam for `exit_plan_mode`.
    plan_approver: Option<Arc<dyn PlanApprover>>,
    /// LSP server manager for `lsp_diagnostics`.
    lsp_manager: Option<Arc<LspServerManager>>,
    /// Task manager for all `task_*` and `background_task_*` tools.
    task_manager: Option<Arc<TaskManager>>,
    /// Scheduled task store for `schedule_*` tools.
    schedule_store: Option<Arc<ScheduledTaskStore>>,
    /// Id of the owning task (set when this loop runs inside a subagent task).
    caller_task_id: Option<String>,
    /// Scheduled provenance of this run, stamped by the trusted host/runner.
    schedule_origin: Option<ScheduleOrigin>,
    /// Subagent factory for the `task` tool.
    subagent_factory: Option<Arc<dyn SubagentFactory>>,
    /// Engine-owned user-notification bus for `notify_user` (Stage 2).
    message_bus: Option<Arc<crate::message::MessageBus>>,
    /// `true` only for the trusted top-level (main) conversation loop.
    is_main_context: bool,
    /// Whose work this run does.
    work: OwnWork,
    /// When set, a natural stop with live tasks of this agent's own parks the
    /// loop instead of ending the run (non-blocking runtime, Phase 2).
    park_policy: Option<park::ParkPolicy>,
    /// Steps a restored run already used before this one (counted toward
    /// `max_iterations` and recorded in its checkpoints).
    steps_offset: usize,
    /// Start parked: wait for an inbox item before the first model call (a
    /// subagent restored while it was parked).
    start_parked: bool,

    // Configuration.
    model: String,
    system_prompt: Option<String>,
    /// Host-provided notes appended to the system prompt, read per request.
    system_context: Option<crate::system_context::SystemContextHandle>,
    /// The host's own instructions, read per request: they come and go with the tools they are about.
    live_instructions: Option<LiveInstructions>,
    max_tokens: u32,
    /// The model's context window, used to shrink `max_tokens` when the prompt
    /// is close enough to the window that the full budget would not fit.
    context_window: Option<usize>,
    max_iterations: usize,
    effort: Option<Effort>,
    working_directory: String,
    granted_directories: Option<std::collections::HashSet<String>>,
    readable_directories: Option<std::collections::HashSet<String>>,

    // Tuning knobs.
    tool_max_duration: Option<Duration>,
    tool_progress_interval: Duration,
    max_transport_retries: Option<u32>,
    max_schema_evictions: u32,
    /// Seam for stop hooks (later phase).
    #[allow(dead_code)]
    max_stop_continuations: u32,    /// Shared so subagents wait out an outage on the same terms as this run.
    outage_policy: Option<SharedOutagePolicy>,
}

impl AgentLoop {
    /// The running tasks this agent started, as a prefix for a message
    /// delivered to it (§6.9), or `None` when nothing it started is running.
    fn live_task_brief(&self) -> Option<String> {
        crate::tasks::live_brief::live_task_brief(
            self.task_manager.as_deref()?,
            self.caller_task_id.as_deref(),
        )
    }

    /// The parked-state watcher, when this loop parks (policy + task manager).
    fn parker(&self) -> Option<park::Parker<'_>> {
        Some(park::Parker {
            policy: self.park_policy.as_ref()?,
            tasks: self.task_manager.as_deref()?,
            steering: self.steering.as_deref(),
            main_inbox: if self.is_main_context { self.message_bus.as_deref() } else { None },
        })
    }

    /// The cooperative safe point ([`suspend`]): pauses this run when it is a
    /// subagent whose suspension was requested. Inert for the main agent and
    /// for tasks of any other kind.
    async fn safe_point(
        &self,
        history: &[Message],
        steps_used: usize,
        parked: bool,
        cancel: &CancellationToken,
    ) -> Result<(), AgentError> {
        let (Some(tasks), Some(id)) = (self.task_manager.as_deref(), self.caller_task_id.as_deref())
        else {
            return Ok(());
        };
        if tasks.find_task(id).is_none_or(|t| t.kind != crate::tasks::TaskKind::Subagent) {
            return Ok(());
        }
        suspend::safe_point(tasks, id, history, steps_used, parked, self.steering.as_deref(), cancel)
            .await
            .map(|_| ())
    }

    /// The `max_tokens` for the next request: the configured budget, shrunk
    /// only when the estimated prompt leaves less room than that in the
    /// model's context window.
    fn request_max_tokens(&self, history: &[Message], tools: &[coda_llm::ToolDefinition]) -> u32 {
        let estimate = TokenEstimator::estimate(history)
            + request_overhead_tokens(self.effective_system().as_deref(), tools);
        output_budget::clamp_to_context_window(self.max_tokens, self.context_window, estimate)
    }

    /// Fingerprint and overhead of a request this loop sends with `tools`.
    fn request_shape(&self, tools: &[coda_llm::ToolDefinition]) -> (u64, usize) {
        let system = self.effective_system();
        let system = system.as_deref();
        (request_fingerprint(&self.model, system, tools), request_overhead_tokens(system, tools))
    }

    /// The built-in/override prompt, then the live instructions, then the host context section.
    fn effective_system(&self) -> Option<String> {
        let live = self.live_instructions.as_ref().and_then(|live| live());
        let prompt = match (self.system_prompt.clone(), live) {
            (Some(prompt), Some(live)) => Some(format!("{prompt}\n\n{live}")),
            (prompt, live) => prompt.or(live),
        };
        match &self.system_context {
            Some(context) => context.compose(prompt.as_deref()),
            None => prompt,
        }
    }

    /// The limits a compaction in this loop works within.
    ///
    /// A policy without a window falls back to the loop's own window (set via
    /// `with_context_window`) before the default; the source stays whatever
    /// the policy says, since the loop's window carries no provenance.
    fn compaction_limits(&self, overhead_tokens: usize) -> CompactionLimits {
        let policy = &self.compaction_policy;
        CompactionLimits {
            context_window: policy
                .context_window
                .or(self.context_window)
                .unwrap_or(DEFAULT_CONTEXT_WINDOW),
            window_source: policy.window_source,
            model_output_limit: policy.model_output_limit,
            request_overhead_tokens: overhead_tokens,
            reply_reserve_tokens: self.max_tokens as usize,
        }
    }

    /// Runs one automatic compaction and updates the suppression mark: a
    /// declined or failed compaction, or one that left the projection over
    /// the threshold, blocks further attempts until occupancy has grown by
    /// another full threshold. A compaction that brings the projection back
    /// within the threshold clears the mark. A cancellation changes nothing.
    #[allow(clippy::too_many_arguments)]
    async fn compact_and_settle(
        &self,
        svc: &CompactionService,
        history: &mut Vec<Message>,
        sink: &dyn AgentSink,
        trigger: CompactionTriggerKind,
        tools: &[coda_llm::ToolDefinition],
        projection: Projection,
        blocked_compaction_at: &mut Option<usize>,
        cancel: &CancellationToken,
    ) -> CompactStep {
        let threshold = self.compaction_policy.token_threshold;
        let (fp, overhead) = self.request_shape(tools);
        let step = compact_history(
            CompactionCall {
                svc,
                hook_runner: self.hook_runner.as_deref(),
                tracker: &self.occupancy,
                trigger,
                limits: self.compaction_limits(overhead),
                threshold,
                projection,
            },
            history,
            sink,
            cancel.clone(),
        )
        .await;
        match step {
            CompactStep::Compacted => {
                let after = self.occupancy.project(history, fp, overhead);
                // An effective compaction clears any mark left by an
                // earlier failed or declined attempt.
                *blocked_compaction_at =
                    if after.tokens > threshold { Some(after.tokens) } else { None };
            }
            CompactStep::Declined | CompactStep::Failed => {
                *blocked_compaction_at = Some(projection.tokens);
            }
            CompactStep::Cancelled => {}
        }
        step
    }

    /// Begin an agent turn.
    ///
    /// - `history` is mutated in place (assistant turns, tool results, and
    ///   synthetic user messages are appended).
    /// - `goal` is owned by this call; the returned [`GoalStatus`] reflects the
    ///   final state when a goal was active.
    /// - Returns `Err(AgentError::Cancelled)` only for the **caller** cancel;
    ///   tool-ceiling timeouts are contained as error results.
    pub async fn run(
        &self,
        history: &mut Vec<Message>,
        sink: &dyn AgentSink,
        goal: Option<AutonomySupervisor>,
        cancel: CancellationToken,
    ) -> Result<GoalStatus, AgentError> {
        let recovered = tools::recover_interrupted_history(history);
        if recovered > 0 {
            sink.emit(AgentEvent::Warning {
                message: format!(
                    "Recovered {recovered} missing tool result(s) from an interrupted conversation. \
                     Their outcomes are unknown; tools were not re-executed."
                ),
            });
        }
        // Reopen the steering inbox so messages enqueued between runs (or
        // concurrently during this run) are accepted.  A prior natural stop
        // will have sealed it via try_seal_empty; without this call a second
        // run on the same Arc<SteeringInbox> starts sealed and all steering
        // is silently dropped (§MINOR 4).
        if let Some(steering) = &self.steering {
            steering.open_for_turn();
            steering.set_accepts_images(self.client.accepts_image_input(&self.model));
        }
        // Pending post-sampling hook tasks — drained on EVERY exit path
        // (§8 item 27).  The inner function returns via the single exit point
        // below, which always drains before returning.
        let mut pending_hook_tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();
        let result =
            self.execute_loop(history, sink, goal, cancel, &mut pending_hook_tasks).await;
        // §8 item 27: always drain, regardless of Ok/Err.
        for handle in pending_hook_tasks {
            let _ = handle.await;
        }
        result
    }

    async fn execute_loop(
        &self,
        history: &mut Vec<Message>,
        sink: &dyn AgentSink,
        mut goal: Option<AutonomySupervisor>,
        cancel: CancellationToken,
        _pending_hook_tasks: &mut Vec<tokio::task::JoinHandle<()>>,
    ) -> Result<GoalStatus, AgentError> {
        let mut stop_continuations: u32 = 0;
        // Successful file mutations this run, the progress signal that tells a
        // slow run apart from a stalled one.
        let mut files_changed: u64 = 0;
        let mut activity = ToolActivity::new();
        let mut blocked_compaction_at: Option<usize> = None;
        let mut park_state = park::ParkState::new();

        let retry_cfg = RetryConfig {
            max_schema_evictions: self.max_schema_evictions,
            // A goal run is unattended by definition, so it waits out an outage
            // for a day rather than the quarter hour a watched session does.
            //
            // Published to the shared handle, not just used locally, so every
            // subagent this run spawns waits on the same terms. A subagent that
            // gave up after fifteen minutes would fail its branch and discard
            // its context at exactly the moment waiting would have worked.
            outage: {
                let mut policy = if goal.is_some() {
                    OutageRetryPolicy::goal()
                } else {
                    OutageRetryPolicy::interactive()
                };
                // An explicit builder cap still wins, so an embedder (and the
                // tests) can pin the attempt count without knowing about modes.
                if let Some(cap) = self.max_transport_retries {
                    policy.max_attempts = cap;
                }
                if let Some(shared) = &self.outage_policy {
                    shared.lock().expect("outage policy poisoned").policy = policy.clone();
                }
                policy
            },
            outage_state: self.outage_policy.clone(),
        };

        for iteration in 0_usize.. {
            // Honour caller cancel before any work this iteration.  This
            // catches cancels that arrived between iterations (e.g. after a
            // tool batch but before the next model call) and ensures the loop
            // never starts new work after a cancel.
            if cancel.is_cancelled() {
                return Err(AgentError::Cancelled);
            }

            // Lifetime limit of a parking agent (D5): asks for the report once,
            // aborts a run that ignores it past the grace period.
            if let Some(parker) = self.parker() {
                parker.check_deadlines(&mut park_state, history)?;
            }

            // 1. Cooperative safe point: a subagent asked to suspend pauses
            //    here, between iterations — never mid-stream or mid-batch.
            // A start-parked run is still logically parked before its first iteration.
            let parked = iteration == 0 && self.start_parked;
            self.safe_point(history, self.steps_offset + iteration, parked, &cancel).await?;

            // A run restored while parked waits for its inbox before its
            // first model call, exactly as it did before the restart.
            if iteration == 0 && self.start_parked {
                if let Some(parker) = self.parker() {
                    let outcome = parker
                        .at_natural_stop(&mut park_state, history, self.steps_offset, &cancel)
                        .await?;
                    if outcome == park::ParkOutcome::Finish {
                        sink.emit(AgentEvent::Stop { stop_reason: Some("end_turn".into()) });
                        return Ok(goal_status(&goal));
                    }
                }
            }

            // 2. Iteration bound check (non-goal only, §1.2).
            if goal.is_none() && self.steps_offset + iteration >= self.max_iterations {
                break;
            }

            // 3. Proactive compaction (C# §AutoCompact).
            //
            // Runs on every iteration of every turn, not only inside a goal
            // run. It used to be gated on `goal.is_some()`, which meant an
            // ordinary interactive session never compacted at all: history
            // grew until the provider rejected the request, and only then did
            // the overflow-retry path below rescue it. The C# engine ran this
            // check pre-turn unconditionally, and this restores that.
            //
            // Fires when: compaction is configured, the threshold is positive,
            // and the projected size of the full request (measured usage plus
            // growth, or messages + system prompt + tool schemas) exceeds it —
            // with suppression so a compaction that declined, failed or did
            // not get below the threshold is not run again until occupancy has
            // grown by a further full threshold.
            //
            // It runs before steering and the main inbox are drained, so
            // anything that arrives while the summariser works stays queued
            // and is appended once, after the compacted history.
            let tool_defs = self.quarantine.filter(self.tools.definitions());
            if let Some(svc) = &self.compaction_service {
                let threshold = self.compaction_policy.token_threshold;
                if threshold > 0 && !history.is_empty() {
                    let (fp, overhead) = self.request_shape(&tool_defs);
                    let projection = self.occupancy.project(history, fp, overhead);
                    let suppressed = blocked_compaction_at
                        .map(|b| projection.tokens <= b + threshold)
                        .unwrap_or(false);
                    if !suppressed && projection.tokens > threshold {
                        self.compact_and_settle(
                            svc,
                            history,
                            sink,
                            CompactionTriggerKind::Auto,
                            &tool_defs,
                            projection,
                            &mut blocked_compaction_at,
                            &cancel,
                        )
                        .await;
                    }
                }
            }

            // 4a. LSP diagnostics injection (no-op seam; later phase).
            // Only after the first tool cycle (iteration > 0).

            // 4b. Steering injection (§1.2 step 4).
            if let Some(steering) = &self.steering {
                let steers = steering.take_all_for_delivery();
                if steers.iter().any(|steer| steer.sender.is_some()) {
                    self.work.end();
                }
                if !steers.is_empty() {
                    // Arrival order is kept, but each maximal run of operator
                    // messages or runtime items (`[task-completed]`,
                    // `[deadline]` frames) becomes its own user message, so
                    // operator words always open a message and start an
                    // exchange, while runtime frames never do.
                    let is_operator =
                        |e: &crate::steering::SteeringEntry| e.kind == crate::steering::InboxItemKind::Message;
                    let has_message = steers.iter().any(is_operator);
                    // A message cannot change work that is already running
                    // (§6.9): the model is shown what is, before it reads it.
                    let mut brief = self.live_task_brief().filter(|_| has_message);
                    for run in steers.chunk_by(|a, b| is_operator(a) == is_operator(b)) {
                        let brief = if is_operator(&run[0]) { brief.take() } else { None };
                        if run.iter().any(|e| !e.images.is_empty()) {
                            history.push(Message::new(Role::User, crate::steering::steering_blocks(run, brief)));
                            continue;
                        }
                        let text = run
                            .iter()
                            .map(|e| e.text.as_str())
                            .collect::<Vec<_>>()
                            .join("\n\n");
                        let text = match brief {
                            Some(brief) => format!("{brief}\n\n{text}"),
                            None => text,
                        };
                        history.push(Message::user(text));
                    }
                    // Runtime items (task completions, deadlines) are not
                    // operator steering; only messages are reported as such.
                    let message_ids: Vec<String> = steers
                        .iter()
                        .filter(|e| e.kind == crate::steering::InboxItemKind::Message)
                        .map(|e| e.id.clone())
                        .collect();
                    if !message_ids.is_empty() {
                        sink.emit(AgentEvent::SteeringDelivered { message_ids });
                    }
                }
            }

            // 4c. Main inbox injection (Stage 3 chunk A, `ask_main`).
            // Only the trusted main context drains the shared main FIFO — a
            // child/subagent shares the SAME `Arc<MessageBus>` (so its own
            // `ask_main`/`notify_user` calls land on it) but must never
            // consume the single main-context inbox itself; see
            // `crate::message` module docs and `stop::decide_stop`, which
            // enforces the matching half of this at the natural-stop check.
            // No TaskManager completion drain here — that is a separate,
            // later seam.
            if self.is_main_context {
                if let Some(bus) = &self.message_bus {
                    let drained = bus.take_main_for_delivery();
                    for item in &drained {
                        let task = item.task_id.as_deref().zip(self.task_manager.as_ref());
                        let task = task.and_then(|(id, manager)| manager.find_task(id));
                        if !task.is_some_and(|task| task.work().is_own()) {
                            self.work.end();
                        }
                        history.push(Message::user(item.injected_text()).with_origin(item.origin()));
                    }
                }
            }
            // 4d. Deferred-tools reminder (no-op seam; later phase).

            // 5. Tool definitions were wired before step 3.

            // 6. Build ChatRequest.
            let mut request = ChatRequest::new(self.model.clone(), history.clone())
                .with_max_tokens(self.request_max_tokens(history, &tool_defs))
                .with_effort(self.effort)
                .with_tools(tool_defs.clone());
            if let Some(sys) = self.effective_system() {
                request = request.with_system(sys);
            }

            // 7. Stream with retry arms.
            // For the overflow arm: if stream returns a context-overflow error and
            // compaction is configured, compact history and retry once.
            let mut overflow_retried = false;
            let stream_result = loop {
                let sr = stream_with_retries(
                    &*self.client,
                    &mut request,
                    &self.quarantine,
                    sink,
                    cancel.clone(),
                    &retry_cfg,
                    None,
                    &mut blocked_compaction_at,
                )
                .await;

                // Overflow compaction retry (matches C# one-shot compact-retry).
                if let Err(ref err) = sr {
                    if !overflow_retried
                        && !cancel.is_cancelled()
                        && is_context_overflow_error(err)
                    {
                        if let Some(svc) = &self.compaction_service {
                            let threshold = self.compaction_policy.token_threshold;
                            let (fp, overhead) = self.request_shape(&tool_defs);
                            let projection = self.occupancy.project(history, fp, overhead);
                            let suppressed = if threshold > 0 {
                                blocked_compaction_at
                                    .map(|b| projection.tokens <= b + threshold)
                                    .unwrap_or(false)
                            } else {
                                false
                            };

                            if !suppressed {
                                overflow_retried = true;
                                // On anything but success the overflow error
                                // surfaces; the suppression mark is updated.
                                let step = self
                                    .compact_and_settle(
                                        svc,
                                        history,
                                        sink,
                                        CompactionTriggerKind::Overflow,
                                        &tool_defs,
                                        projection,
                                        &mut blocked_compaction_at,
                                        &cancel,
                                    )
                                    .await;
                                if step == CompactStep::Compacted {
                                    // Rebuild request with compacted history and retry.
                                    request = ChatRequest::new(self.model.clone(), history.clone())
                                        .with_max_tokens(
                                            self.request_max_tokens(history, &tool_defs),
                                        )
                                        .with_effort(self.effort)
                                        .with_tools(tool_defs.clone());
                                    if let Some(sys) = self.effective_system() {
                                        request = request.with_system(sys);
                                    }
                                    continue; // retry with compacted history
                                }
                            }
                        }
                    }
                }
                break sr;
            };

            // §PRIVACY withhold-on-interrupt (streaming cancel path):
            // When stream_with_retries returns LlmError::Cancelled, partial text
            // has already been emitted to the sink but the accumulator is not
            // returned.  Emit the warning NOW — before propagating — so the sink
            // always sees the notice when a turn is interrupted mid-stream.
            if matches!(&stream_result, Err(coda_llm::LlmError::Cancelled)) {
                sink.emit(AgentEvent::Warning {
                    message: "[response withheld — turn was interrupted before it completed]"
                        .into(),
                });
                return Err(AgentError::Cancelled);
            }

            let mut acc = stream_result.map_err(|e| {
                // Normalise LlmError::Cancelled → AgentError::Cancelled so every
                // cancel-observing path (retry-loop top, select arm, or this spot)
                // returns the same variant.  A caller matching AgentError::Cancelled
                // would otherwise miss the streaming case where the token was seen
                // by stream_with_retries rather than the tool path (§CRITICAL 1c).
                match e {
                    coda_llm::LlmError::Cancelled => AgentError::Cancelled,
                    other => AgentError::Llm(other),
                }
            })?;

            // 8. Stamp correlation on tool_use blocks, then assemble assistant message.
            if !acc.tool_uses.is_empty() {
                activity = ToolActivity::new(); // fresh activity per tool batch
            }
            for block in &mut acc.tool_uses {
                if let Content::ToolUse { id, correlation, .. } = block {
                    *correlation = activity.for_call(id);
                }
            }

            // §3 strict block order: redacted-thinking → signed-thinking → text → tool_use.
            // (Unsigned thinking blocks are collected but filtered out here.)
            let mut assistant_content: Vec<Content> = Vec::new();
            for block in acc.redacted_thinking_blocks.drain(..) {
                assistant_content.push(block);
            }
            for block in acc.thinking_blocks.drain(..) {
                // Skip unsigned thinking blocks (§1.4: "skip unsigned, `:829`").
                if matches!(&block, Content::Thinking { signature: Some(_), .. }) {
                    assistant_content.push(block);
                }
            }

            // §PRIVACY withhold-on-interrupt: if the turn was interrupted before
            // the AgentResponse hook ran, the raw buffered text must NOT be
            // surfaced.  Replace it with a notice so history stays consistent.
            let text_to_store = if cancel.is_cancelled() && !acc.text.is_empty() {
                // Emit a warning so callers can observe the withholding.
                sink.emit(AgentEvent::Warning {
                    message: "[response withheld — turn was interrupted before it completed]"
                        .into(),
                });
                String::new()
            } else {
                acc.text.clone()
            };

            if !text_to_store.is_empty() {
                assistant_content.push(Content::Text(text_to_store.clone()));
            }
            for block in acc.tool_uses.drain(..) {
                assistant_content.push(block);
            }

            history.push(Message::new(Role::Assistant, assistant_content));

            // Anchor occupancy on this response's measured usage, with the
            // shape of the request that produced it (schema evictions during
            // streaming may have changed its tools).
            if let Some(usage) = &acc.usage {
                let fp = request_fingerprint(
                    &request.model,
                    request.system.as_deref(),
                    &request.tools,
                );
                self.occupancy.record(history, fp, usage);
            }

            // §8 item 28: persist after assistant turn commit (seam; no-op here).

            // 9. AgentResponse hook (fires after the text is settled, before the
            //    stop-decision ladder).  Only fires on non-interrupted, tool-free
            //    turns — the response is only final when the model stopped naturally
            //    and there are no pending tool calls.
            //    Fail-open: a broken or timed-out hook leaves the response unchanged.
            let _ = _pending_hook_tasks; // reserved for future hook background tasks

            // 10. Stop decision vs. tool execution.
            // Drive off PRESENCE of tool calls, not stop_reason (§8 item 2).
            let tool_uses_in_history: Vec<Content> = history
                .last()
                .iter()
                .flat_map(|m| m.content.iter())
                .filter(|b| matches!(b, Content::ToolUse { .. }))
                .cloned()
                .collect();

            if tool_uses_in_history.is_empty() {
                // AgentResponse hook: fires for completed text turns only.
                if !cancel.is_cancelled() {
                    if let Some(hr) = &self.hook_runner {
                        if hr.has_agent_response {
                            let original_text = last_assistant_text(history);
                            let ar = hr
                                .run_agent_response(
                                    &original_text,
                                    acc.stop_reason.as_deref(),
                                    cancel.clone(),
                                )
                                .await;
                            // Apply mutation: modifiedResponse enters history; displayContent is
                            // what the user sees. C# priority: displayContent ?? modifiedResponse.
                            let has_change = ar.modified_response.is_some()
                                || ar.display_content.is_some();
                            if has_change {
                                if let Some(ref mr) = ar.modified_response {
                                    replace_last_assistant_text(history, mr);
                                }
                                let display = ar
                                    .display_content
                                    .clone()
                                    .or_else(|| ar.modified_response.clone())
                                    .unwrap_or_default();
                                sink.emit(AgentEvent::ResponseRewritten {
                                    hook_command: ar
                                        .by_hook_command
                                        .clone()
                                        .unwrap_or_default(),
                                    original_response: original_text,
                                    display_content: display,
                                    modified_response: ar.modified_response.clone(),
                                });
                            }
                        }
                    }
                }

                // No tool calls → stop-decision ladder (§1.5).
                let recent_text = last_assistant_text(history);

                // A turn that called no tool is a monologue. The detector needs
                // to see it: three in a row is an agent talking rather than
                // working, and is one of the shapes that would otherwise loop
                // forever without a budget to catch it.
                if let Some(supervisor) = goal.as_ref() {
                    supervisor.stuck().observe_monologue();
                }

                // Tell the supervisor what this turn achieved, before it
                // decides anything. Progress is measured from work actually
                // done — todos finished, files changed — so a turn that only
                // produced prose is correctly seen as standing still.
                if let Some(supervisor) = goal.as_mut() {
                    let (open, completed) = match self.todos.as_deref() {
                        Some(store) => {
                            let items = store.items();
                            let open: Vec<String> = items
                                .iter()
                                .filter(|t| t.status != crate::todos::TodoStatus::Completed)
                                .map(|t| t.content.clone())
                                .collect();
                            let completed = items
                                .iter()
                                .filter(|t| t.status == crate::todos::TodoStatus::Completed)
                                .count();
                            (open, completed)
                        }
                        None => (Vec::new(), 0),
                    };
                    supervisor.record_progress(open, completed, files_changed);
                }

                let action = decide_stop(
                    acc.stop_reason.as_deref(),
                    &recent_text,
                    &mut goal,
                    &mut stop_continuations,
                    self.steering.as_deref(),
                    // Stage 3 chunk A: only a MAIN-context run checks the
                    // shared main inbox here — see `decide_stop`'s doc
                    // comment for why a child must never receive it.
                    if self.is_main_context { self.message_bus.as_deref() } else { None },
                    sink,
                    cancel.clone(),
                    self.user_question.as_deref(),
                )
                .await
                .map_err(|_| AgentError::Cancelled)?;

                match action {
                    StopAction::Continue { nudge } => {
                        if !nudge.is_empty() {
                            history.push(Message::user(nudge));
                        }
                        continue;
                    }
                    StopAction::Stop => {
                        // A parking agent with live tasks of its own does not
                        // end here: it waits (no model calls) for the next
                        // inbox item and runs another turn.
                        if let Some(parker) = self.parker() {
                            let steps_used = self.steps_offset + iteration + 1;
                            match parker
                                .at_natural_stop(&mut park_state, history, steps_used, &cancel)
                                .await?
                            {
                                park::ParkOutcome::Resume => continue,
                                park::ParkOutcome::Finish => {}
                            }
                        }
                        // Emit Stop + optional LimitReached.
                        sink.emit(AgentEvent::Stop {
                            stop_reason: acc.stop_reason.clone(),
                        });
                        if acc.stop_reason.as_deref() == Some("max_tokens") {
                            sink.emit(AgentEvent::LimitReached {
                                kind: "max_tokens".into(),
                                message: "The response was truncated (max_tokens reached).".into(),
                            });
                        }
                        return Ok(goal_status(&goal));
                    }
                }
            } else {
                // Tool calls present → run them serially (§1.6).
                let batch_ctx = BatchContext {
                    tools: &*self.tools,
                    permission_prompt: &*self.permission_prompt,
                    permission_mode: self.permission_mode,
                    permission_mode_state: self.permission_mode_state.as_deref(),
                    steering: self.steering.as_deref(),
                    working_directory: &self.working_directory,
                    granted_directories: self.granted_directories.as_ref(),
                    readable_directories: self.readable_directories.as_ref(),
                    tool_max_duration: self.tool_max_duration,
                    tool_progress_interval: self.tool_progress_interval,
                    // Service handles forwarded into every ToolContext (CRITICAL 1).
                    todos: self.todos.clone(),
                    tool_user_question: self.tool_user_question.clone(),
                    plan_approver: self.plan_approver.clone(),
                    lsp_manager: self.lsp_manager.clone(),
                    task_manager: self.task_manager.clone(),
                    schedule_store: self.schedule_store.clone(),
                    caller_task_id: self.caller_task_id.clone(),
                    schedule_origin: self.schedule_origin.clone(),
                    subagent_factory: self.subagent_factory.clone(),
                    message_bus: self.message_bus.clone(),
                    is_main_context: self.is_main_context,
                    work: self.work.clone(),
                };

                let ToolBatchResult { result_blocks, abort_reason, control_abort } =
                    run_tools(&tool_uses_in_history, &activity, sink, &batch_ctx, cancel.clone())
                        .await?;

                // Feed the autonomy supervisor what just happened. The stuck
                // detector needs each call paired with its result to recognise
                // a loop, and the file counter is the progress signal that
                // distinguishes a slow run from a stalled one.
                if let Some(supervisor) = goal.as_ref() {
                    let stuck = supervisor.stuck();
                    // The reasoning that accompanied this batch. Part of the
                    // detector's notion of "the same action": two calls made
                    // for genuinely different reasons are not a repeat.
                    let thought = last_assistant_text(history);
                    for (use_block, result_block) in
                        tool_uses_in_history.iter().zip(result_blocks.iter())
                    {
                        let (Content::ToolUse { name, input_json, .. },
                             Content::ToolResult { content, is_error, .. }) =
                            (use_block, result_block)
                        else {
                            continue;
                        };
                        if !*is_error && is_file_mutation(name) {
                            files_changed = files_changed.saturating_add(1);
                        }
                        stuck.observe(
                            crate::autonomy::StuckObservation::new(
                                name,
                                input_json,
                                content,
                                *is_error,
                            )
                            .with_thought(thought.clone()),
                        );
                    }
                }

                history.push(Message::new(Role::User, result_blocks));
                if cancel.is_cancelled() {
                    return Err(AgentError::Cancelled);
                }

                // The autonomy gate, on the path that actually loops.
                //
                // Everything below `decide_stop` runs only when a turn calls no
                // tools. An agent that calls a tool every turn never gets there,
                // and `max_iterations` is disabled for goal runs, so without
                // this check such a run is bounded by nothing at all — not the
                // budget, not the stuck detector, not the corrective nudge.
                if let Some(supervisor) = goal.as_mut() {
                    match supervisor.check_mid_turn() {
                        crate::autonomy::MidTurn::Continue => {}
                        crate::autonomy::MidTurn::Nudge(correction) => {
                            history.push(Message::user(correction));
                        }
                        crate::autonomy::MidTurn::Stop { outcome, report } => {
                            sink.emit(AgentEvent::Stop {
                                stop_reason: Some(outcome.as_str().to_owned()),
                            });
                            sink.emit(AgentEvent::LimitReached {
                                kind: format!("goal.{}", outcome.as_str()),
                                message: report,
                            });
                            return Ok(goal_status(&goal));
                        }
                    }
                }

                // §8 item 28: persist after tool results (seam; no-op here).

                // A typed terminal control signal from a tool. The batch's
                // result blocks are already in history (so the conversation
                // stays valid), but the loop stops here: no follow-up model
                // request is issued, and the caller receives a typed error
                // rather than a completion it could mistake for success.
                if let Some(reason) = control_abort {
                    sink.emit(AgentEvent::Stop { stop_reason: Some("aborted".into()) });
                    sink.emit(AgentEvent::LimitReached {
                        kind: "aborted".into(),
                        message: format!("The run stopped: {reason}"),
                    });
                    return Err(AgentError::Aborted { reason });
                }

                if let Some(reason) = abort_reason {
                    // PreToolUse hook returned continue:false (§1.5).
                    sink.emit(AgentEvent::Stop {
                        stop_reason: Some("hook_abort".into()),
                    });
                    sink.emit(AgentEvent::LimitReached {
                        kind: "hook_abort".into(),
                        message: format!("A hook stopped the run: {reason}"),
                    });
                    return Ok(goal_status(&goal));
                }
                // Loop continues for the next sampling iteration.
            }
        }

        // Non-goal path only: max_iterations hit (§8 item 25).
        history.push(Message::assistant(
            "(stopped: reached the maximum tool iterations)",
        ));
        sink.emit(AgentEvent::LimitReached {
            kind: "max_tool_iterations".into(),
            message: format!(
                "Reached the maximum of {} tool iterations.",
                self.max_iterations
            ),
        });
        Ok(goal_status(&goal))
    }
}

/// Tools whose success means a file actually changed on disk.
///
/// Used only as a progress signal, so a conservative list is fine: a mutation
/// this misses simply is not counted as progress, and the other signals still
/// apply.
fn is_file_mutation(tool_name: &str) -> bool {
    matches!(tool_name, "edit_file" | "write_file" | "notebook_edit")
}

fn goal_status(goal: &Option<AutonomySupervisor>) -> GoalStatus {    goal.as_ref().map(|g| g.status()).unwrap_or_else(GoalStatus::none)
}

/// Replace the `Text` block in the last assistant message with `new_text`.
/// Matches C# `ReplaceLastAssistantText`.
fn replace_last_assistant_text(history: &mut Vec<coda_llm::Message>, new_text: &str) {
    if let Some(last) = history.last_mut() {
        if last.role == coda_llm::Role::Assistant {
            let mut found = false;
            for block in &mut last.content {
                if let coda_llm::Content::Text(t) = block {
                    *t = new_text.to_owned();
                    found = true;
                    break;
                }
            }
            // If no Text block yet, add one.
            if !found {
                last.content.push(coda_llm::Content::Text(new_text.to_owned()));
            }
        }
    }
}

/// How [`compact_history`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompactStep {
    /// The history was replaced.
    Compacted,
    /// Nothing to compact, or a `PreCompact` hook cancelled it.
    Declined,
    /// The compaction ran and failed; retrying at once would fail the same way.
    Failed,
    /// The compaction was cancelled; it says nothing about a later attempt.
    Cancelled,
}

/// One automatic compaction: what runs it and why it was started.
struct CompactionCall<'a> {
    svc: &'a CompactionService,
    hook_runner: Option<&'a crate::hooks::HookRunner>,
    tracker: &'a OccupancyTracker,
    trigger: CompactionTriggerKind,
    limits: CompactionLimits,
    threshold: usize,
    /// The projection that started it.
    projection: Projection,
}

/// Runs compaction on `history` in-place: fires PreCompact hook (if configured),
/// calls the compaction service, and fires PostCompact hook (if configured).
///
/// Every outcome except a hook cancel (which keeps its own
/// `CompactionCancelled` event) is recorded in diagnostics and emitted as
/// [`AgentEvent::Compaction`]. The original history is preserved intact
/// unless the outcome is `Compacted` — no silent data loss.
async fn compact_history(
    call: CompactionCall<'_>,
    history: &mut Vec<Message>,
    sink: &dyn AgentSink,
    cancel: CancellationToken,
) -> CompactStep {
    let CompactionCall { svc, hook_runner, tracker, trigger, limits, threshold, projection } = call;
    // Pre-compact hook.
    let instructions_override = if let Some(hr) = hook_runner {
        if hr.has_pre_compact {
            let pre = hr
                .run_pre_compact(
                    trigger.as_str(),
                    TokenEstimator::estimate(history),
                    history.len(),
                    None,
                    cancel.clone(),
                )
                .await;
            if pre.cancel {
                sink.emit(AgentEvent::CompactionCancelled {
                    hook_command: pre.by_hook_command.unwrap_or_default(),
                    trigger: trigger.as_str().to_owned(),
                });
                return CompactStep::Declined;
            }
            pre.instructions_override
        } else {
            None
        }
    } else {
        None
    };

    let tokens_before = TokenEstimator::estimate(history);
    let mut outcome = svc
        .compact(
            CompactionRequest {
                history,
                instructions_override: instructions_override.as_deref(),
                trigger,
                limits,
            },
            cancel.clone(),
        )
        .await;

    let report = outcome.report_mut();
    report.threshold = Some(threshold as u64);
    report.estimated_tokens = projection.tokens as u64;
    report.measured_tokens = projection.measured.map(|m| m as u64);
    report.record_diagnostics();
    sink.emit(AgentEvent::Compaction { report: report.clone() });

    let summary = match outcome {
        CompactionOutcome::Compacted { history: new_history, summary, .. } => {
            *history = new_history;
            tracker.invalidate();
            summary
        }
        // History is unchanged on every other outcome.
        CompactionOutcome::NotCompacted { .. } => return CompactStep::Declined,
        CompactionOutcome::Failed { .. } => return CompactStep::Failed,
        CompactionOutcome::Cancelled { .. } => return CompactStep::Cancelled,
    };

    // Post-compact hook.
    if let Some(hr) = hook_runner {
        if hr.has_post_compact {
            let post = hr
                .run_post_compact(
                    tokens_before,
                    TokenEstimator::estimate(history),
                    history.len(),
                    &summary,
                    cancel.clone(),
                )
                .await;
            if let Some(ctx) = post.additional_context {
                history.push(post_compact_message(&ctx));
                sink.emit(AgentEvent::PostCompactContextInjected { context: ctx });
            }
        }
    }

    CompactStep::Compacted
}

/// The user message carrying PostCompact hook context, framed so the tail
/// selection treats it as a runtime injection rather than an exchange start.
fn post_compact_message(context: &str) -> Message {
    Message::user(format!("[post-compact-context]\n{context}"))
}

/// Output tokens a loop requests per response when its host does not resolve
/// a model-aware budget (see [`output_budget::resolve_max_output_tokens`]).
pub const DEFAULT_MAX_TOKENS: u32 = output_budget::FALLBACK_MAX_OUTPUT_TOKENS;

/// Builder for [`AgentLoop`].
///
/// Only `client`, `permission_prompt`, and `tools` are mandatory; everything
/// else has a sensible default.  The builder compiles to nothing at runtime —
/// it is a pure constructor pattern.
pub struct AgentLoopBuilder {
    client: Arc<dyn coda_llm::LlmClient>,
    permission_prompt: Arc<dyn PermissionPrompt>,
    tools: Arc<ToolRegistry>,
    quarantine: Arc<ToolQuarantine>,
    permission_mode: PermissionMode,
    permission_mode_state: Option<Arc<PermissionModeState>>,
    steering: Option<Arc<SteeringInbox>>,
    user_question: Option<Arc<dyn UserQuestionPrompt>>,
    hook_runner: Option<Arc<crate::hooks::HookRunner>>,
    compaction_service: Option<Arc<CompactionService>>,
    compaction_policy: CompactionPolicy,
    occupancy: Arc<OccupancyTracker>,
    // Service handles for ToolContext (see AgentLoop fields for WHY).
    todos: Option<Arc<TodoStore>>,
    tool_user_question: Option<Arc<dyn UserQuestion>>,
    plan_approver: Option<Arc<dyn PlanApprover>>,
    lsp_manager: Option<Arc<LspServerManager>>,
    task_manager: Option<Arc<TaskManager>>,
    schedule_store: Option<Arc<ScheduledTaskStore>>,
    caller_task_id: Option<String>,
    schedule_origin: Option<ScheduleOrigin>,
    subagent_factory: Option<Arc<dyn SubagentFactory>>,
    message_bus: Option<Arc<crate::message::MessageBus>>,
    is_main_context: bool,
    work: OwnWork,
    park_policy: Option<park::ParkPolicy>,
    steps_offset: usize,
    start_parked: bool,
    model: String,
    system_prompt: Option<String>,
    system_context: Option<crate::system_context::SystemContextHandle>,
    live_instructions: Option<LiveInstructions>,
    max_tokens: u32,
    context_window: Option<usize>,
    max_iterations: usize,
    effort: Option<Effort>,
    working_directory: String,
    granted_directories: Option<std::collections::HashSet<String>>,
    readable_directories: Option<std::collections::HashSet<String>>,
    tool_max_duration: Option<Duration>,
    tool_progress_interval: Duration,
    max_transport_retries: Option<u32>,
    max_schema_evictions: u32,
    max_stop_continuations: u32,
    outage_policy: Option<SharedOutagePolicy>,
}

impl AgentLoopBuilder {
    pub fn new(
        client: Arc<dyn coda_llm::LlmClient>,
        permission_prompt: Arc<dyn PermissionPrompt>,
        tools: Arc<ToolRegistry>,
    ) -> Self {
        Self {
            client,
            permission_prompt,
            tools,
            quarantine: Arc::new(ToolQuarantine::new()),
            permission_mode: PermissionMode::Default,
            permission_mode_state: None,
            steering: None,
            user_question: None,
            hook_runner: None,
            compaction_service: None,
            compaction_policy: CompactionPolicy::default(),
            occupancy: Arc::new(OccupancyTracker::new()),
            todos: None,
            tool_user_question: None,
            plan_approver: None,
            lsp_manager: None,
            task_manager: None,
            schedule_store: None,
            caller_task_id: None,
            schedule_origin: None,
            subagent_factory: None,
            message_bus: None,
            is_main_context: false,
            work: OwnWork::default(),
            park_policy: None,
            steps_offset: 0,
            start_parked: false,
            model: "claude-opus-4-5".into(),
            system_prompt: None,
            system_context: None,
            live_instructions: None,
            max_tokens: DEFAULT_MAX_TOKENS,
            context_window: None,
            max_iterations: 500,
            effort: None,
            working_directory: String::new(),
            granted_directories: None,
            readable_directories: None,
            tool_max_duration: Some(Duration::from_secs(30 * 60)),
            tool_progress_interval: Duration::from_secs(15),
            max_transport_retries: None,
            max_schema_evictions: 3,
            max_stop_continuations: 3,
            outage_policy: None,
        }
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    pub fn with_compaction_service(mut self, svc: Arc<CompactionService>) -> Self {
        self.compaction_service = Some(svc);
        self
    }

    pub fn with_compaction_policy(mut self, policy: CompactionPolicy) -> Self {
        self.compaction_policy = policy;
        self
    }

    /// Shares an occupancy anchor across loops of one session, so the
    /// compaction trigger keeps the provider's measured usage between turns.
    pub fn with_occupancy_tracker(mut self, tracker: Arc<OccupancyTracker>) -> Self {
        self.occupancy = tracker;
        self
    }

    pub fn with_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = Some(prompt.into());
        self
    }

    /// Adds what `instructions` returns to the system prompt of each request, before the context of
    /// [`Self::with_system_context`].
    pub fn with_live_instructions(mut self, instructions: LiveInstructions) -> Self {
        self.live_instructions = Some(instructions);
        self
    }

    /// Appends the session's host-provided context to every request's system
    /// prompt. The handle is read per request, so changes apply live.
    pub fn with_system_context(mut self, context: crate::system_context::SystemContextHandle) -> Self {
        self.system_context = Some(context);
        self
    }

    pub fn with_max_tokens(mut self, n: u32) -> Self {
        self.max_tokens = n;
        self
    }

    /// The model's context window, so a request whose prompt nearly fills it
    /// asks for a smaller reply instead of being rejected.
    pub fn with_context_window(mut self, window: Option<usize>) -> Self {
        self.context_window = window;
        self
    }

    /// Applies a resolved per-model budget: `max_tokens` and context window.
    pub fn with_model_budget(self, budget: output_budget::ModelBudget) -> Self {
        self.with_max_tokens(budget.max_tokens).with_context_window(budget.context_window)
    }

    /// Overrides the default 500-iteration per-turn runaway-loop backstop.
    pub fn with_max_iterations(mut self, n: usize) -> Self {
        self.max_iterations = n;
        self
    }

    /// Share the outage-retry policy with this run's subagents.
    ///
    /// The run publishes the policy it selected (goal or interactive) to this
    /// handle, and a subagent host holding the same handle reads it. Without
    /// the sharing a subagent inside an unattended goal run would give up after
    /// fifteen minutes, failing its branch at the one moment waiting would have
    /// worked.
    pub fn with_outage_policy(mut self, policy: SharedOutagePolicy) -> Self {
        self.outage_policy = Some(policy);
        self
    }

    pub fn with_effort(mut self, effort: Option<Effort>) -> Self {
        self.effort = effort;
        self
    }

    /// Extra roots the read-only file tools may read beyond the working
    /// directory (e.g. the directories of loaded plugins, whose skills read
    /// sibling files). Write tools never see them.
    pub fn with_readable_directories(mut self, dirs: std::collections::HashSet<String>) -> Self {
        self.readable_directories = if dirs.is_empty() { None } else { Some(dirs) };
        self
    }

    pub fn with_working_directory(mut self, dir: impl Into<String>) -> Self {
        self.working_directory = dir.into();
        self
    }

    pub fn with_permission_mode(mut self, mode: PermissionMode) -> Self {
        self.permission_mode = mode;
        self
    }

    pub fn with_permission_mode_state(mut self, state: Arc<PermissionModeState>) -> Self {
        self.permission_mode_state = Some(state);
        self
    }

    pub fn with_quarantine(mut self, q: Arc<ToolQuarantine>) -> Self {
        self.quarantine = q;
        self
    }

    pub fn with_steering(mut self, s: Arc<SteeringInbox>) -> Self {
        self.steering = Some(s);
        self
    }

    pub fn with_user_question(mut self, uq: Arc<dyn UserQuestionPrompt>) -> Self {
        self.user_question = Some(uq);
        self
    }

    pub fn with_tool_max_duration(mut self, d: Option<Duration>) -> Self {
        self.tool_max_duration = d;
        self
    }

    pub fn with_max_transport_retries(mut self, n: u32) -> Self {
        self.max_transport_retries = Some(n);
        self
    }

    pub fn with_max_schema_evictions(mut self, n: u32) -> Self {
        self.max_schema_evictions = n;
        self
    }

    pub fn with_hook_runner(mut self, hr: Arc<crate::hooks::HookRunner>) -> Self {
        self.hook_runner = Some(hr);
        self
    }

    // ── Service handle injectors (wired into ToolContext via BatchContext) ────

    pub fn with_todos(mut self, todos: Arc<TodoStore>) -> Self {
        self.todos = Some(todos);
        self
    }

    /// Multiple-choice question seam for the `ask_user_question` tool.
    /// Distinct from `with_user_question`, which is for goal-escalation prompts.
    pub fn with_tool_user_question(mut self, uq: Arc<dyn UserQuestion>) -> Self {
        self.tool_user_question = Some(uq);
        self
    }

    pub fn with_plan_approver(mut self, pa: Arc<dyn PlanApprover>) -> Self {
        self.plan_approver = Some(pa);
        self
    }

    pub fn with_lsp_manager(mut self, mgr: Arc<LspServerManager>) -> Self {
        self.lsp_manager = Some(mgr);
        self
    }

    pub fn with_task_manager(mut self, mgr: Arc<TaskManager>) -> Self {
        self.task_manager = Some(mgr);
        self
    }

    pub fn with_schedule_store(mut self, store: Arc<ScheduledTaskStore>) -> Self {
        self.schedule_store = Some(store);
        self
    }

    pub fn with_caller_task_id(mut self, task_id: impl Into<String>) -> Self {
        self.caller_task_id = Some(task_id.into());
        self
    }

    /// Stamp this run's scheduled provenance.
    ///
    /// Only the trusted subagent host / schedule runner call this; the value
    /// reaches tools read-only through `ToolContext::schedule_origin` and is
    /// never derived from model input.
    pub fn with_schedule_origin(mut self, origin: ScheduleOrigin) -> Self {
        self.schedule_origin = Some(origin);
        self
    }

    pub fn with_subagent_factory(mut self, factory: Arc<dyn SubagentFactory>) -> Self {
        self.subagent_factory = Some(factory);
        self
    }

    /// Wire the engine-owned user-notification bus so `notify_user` is
    /// available to this run. Shared clones (main loop, subagent host,
    /// scheduled runs) must all receive the **same** `Arc` — see
    /// `crate::message` module docs.
    pub fn with_message_bus(mut self, bus: Arc<crate::message::MessageBus>) -> Self {
        self.message_bus = Some(bus);
        self
    }

    /// Mark this build as the trusted top-level (main) conversation loop.
    /// Only the top-level agent-construction path may call this — a
    /// subagent host or scheduled-run builder must never set it.
    pub fn with_main_context(mut self) -> Self {
        self.is_main_context = true;
        self
    }

    /// Whose work this run does. Without it the run is nobody's own work.
    pub fn with_work(mut self, work: OwnWork) -> Self {
        self.work = work;
        self
    }

    /// Park instead of ending the run while this agent's own tasks are still
    /// running (see [`park`]). Needs a task manager; without one it is inert.
    pub fn with_park_policy(mut self, policy: park::ParkPolicy) -> Self {
        self.park_policy = Some(policy);
        self
    }

    /// Steps already used by the run this one continues (a restored
    /// subagent): they count toward `max_iterations`.
    pub fn with_steps_offset(mut self, steps: usize) -> Self {
        self.steps_offset = steps;
        self
    }

    /// Begin parked: before the first model call, wait as at a natural stop
    /// (a subagent restored while parked). Needs a park policy.
    pub fn with_start_parked(mut self, on: bool) -> Self {
        self.start_parked = on;
        self
    }

    pub fn build(self) -> AgentLoop {
        AgentLoop {
            client: self.client,
            permission_prompt: self.permission_prompt,
            tools: self.tools,
            quarantine: self.quarantine,
            permission_mode: self.permission_mode,
            permission_mode_state: self.permission_mode_state,
            steering: self.steering,
            user_question: self.user_question,
            hook_runner: self.hook_runner,
            compaction_service: self.compaction_service,
            compaction_policy: self.compaction_policy,
            occupancy: self.occupancy,
            todos: self.todos,
            tool_user_question: self.tool_user_question,
            plan_approver: self.plan_approver,
            lsp_manager: self.lsp_manager,
            task_manager: self.task_manager,
            schedule_store: self.schedule_store,
            caller_task_id: self.caller_task_id,
            schedule_origin: self.schedule_origin,
            subagent_factory: self.subagent_factory,
            message_bus: self.message_bus,
            is_main_context: self.is_main_context,
            work: self.work,
            park_policy: self.park_policy,
            steps_offset: self.steps_offset,
            start_parked: self.start_parked,
            model: self.model,
            system_prompt: self.system_prompt,
            system_context: self.system_context,
            live_instructions: self.live_instructions,
            max_tokens: self.max_tokens,
            context_window: self.context_window,
            max_iterations: self.max_iterations,
            effort: self.effort,
            working_directory: self.working_directory,
            granted_directories: self.granted_directories,
            readable_directories: self.readable_directories,
            tool_max_duration: self.tool_max_duration,
            tool_progress_interval: self.tool_progress_interval,
            max_transport_retries: self.max_transport_retries,
            max_schema_evictions: self.max_schema_evictions,
            max_stop_continuations: self.max_stop_continuations,
            outage_policy: self.outage_policy,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use coda_llm::anthropic::StreamEvent;
    use coda_llm::{Content, Correlation, LlmError, Message, Role, Usage};
    use coda_proto::events::ToolCallStatus;
    use tokio_util::sync::CancellationToken;

    use crate::events::{AgentEvent, CollectingSink, NullSink};
    use crate::permission::PermissionPrompt;
    use crate::tool::{ToolContext, ToolOutcome, ToolRegistry, ToolResult};

    // ── Mock LLM client ─────────────────────────────────────────────────────

    struct MockLlmClient {
        /// Each call to `stream` pops the next scripted sequence.
        sequences: Mutex<VecDeque<Vec<Result<StreamEvent, LlmError>>>>,
        requests: Mutex<Vec<ChatRequest>>,
        refuses_images: std::sync::atomic::AtomicBool,
    }

    impl MockLlmClient {
        fn new(sequences: Vec<Vec<Result<StreamEvent, LlmError>>>) -> Arc<Self> {
            Arc::new(Self {
                sequences: Mutex::new(sequences.into_iter().collect()),
                requests: Mutex::new(Vec::new()),
                refuses_images: std::sync::atomic::AtomicBool::new(false),
            })
        }
    }

    #[async_trait]
    impl coda_llm::LlmClient for MockLlmClient {
        fn provider_id(&self) -> &str {
            "mock"
        }
        fn accepts_image_input(&self, _model: &str) -> bool {
            !self.refuses_images.load(std::sync::atomic::Ordering::SeqCst)
        }
        async fn stream(&self, request: ChatRequest) -> Result<coda_llm::ResponseStream, LlmError> {
            self.requests.lock().unwrap().push(request);
            let events = self
                .sequences
                .lock()
                .unwrap()
                .pop_front()
                .expect("MockLlmClient ran out of scripted sequences");
            let (tx, rx) = tokio::sync::mpsc::channel(64);
            tokio::spawn(async move {
                for ev in events {
                    let _ = tx.send(ev).await;
                }
            });
            Ok(coda_llm::ResponseStream::new(rx))
        }
    }

    // ── Mock Tool ───────────────────────────────────────────────────────────

    struct MockTool {
        tool_name: &'static str,
        read_only: bool,
        results: Mutex<VecDeque<ToolResult>>,
        /// Records (call_index, name) when a tool is executed.
        call_log: Arc<Mutex<Vec<String>>>,
        /// Optional delay to simulate slow tools.
        delay: Option<Duration>,
    }

    impl MockTool {
        fn new(name: &'static str, read_only: bool, log: Arc<Mutex<Vec<String>>>) -> Arc<Self> {
            Arc::new(Self {
                tool_name: name,
                read_only,
                results: Mutex::new(VecDeque::new()),
                call_log: log,
                delay: None,
            })
        }

        #[allow(dead_code)]
        fn with_result(self: Arc<Self>, result: ToolResult) -> Arc<Self> {
            self.results.lock().unwrap().push_back(result);
            self
        }

        fn with_delay(mut self: Arc<Self>, d: Duration) -> Arc<Self> {
            Arc::get_mut(&mut self).unwrap().delay = Some(d);
            self
        }
    }

    #[async_trait]
    impl crate::tool::Tool for MockTool {
        fn name(&self) -> &str {
            self.tool_name
        }
        fn description(&self) -> &str {
            self.tool_name
        }
        fn input_schema_json(&self) -> &str {
            "{}"
        }
        fn is_read_only(&self) -> bool {
            self.read_only
        }
        async fn execute(
            &self,
            _input: &serde_json::Value,
            _ctx: &ToolContext,
            cancel: CancellationToken,
        ) -> ToolOutcome {
            self.call_log.lock().unwrap().push(self.tool_name.to_owned());
            if let Some(d) = self.delay {
                tokio::select! {
                    _ = tokio::time::sleep(d) => {}
                    _ = cancel.cancelled() => {
                        return ToolResult::error("cancelled by token");
                    }
                }
            }
            self.results
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| ToolResult::ok("ok"))
        }
    }

    // ── Helpers ─────────────────────────────────────────────────────────────

    /// Coerce `Arc<T: Tool>` to `Arc<dyn Tool>` to satisfy `ToolRegistry::new`.
    fn dyn_tool(t: Arc<impl crate::tool::Tool + 'static>) -> Arc<dyn crate::tool::Tool> { t }

    /// A permission prompt that always allows.
    struct AllowAll;
    #[async_trait]
    impl PermissionPrompt for AllowAll {
        async fn request(
            &self,
            _: &dyn crate::tool::Tool,
            _: &str,
            _: CancellationToken,
        ) -> bool {
            true
        }
    }

    /// A permission prompt that denies the named tool(s), allows the rest.
    struct DenyNamed(Vec<&'static str>);
    #[async_trait]
    impl PermissionPrompt for DenyNamed {
        async fn request(
            &self,
            tool: &dyn crate::tool::Tool,
            _: &str,
            _: CancellationToken,
        ) -> bool {
            !self.0.contains(&tool.name())
        }
    }

    fn done() -> StreamEvent {
        StreamEvent::Done {
            stop_reason: Some("end_turn".into()),
            usage: Usage { input_tokens: 10, output_tokens: 5, ..Usage::ZERO },
        }
    }

    fn done_max_tokens() -> StreamEvent {
        StreamEvent::Done {
            stop_reason: Some("max_tokens".into()),
            usage: Usage::ZERO,
        }
    }

    fn tool_use_event(id: &str, name: &str) -> StreamEvent {
        StreamEvent::ToolUse(Content::ToolUse {
            id: id.into(),
            name: name.into(),
            input_json: "{}".into(),
            correlation: Correlation::default(),
        })
    }

    fn make_loop(
        client: Arc<dyn coda_llm::LlmClient>,
        permission_prompt: Arc<dyn PermissionPrompt>,
        tools: Arc<ToolRegistry>,
    ) -> AgentLoop {
        AgentLoopBuilder::new(client, permission_prompt, tools)
            .with_max_iterations(20)
            .with_tool_max_duration(None)
            .build()
    }

    fn assert_complete_tool_exchanges(messages: &[Message]) {
        for (index, message) in messages.iter().enumerate() {
            let mut expected: Vec<_> = message
                .tool_uses()
                .filter_map(|block| match block {
                    Content::ToolUse { id, .. } => Some(id.as_str()),
                    _ => None,
                })
                .collect();
            if expected.is_empty() {
                continue;
            }
            let next = messages
                .get(index + 1)
                .expect("tool calls need a following result message");
            assert_eq!(next.role, Role::User);
            let mut actual: Vec<_> = next
                .content
                .iter()
                .filter_map(|block| match block {
                    Content::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
                    _ => None,
                })
                .collect();
            expected.sort_unstable();
            actual.sort_unstable();
            assert_eq!(actual, expected, "unpaired tool calls in message {index}");
        }
    }

    // ── §8 item 1: tools execute serially ───────────────────────────────────

    #[tokio::test]
    async fn tools_execute_serially_in_requested_order() {
        let log = Arc::new(Mutex::new(Vec::new()));

        // Script: one turn with two tool calls, then a final text-only turn.
        let client = MockLlmClient::new(vec![
            vec![
                Ok(tool_use_event("t1", "tool_a")),
                Ok(tool_use_event("t2", "tool_b")),
                Ok(done()),
            ],
            vec![Ok(StreamEvent::TextDelta("done".into())), Ok(done())],
        ]);

        let tools = Arc::new(ToolRegistry::new([
            dyn_tool(MockTool::new("tool_a", true, log.clone())),
            dyn_tool(MockTool::new("tool_b", true, log.clone())),
        ]));

        let agent = make_loop(client, Arc::new(AllowAll), tools);
        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();

        let order = log.lock().unwrap().clone();
        assert_eq!(order, vec!["tool_a", "tool_b"], "tools must run in requested order");
    }

    // ── §8 item 2: loop drives off tool-call presence ───────────────────────

    #[tokio::test]
    async fn loop_continues_on_tool_calls_regardless_of_stop_reason() {
        let log = Arc::new(Mutex::new(Vec::new()));

        // Iteration 0: has tool_use + stop_reason="end_turn" (not "tool_use").
        // Iteration 1: no tool calls → natural stop.
        let client = MockLlmClient::new(vec![
            vec![
                Ok(tool_use_event("t1", "tool_a")),
                // stop_reason = "end_turn" (NOT "tool_use") — loop must still execute tools.
                Ok(StreamEvent::Done {
                    stop_reason: Some("end_turn".into()),
                    usage: Usage::ZERO,
                }),
            ],
            vec![Ok(StreamEvent::TextDelta("all done".into())), Ok(done())],
        ]);

        let tools = Arc::new(ToolRegistry::new([dyn_tool(MockTool::new("tool_a", true, log.clone()))]));
        let agent = make_loop(client, Arc::new(AllowAll), tools);
        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();

        assert_eq!(log.lock().unwrap().clone(), vec!["tool_a"], "tool must execute despite end_turn stop_reason");
    }

    // ── §8 item 3: assistant block order ────────────────────────────────────

    #[tokio::test]
    async fn assistant_block_order_redacted_signed_text_tool() {
        let signed = Content::Thinking {
            text: "thinking".into(),
            signature: Some("sig".into()),
        };
        let unsigned = Content::Thinking { text: "unsigned".into(), signature: None };
        let redacted = Content::RedactedThinking { data: "opaque".into() };

        let log = Arc::new(Mutex::new(Vec::new()));

        let client = MockLlmClient::new(vec![
            vec![
                // Redacted thinking
                Ok(StreamEvent::ThinkingDone(redacted.clone())),
                // Signed thinking
                Ok(StreamEvent::ThinkingDelta("thinking".into())),
                Ok(StreamEvent::ThinkingDone(signed.clone())),
                // Unsigned thinking — must be skipped in history
                Ok(StreamEvent::ThinkingDelta("unsigned".into())),
                Ok(StreamEvent::ThinkingDone(unsigned)),
                // Text
                Ok(StreamEvent::TextDelta("answer".into())),
                // Tool use
                Ok(tool_use_event("t1", "tool_a")),
                Ok(done()),
            ],
            vec![Ok(StreamEvent::TextDelta("done".into())), Ok(done())],
        ]);

        let tools = Arc::new(ToolRegistry::new([dyn_tool(MockTool::new("tool_a", true, log.clone()))]));
        let agent = make_loop(client, Arc::new(AllowAll), tools);
        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();

        // Find the first assistant message (after the initial user message).
        let assistant_msg = history.iter().find(|m| m.role == Role::Assistant).unwrap();
        let content = &assistant_msg.content;

        assert!(
            matches!(&content[0], Content::RedactedThinking { .. }),
            "block 0 must be RedactedThinking"
        );
        assert!(
            matches!(&content[1], Content::Thinking { signature: Some(_), .. }),
            "block 1 must be signed Thinking"
        );
        assert!(
            matches!(&content[2], Content::Text(_)),
            "block 2 must be Text"
        );
        assert!(
            matches!(&content[3], Content::ToolUse { .. }),
            "block 3 must be ToolUse"
        );
        assert_eq!(content.len(), 4, "unsigned thinking must be filtered out");
    }

    // ── §8 item 4: correlation stamping ─────────────────────────────────────

    #[tokio::test]
    async fn tool_use_blocks_are_correlation_stamped() {
        let log = Arc::new(Mutex::new(Vec::new()));

        let client = MockLlmClient::new(vec![
            vec![Ok(tool_use_event("call-1", "tool_a")), Ok(done())],
            vec![Ok(StreamEvent::TextDelta("done".into())), Ok(done())],
        ]);

        let tools = Arc::new(ToolRegistry::new([dyn_tool(MockTool::new("tool_a", true, log))]));
        let agent = make_loop(client, Arc::new(AllowAll), tools);
        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();

        let assistant_msg = history.iter().find(|m| m.role == Role::Assistant).unwrap();
        let has_stamped = assistant_msg.content.iter().any(|b| {
            matches!(b, Content::ToolUse { correlation, .. } if !correlation.is_empty())
        });
        assert!(has_stamped, "tool_use blocks must have correlation IDs stamped");
    }

    // ── §8 item 5: transport retry only when nothing emitted ─────────────────

    #[tokio::test]
    async fn transport_retry_fires_when_nothing_emitted() {
        let sink = CollectingSink::new();

        // First call: transport error before anything emitted → retry.
        // Second call: succeeds with text.
        let client = MockLlmClient::new(vec![
            vec![Err(LlmError::Transport("reset".into()))],
            vec![
                Ok(StreamEvent::TextDelta("hello".into())),
                Ok(done()),
            ],
        ]);

        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));
        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_max_transport_retries(2)
            .with_tool_max_duration(None)
            .build();

        let mut history = vec![Message::user("hi")];
        agent.run(&mut history, &sink, None, CancellationToken::new()).await.unwrap();

        let events = sink.take();
        let text_events: Vec<&str> = events
            .iter()
            .filter_map(|e| {
                if let AgentEvent::AssistantText { delta } = e { Some(delta.as_str()) } else { None }
            })
            .collect();
        // Exactly one "hello" — no duplicate from retry.
        assert_eq!(text_events, vec!["hello"], "text must appear exactly once after transport retry");
    }

    /// REGRESSION: the retry arm matched only transport-level errors, so a
    /// provider answering 503 — which is what an outage actually looks like
    /// from the client — fell straight through to the fatal path. The one
    /// scenario the retry exists for was the one it did not cover.
    ///
    /// Drives the real loop: two 503s, then success.
    #[tokio::test]
    async fn a_provider_outage_status_is_retried_and_the_run_recovers() {
        let sink = CollectingSink::new();

        let client = MockLlmClient::new(vec![
            vec![Err(LlmError::from_status(503, "service unavailable", None))],
            vec![Err(LlmError::from_status(503, "service unavailable", None))],
            vec![Ok(StreamEvent::TextDelta("recovered".into())), Ok(done())],
        ]);

        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));
        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_max_transport_retries(5)
            .with_tool_max_duration(None)
            .build();

        let mut history = vec![Message::user("hi")];
        agent
            .run(&mut history, &sink, None, CancellationToken::new())
            .await
            .expect("a 503 must be waited out, not fatal");

        let text: Vec<String> = sink
            .take()
            .iter()
            .filter_map(|e| match e {
                AgentEvent::AssistantText { delta } => Some(delta.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(text, vec!["recovered".to_owned()], "output must appear exactly once");
    }

    /// A rate limit is an outage of a different shape and must also be waited
    /// out rather than ending the run.
    #[tokio::test]
    async fn a_rate_limit_is_waited_out_rather_than_fatal() {
        let sink = CollectingSink::new();
        let client = MockLlmClient::new(vec![
            vec![Err(LlmError::from_status(429, "slow down", None))],
            vec![Ok(StreamEvent::TextDelta("ok".into())), Ok(done())],
        ]);

        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));
        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_max_transport_retries(5)
            .with_tool_max_duration(None)
            .build();

        let mut history = vec![Message::user("hi")];
        agent
            .run(&mut history, &sink, None, CancellationToken::new())
            .await
            .expect("a 429 must be retried");
    }

    /// Waiting cannot fix a bad key. Retrying one for fifteen minutes would
    /// turn a clear, immediate error into a silent stall.
    #[tokio::test]
    async fn an_auth_failure_is_reported_immediately_rather_than_waited_out() {
        let sink = CollectingSink::new();
        let client = MockLlmClient::new(vec![
            vec![Err(LlmError::from_status(401, "bad key", None))],
            vec![Ok(StreamEvent::TextDelta("never reached".into())), Ok(done())],
        ]);

        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));
        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_max_transport_retries(5)
            .with_tool_max_duration(None)
            .build();

        let mut history = vec![Message::user("hi")];
        let result = agent.run(&mut history, &sink, None, CancellationToken::new()).await;
        assert!(result.is_err(), "an auth failure must surface, not stall");
    }

    /// A sustained outage: several consecutive failures, then recovery. This is
    /// the shape of the scenario the feature exists for — the provider is down
    /// for a while and the run has to still be there when it returns.
    #[tokio::test]
    async fn a_sustained_outage_is_survived_and_produces_output_once() {
        let sink = CollectingSink::new();

        let mut responses: Vec<Vec<Result<StreamEvent, LlmError>>> = (0..4)
            .map(|_| vec![Err(LlmError::Transport("network down".into()))])
            .collect();
        responses.push(vec![Ok(StreamEvent::TextDelta("back".into())), Ok(done())]);

        let client = MockLlmClient::new(responses);
        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));
        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_max_transport_retries(10)
            .with_tool_max_duration(None)
            .build();

        let mut history = vec![Message::user("hi")];
        agent
            .run(&mut history, &sink, None, CancellationToken::new())
            .await
            .expect("four failures then success must survive");

        let count = sink
            .take()
            .iter()
            .filter(|e| matches!(e, AgentEvent::AssistantText { delta } if delta == "back"))
            .count();
        assert_eq!(count, 1, "replay must not duplicate output");
    }

    #[tokio::test]
    async fn no_transport_retry_after_text_emitted() {        let sink = CollectingSink::new();

        // First call: text then transport error → mid-stream failure, no retry.
        let client = MockLlmClient::new(vec![vec![
            Ok(StreamEvent::TextDelta("partial".into())),
            Err(LlmError::Transport("mid-stream reset".into())),
        ]]);

        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));
        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_max_transport_retries(2)
            .with_tool_max_duration(None)
            .build();

        let mut history = vec![Message::user("hi")];
        let result = agent.run(&mut history, &sink, None, CancellationToken::new()).await;

        assert!(result.is_err(), "mid-stream error after text must propagate");
        let text_events: Vec<_> = sink
            .take()
            .into_iter()
            .filter(|e| matches!(e, AgentEvent::AssistantText { .. }))
            .collect();
        assert_eq!(text_events.len(), 1, "text must appear exactly once — no retry after text emitted");
    }

    // ── §8 item 7: schema eviction ───────────────────────────────────────────

    #[tokio::test]
    async fn schema_eviction_quarantines_offending_tool_only() {
        let quarantine = Arc::new(ToolQuarantine::new());

        // First call: 400 with body naming 'bad_tool'.
        // Second call (after eviction): succeeds.
        let client = MockLlmClient::new(vec![
            vec![Err(LlmError::Api {
                status: 400,
                message: "bad schema".into(),
                kind: coda_llm::FailureKind::Permanent,
                retry_after: None,
                body: Some("Invalid schema for tool 'bad_tool': x".into()),
            })],
            vec![Ok(StreamEvent::TextDelta("ok".into())), Ok(done())],
        ]);

        let log = Arc::new(Mutex::new(Vec::<String>::new()));
        let tools = Arc::new(ToolRegistry::new([
            dyn_tool(MockTool::new("good_tool", true, log.clone())),
            dyn_tool(MockTool::new("bad_tool", true, log.clone())),
        ]));

        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_quarantine(quarantine.clone())
            .with_max_schema_evictions(3)
            .with_tool_max_duration(None)
            .build();

        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();

        assert!(quarantine.is_quarantined("bad_tool"), "bad_tool must be quarantined");
        assert!(!quarantine.is_quarantined("good_tool"), "good_tool must survive");
    }

    // ── §8 item 8: cancellation and ceiling ──────────────────────────────────

    #[tokio::test]
    async fn interrupted_tool_batch_preserves_results_before_resend() {
        struct BlockingTool {
            started: Arc<tokio::sync::Notify>,
            log: Arc<Mutex<Vec<String>>>,
        }
        #[async_trait]
        impl crate::tool::Tool for BlockingTool {
            fn name(&self) -> &str {
                "blocked"
            }
            fn description(&self) -> &str {
                "waits until interrupted"
            }
            fn input_schema_json(&self) -> &str {
                "{}"
            }
            fn is_read_only(&self) -> bool {
                true
            }
            async fn execute(
                &self,
                _: &serde_json::Value,
                _: &ToolContext,
                _: CancellationToken,
            ) -> ToolOutcome {
                self.log.lock().unwrap().push("blocked".into());
                self.started.notify_one();
                std::future::pending().await
            }
        }
        let log = Arc::new(Mutex::new(Vec::new()));
        let started = Arc::new(tokio::sync::Notify::new());
        let tools = Arc::new(ToolRegistry::new([
            dyn_tool(
                MockTool::new("first", true, log.clone())
                    .with_result(ToolResult::ok("already finished")),
            ),
            dyn_tool(Arc::new(BlockingTool {
                started: started.clone(),
                log: log.clone(),
            })),
            dyn_tool(MockTool::new("last", true, log.clone())),
        ]));
        let client = MockLlmClient::new(vec![
            vec![
                Ok(tool_use_event("a", "first")),
                Ok(tool_use_event("b", "blocked")),
                Ok(tool_use_event("c", "last")),
                Ok(done()),
            ],
            vec![Ok(StreamEvent::TextDelta("resumed".into())), Ok(done())],
        ]);
        let agent = make_loop(client.clone(), Arc::new(AllowAll), tools);
        let cancel = CancellationToken::new();
        let mut history = vec![Message::user("run the batch")];
        let sink = CollectingSink::new();
        let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(
                agent.run(&mut history, &sink, None, cancel.clone()),
                async {
                    started.notified().await;
                    cancel.cancel();
                },
            )
        })
        .await
        .expect("interrupt must not wait for the sleeping tool");
        assert!(matches!(result, Err(AgentError::Cancelled)));
        assert_complete_tool_exchanges(&history);
        let results = &history[2].content;
        assert!(matches!(&results[0], Content::ToolResult {
            tool_use_id, content, is_error: false, status, ..
        } if tool_use_id == "a" && content == "already finished" && status.as_deref() == Some("Succeeded")));
        assert!(matches!(&results[1], Content::ToolResult {
            tool_use_id, is_error: true, status, ..
        } if tool_use_id == "b" && status.as_deref() == Some("Cancelled")));
        assert!(matches!(&results[2], Content::ToolResult {
            tool_use_id, is_error: true, status, ..
        } if tool_use_id == "c" && status.as_deref() == Some("Skipped")));
        assert_eq!(*log.lock().unwrap(), ["first", "blocked"]);
        assert_eq!(client.requests.lock().unwrap().len(), 1);
        for (id, expected) in [
            ("b", ToolCallStatus::Cancelled),
            ("c", ToolCallStatus::Skipped),
        ] {
            assert_eq!(
                sink.snapshot()
                    .iter()
                    .filter(|event| matches!(event,
                        AgentEvent::ToolResult { correlation, status, .. }
                            if correlation.source_id.as_deref() == Some(id) && *status == expected
                    ))
                    .count(),
                1
            );
        }

        history.push(Message::user("continue"));
        agent
            .run(&mut history, &NullSink, None, CancellationToken::new())
            .await
            .unwrap();
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_complete_tool_exchanges(&requests[1].messages);
        assert_eq!(last_assistant_text(&history), "resumed");
        assert_eq!(*log.lock().unwrap(), ["first", "blocked"]);
    }

    #[tokio::test]
    async fn interrupted_permission_records_all_results_without_executing_tools() {
        struct CancelPermission(CancellationToken);
        #[async_trait]
        impl PermissionPrompt for CancelPermission {
            async fn request(
                &self,
                _: &dyn crate::tool::Tool,
                _: &str,
                _: CancellationToken,
            ) -> bool {
                self.0.cancel();
                false
            }
        }
        let log = Arc::new(Mutex::new(Vec::new()));
        let cancel = CancellationToken::new();
        let tools = Arc::new(ToolRegistry::new([
            dyn_tool(MockTool::new("first", false, log.clone())),
            dyn_tool(MockTool::new("last", false, log.clone())),
        ]));
        let client = MockLlmClient::new(vec![vec![
            Ok(tool_use_event("a", "first")),
            Ok(tool_use_event("b", "last")),
            Ok(done()),
        ]]);
        let agent = make_loop(client, Arc::new(CancelPermission(cancel.clone())), tools);
        let mut history = vec![Message::user("run")];
        let result = agent.run(&mut history, &NullSink, None, cancel).await;
        assert!(matches!(result, Err(AgentError::Cancelled)));
        assert_complete_tool_exchanges(&history);
        assert!(log.lock().unwrap().is_empty());
        assert!(matches!(&history[2].content[0], Content::ToolResult {
            status, is_error: true, ..
        } if status.as_deref() == Some("Cancelled")));
        assert!(matches!(&history[2].content[1], Content::ToolResult {
            status, is_error: true, ..
        } if status.as_deref() == Some("Skipped")));
    }

    #[tokio::test]
    async fn interrupted_saved_history_is_repaired_before_the_next_request() {
        let client = MockLlmClient::new(vec![
            vec![Ok(StreamEvent::TextDelta("recovered".into())), Ok(done())],
            vec![Ok(StreamEvent::TextDelta("still valid".into())), Ok(done())],
        ]);
        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));
        let agent = make_loop(client.clone(), Arc::new(AllowAll), tools);
        let assistant = Message::new(
            Role::Assistant,
            vec![
                Content::Thinking {
                    text: "preserve".into(),
                    signature: Some("signed".into()),
                },
                Content::ToolUse {
                    id: "a".into(),
                    name: "first".into(),
                    input_json: "{}".into(),
                    correlation: LlmCorrelation::default(),
                },
                Content::ToolUse {
                    id: "b".into(),
                    name: "missing".into(),
                    input_json: "{}".into(),
                    correlation: LlmCorrelation::default(),
                },
            ],
        );
        let completed = Content::ToolResult {
            tool_use_id: "a".into(),
            content: "actual output".into(),
            is_error: false,
            correlation: LlmCorrelation::default(),
            status: Some("Succeeded".into()),
        };
        let history = vec![
            Message::user("old prompt"),
            assistant.clone(),
            Message::new(
                Role::User,
                vec![completed.clone(), Content::text("resent question")],
            ),
        ];
        let directory = tempfile::tempdir().unwrap();
        let store = crate::session::SessionTranscriptStore::new(directory.path());
        let session_id = uuid::Uuid::new_v4().to_string();
        store.save(&session_id, &history, None).await.unwrap();
        let mut history = store
            .load(&session_id)
            .await
            .expect("load interrupted session");
        let sink = CollectingSink::new();
        agent
            .run(&mut history, &sink, None, CancellationToken::new())
            .await
            .unwrap();
        let repaired = client.requests.lock().unwrap()[0].messages.clone();
        assert_complete_tool_exchanges(&repaired);
        assert_eq!(
            repaired[1], assistant,
            "signed assistant content must remain untouched"
        );
        assert!(repaired[2].content.contains(&completed));
        assert!(repaired[2]
            .content
            .contains(&Content::text("resent question")));
        assert!(repaired[2].content.iter().any(|block| matches!(block,
            Content::ToolResult { tool_use_id, is_error: true, content, status: None, .. }
                if tool_use_id == "b" && content.contains("unknown")
        )));
        assert_eq!(sink.snapshot().iter().filter(|event| matches!(event,
            AgentEvent::Warning { message } if message.contains("recover") || message.contains("Recover")
        )).count(), 1);
        store.save(&session_id, &history, None).await.unwrap();
        let mut history = store
            .load(&session_id)
            .await
            .expect("reload recovered session");
        history.push(Message::user("again"));
        agent
            .run(&mut history, &NullSink, None, CancellationToken::new())
            .await
            .unwrap();
        let requests = client.requests.lock().unwrap();
        assert_complete_tool_exchanges(&requests[1].messages);
        assert_eq!(
            &requests[1].messages[..repaired.len()],
            repaired.as_slice(),
            "recovery must be idempotent"
        );
    }

    #[tokio::test]
    async fn interrupted_saved_batch_without_any_results_recovers_on_resume() {
        let directory = tempfile::tempdir().unwrap();
        let store = crate::session::SessionTranscriptStore::new(directory.path());
        let session_id = uuid::Uuid::new_v4().to_string();
        let calls = ["a", "b", "c"]
            .into_iter()
            .map(|id| Content::ToolUse {
                id: id.into(),
                name: "previous_tool".into(),
                input_json: "{}".into(),
                correlation: LlmCorrelation::default(),
            })
            .collect();
        let damaged = vec![
            Message::user("old prompt"),
            Message::new(Role::Assistant, calls),
        ];
        store.save(&session_id, &damaged, None).await.unwrap();
        let mut history = store
            .load(&session_id)
            .await
            .expect("resume damaged session");
        history.push(Message::user("how is it going?"));
        let client = MockLlmClient::new(vec![vec![
            Ok(StreamEvent::TextDelta("recovered".into())),
            Ok(done()),
        ]]);
        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));
        let agent = make_loop(client.clone(), Arc::new(AllowAll), tools);
        agent
            .run(&mut history, &NullSink, None, CancellationToken::new())
            .await
            .unwrap();
        {
            let requests = client.requests.lock().unwrap();
            assert_eq!(
                requests.len(),
                1,
                "recovery must not replay the requested tools"
            );
            assert_complete_tool_exchanges(&requests[0].messages);
            assert!(requests[0].messages[2]
                .content
                .iter()
                .filter_map(|block| match block {
                    Content::ToolResult {
                        is_error,
                        content,
                        status,
                        ..
                    } => Some(*is_error && content.contains("unknown") && status.is_none()),
                    _ => None,
                })
                .all(|unknown| unknown));
        }
        store.save(&session_id, &history, None).await.unwrap();
        let recovered = store
            .load(&session_id)
            .await
            .expect("persist repaired transcript");
        assert_complete_tool_exchanges(&recovered);
        assert_eq!(last_assistant_text(&recovered), "recovered");
    }

    #[tokio::test]
    async fn caller_cancel_propagates_and_unwinds_turn() {
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();

        // Tool that cancels the caller token when it starts.
        struct CancellingTool(CancellationToken);
        #[async_trait]
        impl crate::tool::Tool for CancellingTool {
            fn name(&self) -> &str { "cancel_tool" }
            fn description(&self) -> &str { "cancels" }
            fn input_schema_json(&self) -> &str { "{}" }
            fn is_read_only(&self) -> bool { true }
            async fn execute(
                &self,
                _: &serde_json::Value,
                _: &ToolContext,
                _cancel: CancellationToken,
            ) -> ToolOutcome {
                self.0.cancel(); // cancel the OUTER caller token
                ToolResult::ok("done")
            }
        }

        let client = MockLlmClient::new(vec![vec![
            Ok(tool_use_event("t1", "cancel_tool")),
            Ok(done()),
        ]]);

        let tools = Arc::new(ToolRegistry::new([Arc::new(CancellingTool(cancel_clone))
            as Arc<dyn crate::tool::Tool>]));

        let agent = make_loop(client, Arc::new(AllowAll), tools);
        let mut history = vec![Message::user("go")];
        let result = agent.run(&mut history, &NullSink, None, cancel).await;

        assert!(
            matches!(result, Err(AgentError::Cancelled)),
            "caller cancel must propagate, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn tool_ceiling_produces_error_result_session_survives() {
        let log = Arc::new(Mutex::new(Vec::new()));

        // Tool that sleeps longer than the ceiling.
        let slow_tool = MockTool::new("slow_tool", true, log.clone())
            .with_delay(Duration::from_millis(500));

        let client = MockLlmClient::new(vec![
            vec![Ok(tool_use_event("t1", "slow_tool")), Ok(done())],
            vec![Ok(StreamEvent::TextDelta("session survived".into())), Ok(done())],
        ]);

        let tools = Arc::new(ToolRegistry::new([slow_tool as Arc<dyn crate::tool::Tool>]));
        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            // Very short ceiling: 10ms < 500ms tool sleep.
            .with_tool_max_duration(Some(Duration::from_millis(10)))
            .build();

        let mut history = vec![Message::user("go")];
        let result = agent.run(&mut history, &NullSink, None, CancellationToken::new()).await;

        assert!(result.is_ok(), "session must survive a ceiling timeout");
        // The tool result in history should be an error.
        let tool_result_msg = history.iter().find(|m| {
            m.role == Role::User
                && m.content
                    .iter()
                    .any(|b| matches!(b, Content::ToolResult { is_error: true, .. }))
        });
        assert!(tool_result_msg.is_some(), "history must contain the ceiling error result");
    }

    // ── §8 item 15: denied tool yields error, batch continues ───────────────

    #[tokio::test]
    async fn denied_tool_yields_error_result_and_batch_continues() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = CollectingSink::new();

        // Three tools: A (read-only, allowed), B (writable, denied), C (read-only, allowed).
        let client = MockLlmClient::new(vec![
            vec![
                Ok(tool_use_event("t1", "tool_a")),
                Ok(tool_use_event("t2", "tool_b")),
                Ok(tool_use_event("t3", "tool_c")),
                Ok(done()),
            ],
            vec![Ok(StreamEvent::TextDelta("done".into())), Ok(done())],
        ]);

        let tools = Arc::new(ToolRegistry::new([
            dyn_tool(MockTool::new("tool_a", true, log.clone())),
            dyn_tool(MockTool::new("tool_b", false, log.clone())), // writable → goes through permission
            dyn_tool(MockTool::new("tool_c", true, log.clone())),
        ]));

        // Deny only tool_b.
        let agent = AgentLoopBuilder::new(
            client,
            Arc::new(DenyNamed(vec!["tool_b"])),
            tools,
        )
        .with_tool_max_duration(None)
        .build();

        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &sink, None, CancellationToken::new()).await.unwrap();

        // tool_a and tool_c must have executed.
        let executed = log.lock().unwrap().clone();
        assert!(executed.contains(&"tool_a".to_owned()), "tool_a must execute");
        assert!(executed.contains(&"tool_c".to_owned()), "tool_c must execute");

        // tool_b must have a denied result.
        let events = sink.take();
        let denied = events.iter().any(|e| {
            matches!(e, AgentEvent::ToolResult { tool_name, is_error: true, .. } if tool_name == "tool_b")
        });
        assert!(denied, "tool_b must have a denial error result");
    }

    // ── ToolBatchStarted/Ended wrap the whole batch exactly once ─────────────
    //
    // `coda-serve`'s state sink uses this pair to enter/leave `runningTools`
    // (§ activity phase machine). Two tool rounds in one turn must produce two
    // matched (Started, Ended) pairs with the same batch_id within each pair,
    // and Started/Ended must bracket every ToolCall/ToolResult in that batch.
    #[tokio::test]
    async fn tool_batch_started_and_ended_bracket_each_batch_exactly_once() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = CollectingSink::new();

        let client = MockLlmClient::new(vec![
            vec![Ok(tool_use_event("t1", "tool_a")), Ok(done())],
            vec![Ok(tool_use_event("t2", "tool_a")), Ok(done())],
            vec![Ok(StreamEvent::TextDelta("done".into())), Ok(done())],
        ]);
        let tools = Arc::new(ToolRegistry::new([dyn_tool(MockTool::new("tool_a", true, log))]));
        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_tool_max_duration(None)
            .build();

        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &sink, None, CancellationToken::new()).await.unwrap();

        let events = sink.take();
        let started: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::ToolBatchStarted { batch_id, .. } => Some(batch_id.as_str()),
                _ => None,
            })
            .collect();
        let ended: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::ToolBatchEnded { batch_id } => Some(batch_id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(started.len(), 2, "two tool rounds must produce two ToolBatchStarted events");
        assert_eq!(ended.len(), 2, "two tool rounds must produce two ToolBatchEnded events");
        assert_eq!(started, ended, "each batch's started/ended ids must match, in order");
        // Distinct batches must not share an id.
        assert_ne!(started[0], started[1]);

        // Every ToolCall/ToolResult must fall strictly between its batch's
        // Started and Ended index.
        let idx_of = |pred: &dyn Fn(&AgentEvent) -> bool| {
            events.iter().position(|e| pred(e)).expect("event present")
        };
        let batch1_start = idx_of(&|e| matches!(e, AgentEvent::ToolBatchStarted { .. }));
        let batch1_end = events
            .iter()
            .position(|e| matches!(e, AgentEvent::ToolBatchEnded { .. }))
            .unwrap();
        let call1 = idx_of(&|e| matches!(e, AgentEvent::ToolCall { .. }));
        assert!(batch1_start < call1 && call1 < batch1_end);
    }

    // ── §8 item 25: max_iterations soft stop ─────────────────────────────────

    #[tokio::test]
    async fn default_max_iterations_matches_csharp_backstop() {
        for tool_rounds in [21, 501] {
            let log = Arc::new(Mutex::new(Vec::new()));
            let sink = CollectingSink::new();
            let mut responses: Vec<_> = (0..tool_rounds)
                .map(|i| vec![Ok(tool_use_event(&format!("t{i}"), "tool_a")), Ok(done())])
                .collect();
            responses.push(vec![Ok(StreamEvent::TextDelta("completed".into())), Ok(done())]);
            let client = MockLlmClient::new(responses);
            let tools = Arc::new(ToolRegistry::new([
                dyn_tool(MockTool::new("tool_a", true, Arc::clone(&log))),
            ]));
            let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
                .with_tool_max_duration(None)
                .build();
            let mut history = vec![Message::user("go")];
            agent.run(&mut history, &sink, None, CancellationToken::new()).await.unwrap();

            assert_eq!(log.lock().unwrap().len(), tool_rounds.min(500));
            let limited = sink.take().iter().any(|event| {
                matches!(event, AgentEvent::LimitReached { kind, .. } if kind == "max_tool_iterations")
            });
            assert_eq!(limited, tool_rounds > 500);
            if !limited {
                assert_eq!(history.last().unwrap().text(), "completed");
            }
        }
    }

    #[tokio::test]
    async fn max_iterations_emits_limit_reached_and_closing_message() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = CollectingSink::new();

        // LLM always returns a tool call; loop should stop after max_iterations.
        let client = MockLlmClient::new(vec![
            vec![Ok(tool_use_event("t1", "tool_a")), Ok(done())],
            vec![Ok(tool_use_event("t1", "tool_a")), Ok(done())],
            vec![Ok(tool_use_event("t1", "tool_a")), Ok(done())],
        ]);

        let tools = Arc::new(ToolRegistry::new([dyn_tool(MockTool::new("tool_a", true, log))]));
        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_max_iterations(2)
            .with_tool_max_duration(None)
            .build();

        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &sink, None, CancellationToken::new()).await.unwrap();

        let events = sink.take();
        let limit = events.iter().any(|e| {
            matches!(e, AgentEvent::LimitReached { kind, .. } if kind == "max_tool_iterations")
        });
        assert!(limit, "max_tool_iterations LimitReached must be emitted");

        let closing_msg = history.iter().rev().find(|m| m.role == Role::Assistant);
        assert!(
            closing_msg
                .map(|m| m.text().contains("maximum tool iterations"))
                .unwrap_or(false),
            "closing assistant message must mention maximum tool iterations"
        );
    }

    // ── §8 item 26: max_tokens emits LimitReached ────────────────────────────

    #[tokio::test]
    async fn max_tokens_stop_emits_limit_reached() {
        let sink = CollectingSink::new();

        let client = MockLlmClient::new(vec![vec![
            Ok(StreamEvent::TextDelta("truncated".into())),
            Ok(done_max_tokens()),
        ]]);

        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));
        let agent = make_loop(client, Arc::new(AllowAll), tools);
        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &sink, None, CancellationToken::new()).await.unwrap();

        let events = sink.take();
        let limit = events.iter().any(|e| {
            matches!(e, AgentEvent::LimitReached { kind, .. } if kind == "max_tokens")
        });
        assert!(limit, "max_tokens LimitReached must be emitted");
    }

    // ── Output budget ────────────────────────────────────────────────────────

    async fn run_once(builder: AgentLoopBuilder, history: Vec<Message>) {
        let agent = builder.with_tool_max_duration(None).build();
        let mut history = history;
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();
    }

    #[tokio::test]
    async fn the_configured_budget_is_sent_and_shrinks_only_near_the_window() {
        let tools = || Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));
        let script = || vec![vec![Ok(StreamEvent::TextDelta("ok".into())), Ok(done())]];

        // Plenty of room: the configured budget goes out unchanged.
        let roomy = MockLlmClient::new(script());
        run_once(
            AgentLoopBuilder::new(roomy.clone(), Arc::new(AllowAll), tools())
                .with_max_tokens(32_000)
                .with_context_window(Some(200_000)),
            vec![Message::user("go")],
        )
        .await;
        assert_eq!(roomy.requests.lock().unwrap()[0].max_tokens, 32_000);

        // A prompt of ~180k tokens in a 200k window: only what fits is asked.
        let tight = MockLlmClient::new(script());
        run_once(
            AgentLoopBuilder::new(tight.clone(), Arc::new(AllowAll), tools())
                .with_max_tokens(32_000)
                .with_context_window(Some(200_000)),
            vec![Message::user("x".repeat(180_000 * 4))],
        )
        .await;
        let sent = tight.requests.lock().unwrap()[0].max_tokens;
        assert!(
            sent < 32_000 && sent >= output_budget::MIN_MAX_OUTPUT_TOKENS,
            "the budget must shrink to fit the window but not below the floor, got {sent}"
        );
    }

    // ── §8 item 27: pending hook tasks drained on every exit path ───────────
    //
    // With no hooks wired, pending_hook_tasks is always empty.  The previous
    // test only verified the loop returned Ok without panicking — that asserts
    // nothing about the drain logic (deleting the drain loop would not break
    // it).  Deleted; the drain path is covered by the cancellation tests below,
    // which exercise all exit paths.

    // ── §8 item 22: steering injection in iteration ──────────────────────────

    #[tokio::test]
    async fn steering_is_injected_into_history() {
        let steering = Arc::new(SteeringInbox::new());
        let sink = CollectingSink::new();

        // Pre-queue a steering message before the loop starts.
        steering.enqueue("pivot your approach").unwrap();

        let client = MockLlmClient::new(vec![vec![
            Ok(StreamEvent::TextDelta("done".into())),
            Ok(done()),
        ]]);

        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));
        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_steering(steering)
            .with_tool_max_duration(None)
            .build();

        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &sink, None, CancellationToken::new()).await.unwrap();

        // Steering text must appear as a User message before the assistant response.
        let steering_msg = history
            .iter()
            .find(|m| m.role == Role::User && m.text().contains("pivot your approach"));
        assert!(steering_msg.is_some(), "steering message must be injected into history");

        let events = sink.take();
        let delivered = events.iter().any(|e| matches!(e, AgentEvent::SteeringDelivered { .. }));
        assert!(delivered, "SteeringDelivered event must be emitted");
    }

    // ── §8 item 23: steering mid-batch skips remaining tools ─────────────────
    //
    // When a steering message arrives BETWEEN tools in a batch, the tool
    // that triggered the steering check and all subsequent tools are marked
    // Skipped.  We test this by having tool_a enqueue a message during its
    // execution, which causes tool_b to be skipped before it starts.

    #[tokio::test]
    async fn steering_mid_batch_skips_remaining_tools() {
        let steering = Arc::new(SteeringInbox::new());
        let log = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = CollectingSink::new();

        // A tool that enqueues a steering message when it executes.
        struct SteeringTool {
            name: &'static str,
            inbox: Arc<SteeringInbox>,
            log: Arc<Mutex<Vec<String>>>,
        }
        #[async_trait]
        impl crate::tool::Tool for SteeringTool {
            fn name(&self) -> &str { self.name }
            fn description(&self) -> &str { self.name }
            fn input_schema_json(&self) -> &str { "{}" }
            fn is_read_only(&self) -> bool { true }
            async fn execute(&self, _: &serde_json::Value, _: &ToolContext, _: CancellationToken) -> ToolOutcome {
                self.log.lock().unwrap().push(self.name.to_owned());
                self.inbox.enqueue("operator steering arrived mid-batch").unwrap();
                ToolResult::ok("done")
            }
        }

        let client = MockLlmClient::new(vec![
            vec![
                Ok(tool_use_event("t1", "tool_a")),
                Ok(tool_use_event("t2", "tool_b")),
                Ok(done()),
            ],
            vec![Ok(StreamEvent::TextDelta("done".into())), Ok(done())],
        ]);

        let tools = Arc::new(ToolRegistry::new([
            Arc::new(SteeringTool { name: "tool_a", inbox: steering.clone(), log: log.clone() })
                as Arc<dyn crate::tool::Tool>,
            dyn_tool(MockTool::new("tool_b", true, log.clone())),
        ]));

        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_steering(steering)
            .with_tool_max_duration(None)
            .build();

        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &sink, None, CancellationToken::new()).await.unwrap();

        let executed = log.lock().unwrap().clone();
        // tool_a ran (and enqueued steering); tool_b must be skipped.
        assert!(executed.contains(&"tool_a".to_owned()), "tool_a must have executed");
        assert!(!executed.contains(&"tool_b".to_owned()), "tool_b must be skipped by steering preempt");

        let events = sink.take();
        let skipped = events.iter().filter(|e| {
            matches!(e, AgentEvent::ToolResult { status: ToolCallStatus::Skipped, .. })
        }).count();
        assert_eq!(skipped, 1, "tool_b should have exactly one Skipped result");
    }

    // ── Image steering ───────────────────────────────────────────────────────

    fn png(payload: &str) -> crate::steering::SteeringImage {
        crate::steering::SteeringImage { media_type: "image/png".into(), base64: payload.into() }
    }

    fn image_payloads(message: &Message) -> Vec<String> {
        message
            .content
            .iter()
            .filter_map(|c| match c {
                Content::Image { base64, .. } => Some(base64.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn steered_images_reach_the_next_request_with_their_text() {
        let steering = Arc::new(SteeringInbox::new());
        steering.enqueue_message("here is the failure", vec![png("IMG1"), png("IMG2")]).unwrap();
        steering.enqueue_message("", vec![png("IMG3")]).unwrap();
        let client = MockLlmClient::new(vec![vec![Ok(StreamEvent::TextDelta("ok".into())), Ok(done())]]);
        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));
        let agent = AgentLoopBuilder::new(client.clone(), Arc::new(AllowAll), tools)
            .with_steering(steering)
            .with_tool_max_duration(None)
            .build();
        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();

        let request = client.requests.lock().unwrap()[0].clone();
        let steered = request.messages.last().expect("the steering message is sent");
        assert_eq!(steered.role, Role::User);
        assert_eq!(image_payloads(steered), ["IMG1", "IMG2", "IMG3"], "message and image order are kept");
        assert!(
            matches!(&steered.content[0], Content::Text(t) if t == "here is the failure"),
            "each message's text precedes its own images: {:?}",
            steered.content
        );
        assert!(matches!(steered.content[1], Content::Image { .. }));
    }

    #[tokio::test]
    async fn steered_images_mid_batch_follow_the_tool_results() {
        struct ImageSteeringTool(Arc<SteeringInbox>);
        #[async_trait]
        impl crate::tool::Tool for ImageSteeringTool {
            fn name(&self) -> &str { "tool_a" }
            fn description(&self) -> &str { "tool_a" }
            fn input_schema_json(&self) -> &str { "{}" }
            fn is_read_only(&self) -> bool { true }
            async fn execute(&self, _: &serde_json::Value, _: &ToolContext, _: CancellationToken) -> ToolOutcome {
                self.0.enqueue_message("look at this", vec![png("SHOT")]).unwrap();
                ToolResult::ok("done")
            }
        }
        let steering = Arc::new(SteeringInbox::new());
        let log = Arc::new(Mutex::new(Vec::<String>::new()));
        let client = MockLlmClient::new(vec![
            vec![Ok(tool_use_event("t1", "tool_a")), Ok(tool_use_event("t2", "tool_b")), Ok(done())],
            vec![Ok(StreamEvent::TextDelta("ok".into())), Ok(done())],
        ]);
        let tools = Arc::new(ToolRegistry::new([
            Arc::new(ImageSteeringTool(steering.clone())) as Arc<dyn crate::tool::Tool>,
            dyn_tool(MockTool::new("tool_b", true, log.clone())),
        ]));
        let agent = AgentLoopBuilder::new(client.clone(), Arc::new(AllowAll), tools)
            .with_steering(steering)
            .with_tool_max_duration(None)
            .build();
        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();

        let request = client.requests.lock().unwrap()[1].clone();
        let results = request.messages.last().unwrap();
        let kinds: Vec<&str> = results
            .content
            .iter()
            .map(|c| match c {
                Content::ToolResult { .. } => "result",
                Content::Text(_) => "text",
                Content::Image { .. } => "image",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, ["result", "result", "text", "image"], "tool results stay first");
        assert_eq!(image_payloads(results), ["SHOT"]);
    }

    #[tokio::test]
    async fn a_model_without_image_input_never_receives_the_text_alone() {
        let steering = Arc::new(SteeringInbox::new());
        steering.enqueue_message("see screenshot", vec![png("IMG")]).unwrap();
        let client = MockLlmClient::new(vec![vec![Ok(StreamEvent::TextDelta("ok".into())), Ok(done())]]);
        client.refuses_images.store(true, std::sync::atomic::Ordering::SeqCst);
        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));
        let agent = AgentLoopBuilder::new(client.clone(), Arc::new(AllowAll), tools)
            .with_steering(steering.clone())
            .with_tool_max_duration(None)
            .build();
        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();
        assert!(!history.iter().any(|m| m.text().contains("see screenshot")));
        assert!(!steering.has_any());
    }

    // ── CRITICAL 1: cancellation tests ──────────────────────────────────────
    //
    // Three defects, one root cause:
    //  (a) no cancel check at the top of each execute_loop iteration,
    //  (b) drive_stream has no cancel arm — cancel during streaming is ignored,
    //  (c) LlmError::Cancelled is mapped to AgentError::Llm(Cancelled) not
    //      AgentError::Cancelled, so callers matching the latter miss it.

    // (b) cancel DURING a text-only turn (stream never completes).
    // Before fix: drive_stream blocks on stream.next() forever — the tokio::time::timeout
    // in the test fires and panics rather than returning Cancelled.
    // After fix: the select!() cancel arm drops the stream and returns Cancelled.
    #[tokio::test]
    async fn cancel_during_text_turn_yields_cancelled() {
        let cancel = CancellationToken::new();
        let cancel_for_spawn = cancel.clone();

        // A client whose stream sends one delta and then hangs indefinitely
        // (no Done event).  Without a cancel arm in drive_stream the loop
        // blocks on stream.next() until the test timeout fires.
        struct HangingClient;
        #[async_trait]
        impl coda_llm::LlmClient for HangingClient {
            fn provider_id(&self) -> &str { "mock" }
            async fn stream(
                &self,
                _: coda_llm::ChatRequest,
            ) -> Result<coda_llm::ResponseStream, coda_llm::LlmError> {
                let (tx, rx) = tokio::sync::mpsc::channel(64);
                tokio::spawn(async move {
                    let _ = tx.send(Ok(StreamEvent::TextDelta("partial".into()))).await;
                    // Block forever so the stream never completes.
                    std::future::pending::<()>().await
                });
                Ok(coda_llm::ResponseStream::new(rx))
            }
        }

        // Cancel after a brief pause to let the stream start.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel_for_spawn.cancel();
        });

        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));
        let agent = AgentLoopBuilder::new(Arc::new(HangingClient), Arc::new(AllowAll), tools)
            .with_tool_max_duration(None)
            .build();
        let mut history = vec![Message::user("go")];

        // If drive_stream has no cancel arm the agent hangs; the 2 s wall-clock
        // ceiling turns the hang into a panic so the test fails clearly.
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            agent.run(&mut history, &NullSink, None, cancel),
        )
        .await
        .expect("agent hung instead of observing the cancel token — drive_stream needs a cancel select arm");

        assert!(
            matches!(result, Err(AgentError::Cancelled)),
            "cancel during a text-only turn must yield Cancelled, got: {result:?}"
        );
    }

    // (c) pre-cancelled token returns the wrong variant.
    // Before fix: stream_with_retries returns LlmError::Cancelled, mapped by
    //   map_err(AgentError::Llm) to AgentError::Llm(LlmError::Cancelled).
    //   The test checks AgentError::Cancelled → fails.
    // After fix (c) or (a): AgentError::Cancelled → passes.
    #[tokio::test]
    async fn pre_cancelled_token_yields_cancelled() {
        let cancel = CancellationToken::new();
        cancel.cancel(); // cancel before the run starts

        // The model must never be called; MockLlmClient with empty sequences
        // panics if stream() is called.
        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));
        let agent = AgentLoopBuilder::new(
            MockLlmClient::new(vec![]),
            Arc::new(AllowAll),
            tools,
        )
        .with_tool_max_duration(None)
        .build();

        let mut history = vec![Message::user("go")];
        let result = agent.run(&mut history, &NullSink, None, cancel).await;

        assert!(
            matches!(result, Err(AgentError::Cancelled)),
            "pre-cancelled token must yield AgentError::Cancelled, got: {result:?}"
        );
    }

    // (a) cancel between iterations (after a tool batch, before the next model call).
    // Before fix: the cancel is caught by stream_with_retries (LlmError::Cancelled)
    //   then mapped to AgentError::Llm(Cancelled) — wrong variant — test fails.
    // After fix (a) or (c): correctly yields AgentError::Cancelled.
    #[tokio::test]
    async fn cancel_between_iterations_yields_cancelled() {
        let cancel = CancellationToken::new();
        let cancel_for_tool = cancel.clone();

        // A tool that fires the outer cancel token when it executes, so the
        // cancel lands AFTER the first tool batch but BEFORE the second model call.
        struct CancelTool(CancellationToken);
        #[async_trait]
        impl crate::tool::Tool for CancelTool {
            fn name(&self) -> &str { "cancel_tool" }
            fn description(&self) -> &str { "fires outer cancel" }
            fn input_schema_json(&self) -> &str { "{}" }
            fn is_read_only(&self) -> bool { true }
            async fn execute(
                &self,
                _: &serde_json::Value,
                _: &ToolContext,
                _: CancellationToken,
            ) -> ToolOutcome {
                self.0.cancel();
                ToolResult::ok("done")
            }
        }

        let client = MockLlmClient::new(vec![
            // Iteration 0: tool call; tool fires cancel.
            vec![Ok(tool_use_event("t1", "cancel_tool")), Ok(done())],
            // Iteration 1: must never be reached.
            vec![Ok(StreamEvent::TextDelta("unreachable".into())), Ok(done())],
        ]);

        let tools = Arc::new(ToolRegistry::new([
            Arc::new(CancelTool(cancel_for_tool)) as Arc<dyn crate::tool::Tool>,
        ]));
        let agent = make_loop(client, Arc::new(AllowAll), tools);
        let mut history = vec![Message::user("go")];
        let result = agent.run(&mut history, &NullSink, None, cancel).await;

        assert!(
            matches!(result, Err(AgentError::Cancelled)),
            "cancel between iterations must yield Cancelled, got: {result:?}"
        );
    }

    // ── IMPORTANT 2: goal-stop falls through to steering seal ───────────────
    //
    // When a goal is active, the original code `return`ed from the goal path
    // before running try_seal_empty().  A steering message that raced the goal
    // completion was accepted by enqueue (inbox unsealed) but never delivered.
    //
    // Fix: fall through to the seal check for BOTH goal and no-goal stop paths.
    #[tokio::test]
    async fn goal_stop_with_racing_message_delivers_steering() {
        use crate::autonomy::{ForkedAgent, GoalBudget, GoalRetryPolicy, AutonomySupervisor};
        use coda_llm::Message as LlmMessage;

        let steering = Arc::new(SteeringInbox::new());
        let sink = CollectingSink::new();

        // A judge that also enqueues a steering message on every call, simulating
        // a concurrent operator message that races the goal completing.
        struct EnqueueOnDoneJudge {
            inbox: Arc<SteeringInbox>,
            enqueued: std::sync::atomic::AtomicBool,
        }
        #[async_trait]
        impl ForkedAgent for EnqueueOnDoneJudge {
            async fn run(
                &self,
                _: &str,
                _: Vec<LlmMessage>,
                _: CancellationToken,
            ) -> anyhow::Result<String> {
                // Enqueue once, simulating the race: an operator message arrives
                // while the goal judge is deciding to stop.
                if !self.enqueued.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    let _ = self.inbox.enqueue("racing steering after goal");
                }
                Ok("DONE".to_owned())
            }
        }

        let client = MockLlmClient::new(vec![
            // Iteration 0: text-only turn (no tools) → triggers goal stop decision.
            vec![Ok(StreamEvent::TextDelta("goal achieved".into())), Ok(done())],
            // Iteration 1: delivered after steering is picked up.
            vec![Ok(StreamEvent::TextDelta("continuing after steering".into())), Ok(done())],
        ]);

        let goal = AutonomySupervisor::new(
            Box::new(EnqueueOnDoneJudge {
                inbox: steering.clone(),
                enqueued: std::sync::atomic::AtomicBool::new(false),
            }),
            "test goal",
            GoalBudget::new(None, Some(5), 0.5, || Duration::ZERO),
            Some(GoalRetryPolicy::for_tests()),
        );

        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));
        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_steering(steering.clone())
            .with_tool_max_duration(None)
            .build();

        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &sink, Some(goal), CancellationToken::new()).await.unwrap();

        // Without fix: goal path returns early before try_seal_empty; the racing
        // message is never delivered.
        // With fix: seal check runs, inbox not empty → StopAction::Continue →
        //   message delivered in the next iteration.
        let steering_in_history = history.iter().any(|m| {
            m.role == Role::User && m.text().contains("racing steering after goal")
        });
        assert!(
            steering_in_history,
            "a steering message that races goal completion must be delivered before the loop exits"
        );

        let events = sink.take();
        assert!(
            events.iter().any(|e| matches!(e, AgentEvent::SteeringDelivered { .. })),
            "SteeringDelivered event must be emitted"
        );
    }

    // ── MINOR 3: tool ceiling cancels the tool's own token ───────────────────
    //
    // execute_with_ceiling drops the tool future on timeout but never calls
    // tool_cancel.cancel(), so background tasks the tool spawned (holding
    // a clone of tool_cancel) never learn they were killed.
    #[tokio::test]
    async fn tool_ceiling_cancels_tool_token() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let cancel_observed = Arc::new(AtomicBool::new(false));
        let co_clone = cancel_observed.clone();

        // A tool that spawns a background task holding a clone of its token.
        // The task blocks until the token fires, then sets the flag.
        struct BackgroundWorkTool {
            cancel_observed: Arc<AtomicBool>,
        }
        #[async_trait]
        impl crate::tool::Tool for BackgroundWorkTool {
            fn name(&self) -> &str { "bg_tool" }
            fn description(&self) -> &str { "spawns background work" }
            fn input_schema_json(&self) -> &str { "{}" }
            fn is_read_only(&self) -> bool { true }
            async fn execute(
                &self,
                _: &serde_json::Value,
                _: &ToolContext,
                cancel: CancellationToken,
            ) -> ToolOutcome {
                let observed = self.cancel_observed.clone();
                // Spawn background work that holds a copy of the tool token.
                tokio::spawn(async move {
                    cancel.cancelled().await;
                    observed.store(true, Ordering::SeqCst);
                });
                // Block forever — the ceiling will kill this future.
                std::future::pending::<ToolOutcome>().await
            }
        }

        let client = MockLlmClient::new(vec![
            vec![Ok(tool_use_event("t1", "bg_tool")), Ok(done())],
            vec![Ok(StreamEvent::TextDelta("session survived".into())), Ok(done())],
        ]);

        let tools = Arc::new(ToolRegistry::new([
            Arc::new(BackgroundWorkTool { cancel_observed: co_clone }) as Arc<dyn crate::tool::Tool>,
        ]));
        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            // Short ceiling: fires before the tool's infinite sleep.
            .with_tool_max_duration(Some(Duration::from_millis(50)))
            .build();

        let mut history = vec![Message::user("go")];
        let result = agent.run(&mut history, &NullSink, None, CancellationToken::new()).await;
        assert!(result.is_ok(), "session must survive a ceiling timeout");

        // Give the background task a moment to react to the cancellation signal.
        tokio::time::sleep(Duration::from_millis(150)).await;

        // Without fix: tool_cancel is only dropped (not cancelled), so the
        //   background task keeps waiting → flag stays false → test fails.
        // With fix: tool_cancel_handle.cancel() is called on ceiling →
        //   background task fires → flag set → test passes.
        assert!(
            cancel_observed.load(Ordering::SeqCst),
            "the tool's child cancellation token must be cancelled when the ceiling fires"
        );
    }

    // ── MINOR 4: steering inbox is reopened at the start of each run ─────────
    //
    // A natural stop seals the inbox via try_seal_empty().  Without
    // open_for_turn() at the start of run(), a second run starts sealed and all
    // operator steering is silently dropped forever after.
    #[tokio::test]
    async fn second_run_on_same_inbox_delivers_steering() {
        let steering = Arc::new(SteeringInbox::new());
        let sink = CollectingSink::new();

        // ── Run 1 ────────────────────────────────────────────────────────────
        let client1 = MockLlmClient::new(vec![vec![
            Ok(StreamEvent::TextDelta("run1".into())),
            Ok(done()),
        ]]);
        let tools1 = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));
        let agent1 = AgentLoopBuilder::new(client1, Arc::new(AllowAll), tools1)
            .with_steering(steering.clone())
            .with_tool_max_duration(None)
            .build();

        let mut history1 = vec![Message::user("go")];
        agent1.run(&mut history1, &sink, None, CancellationToken::new()).await.unwrap();
        sink.take(); // discard run-1 events

        // After run 1 the inbox is sealed (try_seal_empty succeeded).
        assert!(
            steering.enqueue("just-after-run1").is_none(),
            "inbox must be sealed after a completed run"
        );

        // ── Run 2 ────────────────────────────────────────────────────────────
        // A tool that enqueues a steering message; simulates an operator message
        // that arrives AFTER open_for_turn has unsealed the inbox.
        struct EnqueueTool(Arc<SteeringInbox>);
        #[async_trait]
        impl crate::tool::Tool for EnqueueTool {
            fn name(&self) -> &str { "enqueue_tool" }
            fn description(&self) -> &str { "enqueues steering" }
            fn input_schema_json(&self) -> &str { "{}" }
            fn is_read_only(&self) -> bool { true }
            async fn execute(
                &self,
                _: &serde_json::Value,
                _: &ToolContext,
                _: CancellationToken,
            ) -> ToolOutcome {
                // Without fix: inbox is still sealed → enqueue returns None → nothing injected.
                // With fix: open_for_turn at run start reopens the inbox → enqueue succeeds.
                let _ = self.0.enqueue("steer during run2");
                ToolResult::ok("done")
            }
        }

        let client2 = MockLlmClient::new(vec![
            // Iteration 0: tool call (enqueues steering).
            vec![Ok(tool_use_event("t1", "enqueue_tool")), Ok(done())],
            // Iteration 1: steering injected at 4b, then final text.
            vec![Ok(StreamEvent::TextDelta("run2 done".into())), Ok(done())],
        ]);
        let tools2 = Arc::new(ToolRegistry::new([
            Arc::new(EnqueueTool(steering.clone())) as Arc<dyn crate::tool::Tool>,
        ]));
        let agent2 = AgentLoopBuilder::new(client2, Arc::new(AllowAll), tools2)
            .with_steering(steering.clone())
            .with_tool_max_duration(None)
            .build();

        let mut history2 = vec![Message::user("go again")];
        agent2.run(&mut history2, &sink, None, CancellationToken::new()).await.unwrap();

        let events = sink.take();
        // Without fix: enqueue in the tool returned None (inbox sealed) → no delivery.
        // With fix: inbox was reopened → steering is delivered in iteration 1.
        assert!(
            events.iter().any(|e| matches!(e, AgentEvent::SteeringDelivered { .. })),
            "steering must be delivered in the second run; inbox must be reopened by open_for_turn"
        );
        let steering_in_history = history2
            .iter()
            .any(|m| m.role == Role::User && m.text().contains("steer during run2"));
        assert!(
            steering_in_history,
            "steering message must appear in run-2 history"
        );
    }

    // ── §PRIVACY withhold-on-interrupt ─────────────────────────────────────
    //
    // If a turn is interrupted (cancel fires) AFTER text has been streamed
    // but before the AgentResponse hook ran, the raw buffered text must NOT
    // be stored in history or emitted to the sink as the canonical response.
    // It is replaced by a notice so no partial LLM output leaks.
    #[tokio::test]
    async fn withheld_text_is_replaced_with_notice_on_interrupt() {
        let cancel = CancellationToken::new();
        let cancel_stream = cancel.clone();
        let sink = CollectingSink::new();

        // A client whose stream sends text, then cancels the outer token,
        // and then blocks forever (never sends Done).
        struct InterruptClient(CancellationToken);
        #[async_trait]
        impl coda_llm::LlmClient for InterruptClient {
            fn provider_id(&self) -> &str { "mock" }
            async fn stream(
                &self,
                _: coda_llm::ChatRequest,
            ) -> Result<coda_llm::ResponseStream, coda_llm::LlmError> {
                let cancel = self.0.clone();
                let (tx, rx) = tokio::sync::mpsc::channel(16);
                tokio::spawn(async move {
                    let _ = tx.send(Ok(StreamEvent::TextDelta("SENSITIVE_DATA".into()))).await;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    cancel.cancel(); // fire outer cancel mid-stream
                    // Never send Done — the stream just hangs.
                    std::future::pending::<()>().await
                });
                Ok(coda_llm::ResponseStream::new(rx))
            }
        }

        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));
        let agent = AgentLoopBuilder::new(Arc::new(InterruptClient(cancel_stream)), Arc::new(AllowAll), tools)
            .with_tool_max_duration(None)
            .build();

        let mut history = vec![Message::user("tell me a secret")];
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            agent.run(&mut history, &sink, None, cancel),
        )
        .await
        .expect("agent hung");

        // The run should return Cancelled.
        assert!(matches!(result, Err(AgentError::Cancelled)));

        // §PRIVACY: SENSITIVE_DATA must NOT appear in history.
        let sensitive_in_history = history.iter().any(|m| m.text().contains("SENSITIVE_DATA"));
        assert!(!sensitive_in_history, "§PRIVACY: withheld text must not appear in history");

        // A Warning event must be emitted to signal the withholding.
        let events = sink.take();
        let has_warning = events.iter().any(|e| {
            matches!(e, AgentEvent::Warning { message } if message.contains("withheld"))
        });
        assert!(has_warning, "a Warning event must signal the withholding to the sink");
    }

    // ── IMPORTANT 3: integration tests — loop + real built-in tools ──────────
    //
    // Before CRITICAL 1 was fixed, these tests failed with the symptom described:
    //   - todo_write: ctx.todos was None → store was never written → items() == 0
    //   - task_list:  ctx.task_manager was None → returned "Task manager is not available."
    //   - tool_search: ctx.all_tools was None → search over [] → "No matching tools found."
    //
    // After the fix, BatchContext carries the real service handles and
    // make_tool_context() populates ToolContext from them.

    /// `todo_write` run through AgentLoop persists to the injected TodoStore.
    #[tokio::test]
    async fn loop_todo_write_persists_to_store() {
        use crate::todos::TodoStore;
        use crate::tools::TodoWriteTool;

        let store = Arc::new(TodoStore::new());

        // The model requests one todo_write call, then stops.
        let client = MockLlmClient::new(vec![
            vec![
                Ok(StreamEvent::ToolUse(Content::ToolUse {
                    id: "tw1".into(),
                    name: "todo_write".into(),
                    input_json: r#"{"todos":[{"content":"Write tests","activeForm":"Writing tests","status":"in_progress"}]}"#.into(),
                    correlation: coda_llm::Correlation::default(),
                })),
                Ok(done()),
            ],
            // Second iteration: no tools → natural stop.
            vec![Ok(StreamEvent::TextDelta("done".into())), Ok(done())],
        ]);

        let tools = Arc::new(ToolRegistry::new([
            Arc::new(TodoWriteTool) as Arc<dyn crate::tool::Tool>,
        ]));

        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_todos(Arc::clone(&store))
            .with_tool_max_duration(None)
            .build();

        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();

        // Before CRITICAL 1 fix: store.items().is_empty() → test fails.
        // After fix: todo_write received a non-None ctx.todos and called store.set().
        let items = store.items();
        assert_eq!(items.len(), 1, "todo_write must persist to the injected store; got: {items:?}");
        assert_eq!(items[0].content, "Write tests");
    }

    /// `task_list` run through AgentLoop reaches the injected TaskManager (no "not available" error).
    #[tokio::test]
    async fn loop_task_list_reaches_task_manager() {
        use crate::tasks::TaskManager;
        use crate::tools::TaskListTool;

        let task_mgr = TaskManager::with_defaults("integration-test-session");

        let client = MockLlmClient::new(vec![
            vec![
                Ok(StreamEvent::ToolUse(Content::ToolUse {
                    id: "tl1".into(),
                    name: "task_list".into(),
                    input_json: "{}".into(),
                    correlation: coda_llm::Correlation::default(),
                })),
                Ok(done()),
            ],
            vec![Ok(StreamEvent::TextDelta("done".into())), Ok(done())],
        ]);

        let tools = Arc::new(ToolRegistry::new([
            Arc::new(TaskListTool) as Arc<dyn crate::tool::Tool>,
        ]));

        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_task_manager(Arc::clone(&task_mgr))
            .with_tool_max_duration(None)
            .build();

        let sink = CollectingSink::new();
        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &sink, None, CancellationToken::new()).await.unwrap();

        // Before CRITICAL 1 fix: ctx.task_manager was None → "Task manager is not available."
        // After fix: task_list sees the real manager and returns a success result.
        let events = sink.take();
        let task_list_result = events.iter().find(|e| {
            matches!(e, AgentEvent::ToolResult { tool_name, .. } if tool_name == "task_list")
        });
        assert!(task_list_result.is_some(), "task_list must produce a result event");
        if let Some(AgentEvent::ToolResult { content, is_error, .. }) = task_list_result {
            assert!(
                !is_error,
                "task_list must not error when manager is injected; got: {content}"
            );
            assert!(
                !content.contains("not available"),
                "task_list must not return 'not available' when manager is injected; got: {content}"
            );
        }
    }

    // ── Feature 2: Compaction wiring ────────────────────────────────────────
    //
    // The compaction service is wired into the agent loop for:
    //   - Proactive compaction: when token count exceeds threshold (goal-only).
    //   - Overflow compaction: when the LLM rejects the request due to context.

    /// Mock summariser that returns a canned, complete summary.
    struct MockFork(String);

    #[async_trait]
    impl crate::compaction::Summarizer for MockFork {
        async fn summarize(
            &self,
            _request: crate::compaction::SummaryRequest,
            _cancel: CancellationToken,
        ) -> Result<crate::compaction::SummaryResponse, crate::compaction::SummarizerError> {
            Ok(crate::compaction::SummaryResponse {
                text: self.0.clone(),
                stop_reason: Some("end_turn".into()),
                ..Default::default()
            })
        }
    }

    /// Compaction fires proactively for goal runs when token count exceeds threshold.
    ///
    /// Mutation-verified: comment out step 3 compaction block and this test
    /// fails (history length doesn't decrease).
    // ── The autonomy gate on the tool-calling path ──────────────────────────

    /// REGRESSION (hang): every autonomy check used to live behind the stop
    /// ladder, which is only reached when a turn calls NO tools. An agent that
    /// called a tool every turn — `cargo test` failing, then failing again,
    /// forever — reached none of them, and `max_iterations` is deliberately
    /// disabled for goal runs, so nothing bounded it at all.
    ///
    /// Drives the real `AgentLoop` with a model that only ever emits tool
    /// calls. Before the mid-turn gate this test did not terminate.
    #[tokio::test]
    async fn a_goal_run_that_only_calls_tools_still_terminates() {
        use crate::autonomy::{AutonomySupervisor, ForkedAgent, GoalBudget, GoalRetryPolicy};

        struct NeverDone;
        #[async_trait]
        impl ForkedAgent for NeverDone {
            async fn run(
                &self,
                _: &str,
                _: Vec<Message>,
                _: CancellationToken,
            ) -> anyhow::Result<String> {
                Ok("CONTINUE: not yet".to_owned())
            }
        }

        // The model asks for the identical failing call, over and over.
        let responses: Vec<_> = (0..60)
            .map(|_| vec![Ok(tool_use_event("t1", "tool_a")), Ok(done())])
            .collect();
        let client = MockLlmClient::new(responses);
        let log = Arc::new(Mutex::new(Vec::new()));
        let tools = Arc::new(ToolRegistry::new([dyn_tool(MockTool::new(
            "tool_a", false, log,
        ))]));
        let sink = CollectingSink::new();

        let goal = AutonomySupervisor::new(
            Box::new(NeverDone),
            "make the tests pass",
            // No ceiling on either dimension: the stuck detector is the only
            // thing that can stop this, which is exactly the claim under test.
            GoalBudget::new(None, None, 0.5, || Duration::ZERO),
            Some(GoalRetryPolicy::for_tests()),
        );

        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_tool_max_duration(None)
            .build();

        let mut history = vec![Message::user("go")];
        let status = tokio::time::timeout(
            Duration::from_secs(20),
            agent.run(&mut history, &sink, Some(goal), CancellationToken::new()),
        )
        .await
        .expect("a goal run that only calls tools must terminate, not hang")
        .expect("the run itself must not error");

        assert_eq!(
            status.outcome,
            crate::autonomy::GoalOutcome::Stalled,
            "a run looping on one tool call is stalled"
        );
        assert!(
            sink.take().iter().any(|e| matches!(
                e,
                AgentEvent::LimitReached { kind, .. } if kind == "goal.stalled"
            )),
            "the operator must be told why it stopped"
        );
    }

    /// The mirror: a goal run making genuine progress through tool calls must
    /// not be killed by the gate.
    #[tokio::test]
    async fn a_goal_run_making_progress_through_tools_is_not_stopped_early() {
        use crate::autonomy::{AutonomySupervisor, ForkedAgent, GoalBudget, GoalRetryPolicy};

        struct DoneAfterWork;
        #[async_trait]
        impl ForkedAgent for DoneAfterWork {
            async fn run(
                &self,
                _: &str,
                _: Vec<Message>,
                _: CancellationToken,
            ) -> anyhow::Result<String> {
                Ok("DONE".to_owned())
            }
        }

        // Three DISTINCT calls, then a text turn.
        let mut responses: Vec<_> = (0..3)
            .map(|i| vec![Ok(tool_use_event(&format!("t{i}"), "tool_a")), Ok(done())])
            .collect();
        responses.push(vec![Ok(StreamEvent::TextDelta("finished".into())), Ok(done())]);

        let client = MockLlmClient::new(responses);
        let log = Arc::new(Mutex::new(Vec::new()));
        let tools = Arc::new(ToolRegistry::new([dyn_tool(MockTool::new(
            "tool_a", true, log,
        ))]));

        let goal = AutonomySupervisor::new(
            Box::new(DoneAfterWork),
            "do the work",
            GoalBudget::new(None, None, 0.5, || Duration::ZERO),
            Some(GoalRetryPolicy::for_tests()),
        );

        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_tool_max_duration(None)
            .build();

        let mut history = vec![Message::user("go")];
        let status = agent
            .run(&mut history, &NullSink, Some(goal), CancellationToken::new())
            .await
            .expect("the run must succeed");

        assert_eq!(
            status.outcome,
            crate::autonomy::GoalOutcome::Met,
            "real work must be allowed to finish"
        );
    }

    #[tokio::test]
    async fn compaction_fires_proactively_when_over_threshold_in_goal_run() {
        use crate::compaction::CompactionService;
        use crate::autonomy::{ForkedAgent, GoalBudget, GoalRetryPolicy, AutonomySupervisor};

        let svc = Arc::new(CompactionService::new(Arc::new(MockFork("summary text".into()))));

        // Use a very small threshold so it's exceeded by normal messages.
        let policy = crate::compaction::CompactionPolicy { token_threshold: 1, ..Default::default() };

        // Goal judge always returns DONE.
        struct DoneJudge;
        #[async_trait]
        impl ForkedAgent for DoneJudge {
            async fn run(&self, _: &str, _: Vec<Message>, _: CancellationToken) -> anyhow::Result<String> {
                Ok("DONE".to_owned())
            }
        }

        let client = MockLlmClient::new(vec![vec![
            Ok(StreamEvent::TextDelta("ok".into())),
            Ok(done()),
        ]]);
        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));
        let sink = CollectingSink::new();

        let goal = AutonomySupervisor::new(
            Box::new(DoneJudge),
            "test goal",
            GoalBudget::new(None, Some(3), 0.5, || Duration::ZERO),
            Some(GoalRetryPolicy::for_tests()),
        );

        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_compaction_service(svc)
            .with_compaction_policy(policy)
            .with_tool_max_duration(None)
            .build();

        // Build a history that's large enough to exceed the tiny threshold,
        // and long enough to have something ahead of the protected tail (the
        // last two exchanges): a bulky early exchange that cannot join it.
        let mut history = vec![
            Message::user(format!("early context {}", "e".repeat(80_000))),
            Message::assistant("noted"),
            Message::user("prompt"),
            Message::assistant("previous response that is long enough to trigger compaction"),
            Message::user("a second prompt"),
            Message::assistant("a second response, also long enough to matter"),
        ];
        agent.run(&mut history, &sink, Some(goal), CancellationToken::new()).await.unwrap();

        // After compaction: history must contain the summary pair (2 messages: user summary + assistant ack).
        // The summary message contains our mock summary text.
        let has_summary = history.iter().any(|m| m.text().contains("summary text"));
        assert!(has_summary, "history must contain the compaction summary after proactive compaction");
    }

    /// The bug this replaced: proactive compaction was gated on
    /// `goal.is_some()`, so an ordinary interactive session never compacted at
    /// all. History grew until the provider refused the request, and only the
    /// overflow-retry path rescued it — after a failed round trip.
    ///
    /// The C# engine ran this check pre-turn unconditionally; so does this.
    #[tokio::test]
    async fn compaction_fires_in_an_ordinary_turn_with_no_goal() {
        use crate::compaction::CompactionService;

        let svc = Arc::new(CompactionService::new(Arc::new(MockFork("summary text".into()))));
        let policy = crate::compaction::CompactionPolicy { token_threshold: 1, ..Default::default() };

        let client = MockLlmClient::new(vec![vec![
            Ok(StreamEvent::TextDelta("ok".into())),
            Ok(done()),
        ]]);
        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));
        let sink = NullSink;

        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_compaction_service(svc)
            .with_compaction_policy(policy)
            .with_tool_max_duration(None)
            .build();

        let mut history = vec![
            // Bulky enough that this exchange cannot join the protected tail,
            // so the BUG 8 tool result below lands in the summarised head.
            Message::user(format!("prompt {}", "e".repeat(80_000))),
            // The BUG 8 shape: a tool result whose multi-byte character
            // straddles the summariser preview's 4,096-byte cut. This is the
            // end-to-end case — proactive compaction renders this history for
            // the summariser, and a byte slice here panicked before any
            // provider request was made, taking the whole turn down with it.
            Message::new(
                coda_llm::Role::User,
                vec![coda_llm::Content::ToolResult {
                    tool_use_id: "call-1".into(),
                    content: format!("{}\u{2500}tail", "a".repeat(4_095)),
                    is_error: false,
                    correlation: Default::default(),
                    status: None,
                }],
            ),
            Message::assistant("previous response that is long enough to trigger compaction"),
            Message::user("a second prompt"),
            Message::assistant("a second response"),
            Message::user("a third prompt"),
            Message::assistant("a third response"),
        ];

        // No goal — this is the ordinary interactive path.
        agent.run(&mut history, &sink, None, CancellationToken::new()).await.unwrap();

        assert!(
            history.iter().any(|m| m.text().contains("summary text")),
            "an ordinary turn must compact once it is over the threshold: {history:?}",
        );
    }

    /// A scripted summariser: records every request's text, runs `on_call`,
    /// then returns `reply`.
    struct ScriptedSummarizer {
        inputs: Mutex<Vec<String>>,
        on_call: Box<dyn Fn(&CancellationToken) + Send + Sync>,
        reply: Result<crate::compaction::SummaryResponse, crate::compaction::SummarizerError>,
    }

    impl ScriptedSummarizer {
        fn new(
            reply: Result<crate::compaction::SummaryResponse, crate::compaction::SummarizerError>,
        ) -> Self {
            Self { inputs: Mutex::new(Vec::new()), on_call: Box::new(|_| {}), reply }
        }

        fn complete(text: &str) -> Self {
            Self::new(Ok(crate::compaction::SummaryResponse {
                text: text.into(),
                stop_reason: Some("end_turn".into()),
                ..Default::default()
            }))
        }

        fn calls(&self) -> usize {
            self.inputs.lock().unwrap().len()
        }
    }

    #[async_trait]
    impl crate::compaction::Summarizer for ScriptedSummarizer {
        async fn summarize(
            &self,
            request: crate::compaction::SummaryRequest,
            cancel: CancellationToken,
        ) -> Result<crate::compaction::SummaryResponse, crate::compaction::SummarizerError> {
            let text = request.messages.iter().map(Message::text).collect::<Vec<_>>().join("\n");
            self.inputs.lock().unwrap().push(format!("{}\n{text}", request.system));
            (self.on_call)(&cancel);
            self.reply.clone()
        }
    }

    fn compaction_reports(events: Vec<AgentEvent>) -> Vec<crate::compaction::CompactionReport> {
        events
            .into_iter()
            .filter_map(|e| match e {
                AgentEvent::Compaction { report } => Some(report),
                _ => None,
            })
            .collect()
    }

    /// A response that reports no usage, so the occupancy stays a full
    /// estimate rather than re-anchoring on the mock's tiny numbers.
    fn done_without_usage() -> StreamEvent {
        StreamEvent::Done { stop_reason: Some("end_turn".into()), usage: Usage::ZERO }
    }

    /// A compaction that keeps failing must not re-run (up to two summariser
    /// calls) on every loop iteration: a failure blocks the trigger until
    /// occupancy grows by a further threshold, like a declined compaction —
    /// and the failure is visible, not silent.
    #[tokio::test]
    async fn failed_compaction_is_visible_and_not_retried_every_iteration() {
        use crate::compaction::CompactionService;

        let summarizer = Arc::new(ScriptedSummarizer::new(Ok(crate::compaction::SummaryResponse {
            text: "partial summary".into(),
            stop_reason: Some("max_tokens".into()),
            ..Default::default()
        })));
        let svc = Arc::new(CompactionService::new(summarizer.clone()));
        let policy =
            crate::compaction::CompactionPolicy { token_threshold: 1_000, ..Default::default() };

        let client = MockLlmClient::new(vec![
            vec![Ok(tool_use_event("t1", "tool_a")), Ok(done_without_usage())],
            vec![Ok(tool_use_event("t2", "tool_a")), Ok(done_without_usage())],
            vec![Ok(StreamEvent::TextDelta("finished".into())), Ok(done_without_usage())],
        ]);
        let log = Arc::new(Mutex::new(Vec::new()));
        let tools = Arc::new(ToolRegistry::new([dyn_tool(MockTool::new("tool_a", true, log.clone()))]));

        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_compaction_service(svc)
            .with_compaction_policy(policy)
            .with_tool_max_duration(None)
            .build();

        let first = format!("early context {}", "e".repeat(80_000));
        let mut history = vec![
            Message::user(first.clone()),
            Message::assistant("noted"),
            Message::user("a second prompt"),
            Message::assistant("a second response"),
            Message::user("a third prompt"),
        ];
        let sink = CollectingSink::new();
        agent.run(&mut history, &sink, None, CancellationToken::new()).await.unwrap();

        assert_eq!(log.lock().unwrap().len(), 2, "both tool iterations ran");
        assert_eq!(
            summarizer.calls(),
            2,
            "one attempt and one retry in the first iteration, then suppressed"
        );
        let reports = compaction_reports(sink.take());
        assert_eq!(reports.len(), 1, "one visible outcome: {reports:?}");
        assert_eq!((reports[0].outcome, reports[0].reason), ("failed", Some("summary_truncated")));
        assert_eq!(reports[0].threshold, Some(1_000));
        assert!(history.iter().any(|m| m.text() == first), "the original first message survives");
    }

    /// A summariser whose first `failures` calls are truncated (a failure)
    /// and whose later calls complete.
    struct FailThenSucceedSummarizer {
        failures: usize,
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl crate::compaction::Summarizer for FailThenSucceedSummarizer {
        async fn summarize(
            &self,
            _: crate::compaction::SummaryRequest,
            _: CancellationToken,
        ) -> Result<crate::compaction::SummaryResponse, crate::compaction::SummarizerError> {
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let stop = if n < self.failures { "max_tokens" } else { "end_turn" };
            Ok(crate::compaction::SummaryResponse {
                text: format!("summary {n}"),
                stop_reason: Some(stop.into()),
                ..Default::default()
            })
        }
    }

    /// A read-only tool whose `n`th call queues the `n`th scripted steering
    /// message, so each later iteration opens a new exchange of known size.
    struct SteerScriptTool {
        inbox: Arc<SteeringInbox>,
        steers: Mutex<std::collections::VecDeque<String>>,
    }

    #[async_trait]
    impl crate::tool::Tool for SteerScriptTool {
        fn name(&self) -> &str {
            "steer_script"
        }
        fn description(&self) -> &str {
            "queues the next scripted steering message"
        }
        fn input_schema_json(&self) -> &str {
            "{}"
        }
        fn is_read_only(&self) -> bool {
            true
        }
        async fn execute(
            &self,
            _: &serde_json::Value,
            _: &ToolContext,
            _: CancellationToken,
        ) -> ToolOutcome {
            if let Some(text) = self.steers.lock().unwrap().pop_front() {
                self.inbox.enqueue(&text).expect("the inbox is open during a run");
            }
            ToolResult::ok("ok")
        }
    }

    /// A failed compaction leaves a suppression mark; a later compaction that
    /// brings occupancy back under the threshold must clear it, or the next
    /// growth past the threshold would stay suppressed until it exceeded the
    /// stale mark by a further full threshold.
    #[tokio::test]
    async fn effective_compaction_clears_an_earlier_failure_suppression() {
        use crate::compaction::CompactionService;

        let summarizer = Arc::new(FailThenSucceedSummarizer {
            failures: 2,
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let svc = Arc::new(CompactionService::new(summarizer.clone()));
        let threshold = 20_000;
        let policy =
            crate::compaction::CompactionPolicy { token_threshold: threshold, ..Default::default() };

        // Token sizes (chars / 4), the threshold being 20k:
        // - iteration 0: ~25k (the early context) → fails; suppressed to ~45k.
        // - iterations 1-3: S1 (18k), S2 (tiny) keep it at ~43k: suppressed.
        // - iteration 4: S3 (3k) takes it to ~46k → compacts; S1's exchange
        //   is summarised (it would push the tail past its 16k target), so
        //   occupancy drops to ~3k, under the threshold.
        // - iteration 5: S4 (20k) takes it to ~23k: over the threshold, but
        //   under the stale ~45k mark — it compacts only if the mark cleared.
        let steering = Arc::new(SteeringInbox::new());
        let steers = [
            format!("S1 {}", "a".repeat(72_000)),
            "S2".to_string(),
            format!("S3 {}", "c".repeat(12_000)),
            format!("S4 {}", "d".repeat(80_000)),
        ];
        let tool: Arc<dyn crate::tool::Tool> = Arc::new(SteerScriptTool {
            inbox: steering.clone(),
            steers: Mutex::new(steers.into_iter().collect()),
        });
        let tools = Arc::new(ToolRegistry::new([tool]));

        let mut script: Vec<_> = (1..=5)
            .map(|i| {
                vec![Ok(tool_use_event(&format!("t{i}"), "steer_script")), Ok(done_without_usage())]
            })
            .collect();
        script.push(vec![Ok(StreamEvent::TextDelta("finished".into())), Ok(done_without_usage())]);
        let client = MockLlmClient::new(script);

        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_compaction_service(svc)
            .with_compaction_policy(policy)
            .with_steering(steering)
            .with_tool_max_duration(None)
            .build();

        let mut history = vec![
            Message::user(format!("early context {}", "e".repeat(100_000))),
            Message::assistant("noted"),
            Message::user("a second prompt"),
            Message::assistant("a second response"),
            Message::user("a third prompt"),
        ];
        let sink = CollectingSink::new();
        agent.run(&mut history, &sink, None, CancellationToken::new()).await.unwrap();

        let outcomes: Vec<_> =
            compaction_reports(sink.take()).into_iter().map(|r| r.outcome).collect();
        assert_eq!(
            outcomes,
            ["failed", "compacted", "compacted"],
            "fail (suppressing), compact once past the mark, then again once over the threshold"
        );
        assert_eq!(summarizer.calls.load(std::sync::atomic::Ordering::SeqCst), 4);
    }

    /// A tool registry used to make the request overhead large.
    struct BigSchemaTool {
        name: String,
        schema: String,
    }

    #[async_trait]
    impl crate::tool::Tool for BigSchemaTool {
        fn name(&self) -> &str {
            &self.name
        }
        fn description(&self) -> &str {
            "a tool with a large schema"
        }
        fn input_schema_json(&self) -> &str {
            &self.schema
        }
        fn is_read_only(&self) -> bool {
            true
        }
        async fn execute(
            &self,
            _: &serde_json::Value,
            _: &ToolContext,
            _: CancellationToken,
        ) -> ToolOutcome {
            ToolResult::ok("ok")
        }
    }

    /// BUG-3: the trigger used to see message bytes only, so a session whose
    /// system prompt and tool schemas filled most of the window never
    /// compacted until the provider refused the request.
    #[tokio::test]
    async fn tool_schemas_trigger_compaction_even_with_small_history() {
        use crate::compaction::CompactionService;

        let summarizer = Arc::new(ScriptedSummarizer::complete("summary text"));
        let svc = Arc::new(CompactionService::new(summarizer.clone()));
        let threshold = 30_000;
        let policy =
            crate::compaction::CompactionPolicy { token_threshold: threshold, ..Default::default() };

        let tools: Vec<Arc<dyn crate::tool::Tool>> = (0..30)
            .map(|i| {
                Arc::new(BigSchemaTool { name: format!("big_{i}"), schema: "x".repeat(4_100) })
                    as Arc<dyn crate::tool::Tool>
            })
            .collect();
        let tools = Arc::new(ToolRegistry::new(tools));
        let schema_chars: usize = tools
            .definitions()
            .iter()
            .map(|t| t.name.len() + t.description.len() + t.input_schema_json.len())
            .sum();
        assert!(schema_chars > 120_000);

        let client = MockLlmClient::new(vec![vec![
            Ok(StreamEvent::TextDelta("ok".into())),
            Ok(done()),
        ]]);
        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_compaction_service(svc)
            .with_compaction_policy(policy)
            .with_tool_max_duration(None)
            .build();

        let mut history = vec![
            Message::user(format!("early context {}", "e".repeat(70_000))),
            Message::assistant("noted"),
            Message::user("a second prompt"),
            Message::assistant("a second response"),
            Message::user("a third prompt"),
        ];
        assert!(TokenEstimator::estimate(&history) < threshold, "messages alone stay under");

        let sink = CollectingSink::new();
        agent.run(&mut history, &sink, None, CancellationToken::new()).await.unwrap();

        assert_eq!(summarizer.calls(), 1, "the full request was over the threshold");
        let reports = compaction_reports(sink.take());
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].outcome, "compacted");
        assert!(reports[0].estimated_tokens > threshold as u64);
        assert!(history.iter().any(|m| m.text().contains("summary text")));
    }

    /// Steering and main-inbox items that arrive while the summariser works
    /// stay queued, are never summarised, and are appended once, after the
    /// compacted history.
    #[tokio::test]
    async fn steering_arriving_during_compaction_is_delivered_once_in_order() {
        use crate::compaction::CompactionService;

        let steering = Arc::new(SteeringInbox::new());
        let bus = Arc::new(crate::message::MessageBus::new());
        let mut summarizer = ScriptedSummarizer::complete("summary text");
        let (inbox, main) = (steering.clone(), bus.clone());
        summarizer.on_call = Box::new(move |_| {
            inbox.enqueue("STEER-1").expect("the inbox is open during a run");
            main.publish_main(&subagent_source("t1", "worker"), "MAIN-1", None, None).unwrap();
        });
        let summarizer = Arc::new(summarizer);
        let svc = Arc::new(CompactionService::new(summarizer.clone()));
        let policy =
            crate::compaction::CompactionPolicy { token_threshold: 10_000, ..Default::default() };

        let client = MockLlmClient::new(vec![vec![
            Ok(StreamEvent::TextDelta("ok".into())),
            Ok(done()),
        ]]);
        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));
        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_compaction_service(svc)
            .with_compaction_policy(policy)
            .with_steering(steering.clone())
            .with_message_bus(bus.clone())
            .with_main_context()
            .with_tool_max_duration(None)
            .build();

        let mut history = vec![
            Message::user(format!("early context {}", "e".repeat(80_000))),
            Message::assistant("noted"),
            Message::user("a second prompt"),
            Message::assistant("a second response"),
            Message::user("a third prompt"),
        ];
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();

        assert_eq!(summarizer.calls(), 1);
        let position = |needle: &str| {
            let hits: Vec<usize> = history
                .iter()
                .enumerate()
                .filter(|(_, m)| m.text().contains(needle))
                .map(|(i, _)| i)
                .collect();
            assert_eq!(hits.len(), 1, "{needle} must appear exactly once: {history:?}");
            hits[0]
        };
        let checkpoint = position("summary text");
        let tail_end = position("a third prompt");
        let steer = position("STEER-1");
        let main_item = position("MAIN-1");
        assert!(checkpoint < tail_end && tail_end < steer, "{history:?}");
        assert!(steer < main_item, "steering is drained before the main inbox");
        assert!(
            summarizer.inputs.lock().unwrap().iter().all(|i| !i.contains("STEER-1") && !i.contains("MAIN-1")),
            "nothing that arrived during compaction is summarised"
        );
    }

    #[tokio::test]
    async fn cancel_during_compaction_keeps_history() {
        use crate::compaction::CompactionService;

        let mut summarizer =
            ScriptedSummarizer::new(Err(crate::compaction::SummarizerError::Cancelled));
        summarizer.on_call = Box::new(|cancel| cancel.cancel());
        let svc = Arc::new(CompactionService::new(Arc::new(summarizer)));
        let policy =
            crate::compaction::CompactionPolicy { token_threshold: 1_000, ..Default::default() };

        let client = MockLlmClient::new(vec![vec![
            Ok(StreamEvent::TextDelta("never reached".into())),
            Ok(done()),
        ]]);
        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));
        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_compaction_service(svc)
            .with_compaction_policy(policy)
            .with_tool_max_duration(None)
            .build();

        let original = vec![
            Message::user(format!("early context {}", "e".repeat(80_000))),
            Message::assistant("noted"),
            Message::user("a second prompt"),
            Message::assistant("a second response"),
            Message::user("a third prompt"),
        ];
        let mut history = original.clone();
        let sink = CollectingSink::new();
        let result = agent.run(&mut history, &sink, None, CancellationToken::new()).await;

        assert!(matches!(result, Err(AgentError::Cancelled)), "{result:?}");
        assert!(
            original.iter().all(|m| history.contains(m)),
            "every original message is still present"
        );
        let reports = compaction_reports(sink.take());
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].outcome, "cancelled");
    }

    /// A fixed threshold cannot suit every model: 50k against a 1.1M window
    /// would summarise a conversation using four per cent of the space it has.
    #[test]
    fn the_threshold_scales_with_the_model_context_window() {
        use crate::compaction::{
            CompactionPolicy, DEFAULT_COMPACT_RATIO, DEFAULT_CONTEXT_WINDOW,
        };

        // The default is a fraction of the window, not the window less a
        // reply: the estimator cannot see the system prompt or the tool
        // schemas, so the trigger has to leave room for what it cannot measure.
        assert_eq!(
            CompactionPolicy::for_context_window(Some(200_000)).token_threshold,
            160_000,
        );
        assert_eq!(
            CompactionPolicy::for_context_window(Some(1_000_000)).token_threshold,
            800_000,
        );

        // An explicit value wins over the window fraction: that is how a
        // threshold is pinned regardless of which model is active.
        assert_eq!(CompactionPolicy::resolve_threshold(50_000, Some(1_000_000), None), 50_000);

        // Unknown window falls back conservatively rather than assuming a big
        // one, which would let history grow past a small model's real limit.
        assert_eq!(
            CompactionPolicy::for_context_window(None).token_threshold,
            (DEFAULT_CONTEXT_WINDOW as f64 * DEFAULT_COMPACT_RATIO) as usize,
        );

        // A window smaller than the reserve must not underflow, nor produce a
        // zero (which reads as "disabled"), nor exceed the window itself — a
        // threshold above the window never fires, so it disables compaction
        // just as surely as a zero does.
        let degenerate = CompactionPolicy::resolve_threshold(0, Some(4_000), Some(8_192));
        assert!(degenerate > 0, "a threshold of zero reads as disabled");
        assert!(degenerate <= 4_000, "a threshold above the window can never fire");
    }

    /// The trigger is expressible as a percentage or as headroom, and the
    /// reply reserve caps both — but only where the window is too small for
    /// the fraction to leave room to answer.
    #[test]
    fn the_threshold_honours_a_configured_ratio_or_free_token_budget() {
        use crate::compaction::{CompactionPolicy, CompactionTrigger};

        let resolve = |trigger, window, reserve| {
            CompactionPolicy::resolve_threshold_with(trigger, Some(window), reserve)
        };

        // A percentage of the window.
        assert_eq!(resolve(CompactionTrigger::ratio(0.90), 200_000, None), 180_000);
        assert_eq!(resolve(CompactionTrigger::ratio(0.50), 200_000, None), 100_000);

        // The same decision expressed as headroom.
        assert_eq!(resolve(CompactionTrigger::free_tokens(40_000), 200_000, None), 160_000);

        // A reply reserve smaller than the headroom the ratio already leaves
        // changes nothing: 80% of 200k keeps 40k free, far beyond the 4k the
        // loop asks for, so the configured fraction stands.
        assert_eq!(resolve(CompactionTrigger::default(), 200_000, Some(4_096)), 160_000);

        // It binds only when the fraction would not leave room to answer: 80%
        // of 16k keeps 3.2k, less than the 4k reply.
        assert_eq!(resolve(CompactionTrigger::default(), 16_000, Some(4_096)), 11_904);

        // And when it binds, it genuinely leaves the reply its room — the cap
        // is not allowed to be overridden by the floor, which would hand back
        // a threshold at or above the window and so never fire at all.
        let small = resolve(CompactionTrigger::default(), 8_000, Some(4_096));
        assert_eq!(small, 3_904, "80% of 8k is 6.4k, which is not a reply");
        assert!(8_000 - small >= 4_096, "the reply must keep its reserve");

        // Headroom that would leave less than the floor to work in is a
        // mistake, not a budget: it falls back to the ratio rather than
        // pinning the threshold low enough to summarise every few exchanges.
        // Reachable without a silly number — the window is re-derived from the
        // active model, so a value sized for a 1M window lands on a 128k one.
        assert_eq!(resolve(CompactionTrigger::free_tokens(150_000), 128_000, None), 102_400);
        assert_eq!(resolve(CompactionTrigger::free_tokens(199_900), 200_000, None), 160_000);

        // A ratio a percentage cannot mean falls back to the default rather
        // than disabling compaction or exceeding the window.
        for nonsense in [0.0, -0.5, 1.5, f64::NAN, f64::INFINITY] {
            assert_eq!(
                resolve(CompactionTrigger::ratio(nonsense), 200_000, None),
                160_000,
                "ratio {nonsense} must fall back to the default",
            );
        }

        // An absolute pin outranks both.
        assert_eq!(
            resolve(
                CompactionTrigger { tokens: 50_000, ratio: Some(0.9), free_tokens: Some(1) },
                200_000,
                None,
            ),
            50_000,
        );

        // A pin is still held to the floor and the reply cap: one above the
        // window would never fire, and one of a few hundred tokens would
        // summarise after every exchange.
        let pin = |tokens| CompactionTrigger { tokens, ..CompactionTrigger::default() };
        assert_eq!(resolve(pin(120_000), 200_000, Some(4_096)), 120_000);
        assert_eq!(resolve(pin(500_000), 200_000, Some(4_096)), 195_904);
        assert_eq!(resolve(pin(1_000), 200_000, None), 8_000);
    }

    /// When threshold is 0, compaction is disabled.
    ///
    /// Mirrors C# `CodaSession_does_not_auto_compact_when_threshold_is_zero`.
    #[tokio::test]
    async fn compaction_disabled_when_threshold_is_zero() {
        use crate::compaction::{CompactionService, CompactionPolicy};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let fork_call_count = Arc::new(AtomicUsize::new(0));
        let cnt = fork_call_count.clone();

        struct CountingFork(Arc<AtomicUsize>);
        #[async_trait]
        impl crate::compaction::Summarizer for CountingFork {
            async fn summarize(
                &self,
                _: crate::compaction::SummaryRequest,
                _: CancellationToken,
            ) -> Result<crate::compaction::SummaryResponse, crate::compaction::SummarizerError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(crate::compaction::SummaryResponse {
                    text: "summary".to_owned(),
                    stop_reason: Some("end_turn".into()),
                    ..Default::default()
                })
            }
        }

        let svc = Arc::new(CompactionService::new(Arc::new(CountingFork(cnt))));
        let policy = CompactionPolicy { token_threshold: 0, ..Default::default() }; // disabled

        use crate::autonomy::{ForkedAgent, GoalBudget, GoalRetryPolicy, AutonomySupervisor};
        struct DoneJudge;
        #[async_trait]
        impl ForkedAgent for DoneJudge {
            async fn run(&self, _: &str, _: Vec<Message>, _: CancellationToken) -> anyhow::Result<String> {
                Ok("DONE".to_owned())
            }
        }

        let client = MockLlmClient::new(vec![vec![
            Ok(StreamEvent::TextDelta("done".into())),
            Ok(done()),
        ]]);
        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));
        let goal = AutonomySupervisor::new(
            Box::new(DoneJudge),
            "test",
            GoalBudget::new(None, Some(3), 0.5, || Duration::ZERO),
            Some(GoalRetryPolicy::for_tests()),
        );

        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_compaction_service(svc)
            .with_compaction_policy(policy) // threshold=0 disables
            .with_tool_max_duration(None)
            .build();

        let mut history = vec![
            Message::user(format!("big context {}", "e".repeat(80_000))),
            Message::assistant("noted"),
            Message::user("prompt"),
            Message::assistant("response"),
            Message::user("another prompt"),
        ];
        agent.run(&mut history, &NullSink, Some(goal), CancellationToken::new()).await.unwrap();

        assert_eq!(
            fork_call_count.load(Ordering::SeqCst),
            0,
            "with threshold=0, compaction must not fire"
        );
    }

    /// If compaction fails (empty summarizer reply), history is preserved intact.
    ///
    /// Mirrors C# invariant: a failed compaction must not corrupt history.
    #[tokio::test]
    async fn compaction_failure_preserves_original_history() {
        use crate::compaction::{CompactionLimits, CompactionService, CompactionTriggerKind};

        struct EmptyFork;
        #[async_trait]
        impl crate::compaction::Summarizer for EmptyFork {
            async fn summarize(
                &self,
                _: crate::compaction::SummaryRequest,
                _: CancellationToken,
            ) -> Result<crate::compaction::SummaryResponse, crate::compaction::SummarizerError> {
                // A normal stop with no text → empty summary → failure.
                Ok(crate::compaction::SummaryResponse {
                    stop_reason: Some("end_turn".into()),
                    ..Default::default()
                })
            }
        }

        let svc = Arc::new(CompactionService::new(Arc::new(EmptyFork)));
        // Three exchanges, the first too bulky for the protected tail, so
        // there is something to summarise and the empty reply is reached.
        let history = vec![
            Message::user(format!("original prompt {}", "e".repeat(80_000))),
            Message::assistant("original response"),
            Message::user("second prompt"),
            Message::assistant("second response"),
            Message::user("third prompt"),
            Message::assistant("third response"),
        ];
        let mut h = history.clone();
        let tracker = OccupancyTracker::new();
        let sink = CollectingSink::new();
        let step = compact_history(
            CompactionCall {
                svc: &svc,
                hook_runner: None,
                tracker: &tracker,
                trigger: CompactionTriggerKind::Auto,
                limits: CompactionLimits::default(),
                threshold: 1,
                projection: Projection { tokens: 20_000, measured: None, full_estimate: 20_000 },
            },
            &mut h,
            &sink,
            CancellationToken::new(),
        )
        .await;

        assert_eq!(step, CompactStep::Failed, "an empty summary is a failure");
        assert_eq!(h, history, "history must be preserved on compaction failure");
        let reports: Vec<_> = sink
            .take()
            .into_iter()
            .filter_map(|e| match e {
                AgentEvent::Compaction { report } => Some(report),
                _ => None,
            })
            .collect();
        assert_eq!(reports.len(), 1);
        assert_eq!((reports[0].outcome, reports[0].reason), ("failed", Some("summary_empty")));
        assert_eq!(reports[0].threshold, Some(1));
        assert_eq!(reports[0].estimated_tokens, 20_000);
    }

    // ── Feature 3: AgentResponse hook mutation ──────────────────────────────

    /// Simple fixed-response executor for hook tests.
    struct FixedHookExecutor(String);

    #[async_trait]
    impl crate::hooks::runner::HookExecutor for FixedHookExecutor {
        async fn exec(
            &self,
            _command: &str,
            _payload: &str,
            _cancel: CancellationToken,
        ) -> anyhow::Result<(i32, String, String)> {
            Ok((0, self.0.clone(), String::new()))
        }
    }

    fn make_agent_response_hook_runner(response_json: &str) -> Arc<crate::hooks::HookRunner> {
        use crate::hooks::{HookScope, UserHook};
        let h = UserHook {
            event: "AgentResponse".into(),
            command: Some("check.sh".into()),
            matcher: None,
            timeout_seconds: None,
            fail_open: None,
            unattended_decision: None,
            allow_system_prompt_replace: false,
            mutates: Some(vec!["modifiedResponse".into(), "displayContent".into()]),
            handler_type: None,
            url: None,
            hook_prompt: None,
            agent_type: None,
            enabled: true,
            scope: HookScope::User,
            plugin_origin: None,
            env: Default::default(),
        };
        Arc::new(crate::hooks::HookRunner::with_executor(
            vec![h],
            Arc::new(FixedHookExecutor(response_json.to_owned())),
        ))
    }

    /// AgentResponse hook: modifiedResponse mutates history and emits ResponseRewritten.
    ///
    /// Mutation-verified: remove `replace_last_assistant_text` call and this test
    /// fails (history still has original text).
    #[tokio::test]
    async fn agent_response_hook_modified_response_mutates_history() {
        let hook_runner = make_agent_response_hook_runner(
            r#"{"hookSpecificOutput":{"modifiedResponse":"HOOKED RESPONSE"}}"#,
        );

        let client = MockLlmClient::new(vec![vec![
            Ok(StreamEvent::TextDelta("original response".into())),
            Ok(done()),
        ]]);
        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));
        let sink = CollectingSink::new();

        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_hook_runner(hook_runner)
            .with_tool_max_duration(None)
            .build();

        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &sink, None, CancellationToken::new()).await.unwrap();

        // History must contain the modified response, not the original.
        let last_assistant_text = history
            .iter()
            .rev()
            .find(|m| m.role == Role::Assistant)
            .map(|m| m.text())
            .unwrap_or_default();
        assert_eq!(
            last_assistant_text, "HOOKED RESPONSE",
            "modifiedResponse must replace the assistant text in history"
        );

        // ResponseRewritten event must be emitted.
        let events = sink.take();
        let rr = events.iter().find(|e| matches!(e, AgentEvent::ResponseRewritten { .. }));
        assert!(rr.is_some(), "ResponseRewritten event must be emitted");
        if let Some(AgentEvent::ResponseRewritten {
            original_response,
            display_content,
            modified_response,
            ..
        }) = rr
        {
            assert_eq!(original_response, "original response");
            assert_eq!(display_content, "HOOKED RESPONSE"); // fallback to modifiedResponse
            assert_eq!(modified_response.as_deref(), Some("HOOKED RESPONSE"));
        }
    }

    /// AgentResponse hook: displayContent only does not mutate history.
    #[tokio::test]
    async fn agent_response_hook_display_content_only_does_not_mutate_history() {
        let hook_runner = make_agent_response_hook_runner(
            r#"{"hookSpecificOutput":{"displayContent":"DISPLAY ONLY"}}"#,
        );

        let client = MockLlmClient::new(vec![vec![
            Ok(StreamEvent::TextDelta("original".into())),
            Ok(done()),
        ]]);
        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));
        let sink = CollectingSink::new();

        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_hook_runner(hook_runner)
            .with_tool_max_duration(None)
            .build();

        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &sink, None, CancellationToken::new()).await.unwrap();

        // History must still have the original text (only displayContent was set).
        let last = history
            .iter()
            .rev()
            .find(|m| m.role == Role::Assistant)
            .map(|m| m.text())
            .unwrap_or_default();
        assert_eq!(last, "original", "displayContent-only must not mutate history");

        let events = sink.take();
        let rr = events.iter().find(|e| matches!(e, AgentEvent::ResponseRewritten { .. }));
        assert!(rr.is_some(), "ResponseRewritten must be emitted when displayContent is set");
        if let Some(AgentEvent::ResponseRewritten { display_content, modified_response, .. }) = rr {
            assert_eq!(display_content, "DISPLAY ONLY");
            assert!(modified_response.is_none(), "modifiedResponse must be None for display-only hook");
        }
    }

    /// AgentResponse hook: both displayContent and modifiedResponse → displayContent shown.
    #[tokio::test]
    async fn agent_response_hook_display_content_takes_priority_over_modified_response() {
        let hook_runner = make_agent_response_hook_runner(
            r#"{"hookSpecificOutput":{"modifiedResponse":"FOR_HISTORY","displayContent":"FOR_USER"}}"#,
        );

        let client = MockLlmClient::new(vec![vec![
            Ok(StreamEvent::TextDelta("original".into())),
            Ok(done()),
        ]]);
        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));
        let sink = CollectingSink::new();

        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_hook_runner(hook_runner)
            .with_tool_max_duration(None)
            .build();

        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &sink, None, CancellationToken::new()).await.unwrap();

        let events = sink.take();
        let rr = events.iter().find(|e| matches!(e, AgentEvent::ResponseRewritten { .. }));
        if let Some(AgentEvent::ResponseRewritten { display_content, modified_response, .. }) = rr {
            assert_eq!(display_content, "FOR_USER", "displayContent must take priority for display");
            assert_eq!(modified_response.as_deref(), Some("FOR_HISTORY"), "modifiedResponse stored");
        } else {
            panic!("ResponseRewritten event not found");
        }
    }

    /// AgentResponse hook: no change means no ResponseRewritten event.
    #[tokio::test]
    async fn agent_response_hook_no_change_emits_no_event() {
        // Hook returns empty JSON (no modifications).
        let hook_runner = make_agent_response_hook_runner("{}");

        let client = MockLlmClient::new(vec![vec![
            Ok(StreamEvent::TextDelta("original".into())),
            Ok(done()),
        ]]);
        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));
        let sink = CollectingSink::new();

        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_hook_runner(hook_runner)
            .with_tool_max_duration(None)
            .build();

        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &sink, None, CancellationToken::new()).await.unwrap();

        let events = sink.take();
        let has_rr = events.iter().any(|e| matches!(e, AgentEvent::ResponseRewritten { .. }));
        assert!(!has_rr, "no ResponseRewritten event must be emitted when hook returns no change");
    }

    // ── Stage 3 chunk A: main inbox / `ask_main` integration ─────────────────

    fn subagent_source(task_id: &str, label: &str) -> crate::message::MessageSource {
        crate::message::MessageSource::Subagent { task_id: task_id.into(), label: label.into() }
    }

    fn main_agent_message_texts(history: &[Message]) -> Vec<String> {
        history
            .iter()
            .filter(|m| m.role == Role::User)
            .map(|m| m.text())
            .filter(|t| t.starts_with("[agent-message]"))
            .collect()
    }

    /// The main context drains the shared main inbox exactly once, before
    /// the model is called, appending one `Message::user` per FIFO item in
    /// order — and the queue ends up empty.
    #[tokio::test]
    async fn main_context_drains_main_inbox_once_before_model_call() {
        let bus = Arc::new(crate::message::MessageBus::new());
        bus.publish_main(&subagent_source("t1", "worker-a"), "question one", None, None).unwrap();
        bus.publish_main(&subagent_source("t2", "worker-b"), "question two", None, None).unwrap();

        let client =
            MockLlmClient::new(vec![vec![Ok(StreamEvent::TextDelta("final answer".into())), Ok(done())]]);
        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));

        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_message_bus(bus.clone())
            .with_main_context()
            .with_tool_max_duration(None)
            .build();

        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();

        assert_eq!(bus.pending_main_len(), 0, "the main inbox must be fully drained");
        let injected = main_agent_message_texts(&history);
        assert_eq!(injected.len(), 2, "one Message::user per FIFO item: {injected:?}");
        assert!(injected[0].contains("question one"));
        assert!(injected[1].contains("question two"));

        // The injected messages must precede the final assistant response.
        let assistant_idx = history.iter().position(|m| m.role == Role::Assistant).unwrap();
        let last_injected_idx = history
            .iter()
            .rposition(|m| m.role == Role::User && m.text().starts_with("[agent-message]"))
            .unwrap();
        assert!(last_injected_idx < assistant_idx, "main-inbox items must be injected before the model call");
    }

    /// A delivered task completion keeps its trusted origin on the history
    /// message, while the text the model receives is the unchanged frame.
    #[tokio::test]
    async fn a_delivered_task_completion_is_tagged_with_its_origin_and_keeps_its_frame() {
        let bus = Arc::new(crate::message::MessageBus::new());
        bus.set_presentation_scope("engine-a");
        let source = crate::message::MessageSource::TaskCompletion {
            task_id: "task-0001".into(),
            label: "synthetic job".into(),
        };
        bus.publish_main(&source, "status: completed\nlast output:\nsynthetic output line 1", None, None)
            .unwrap();

        let client =
            MockLlmClient::new(vec![vec![Ok(StreamEvent::TextDelta("noted".into())), Ok(done())]]);
        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));
        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_message_bus(bus.clone())
            .with_main_context()
            .with_tool_max_duration(None)
            .build();

        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();

        assert_eq!(history[0].origin, None, "the operator's prompt has no runtime origin");
        let injected = history
            .iter()
            .find(|m| m.text().starts_with("[task-completed]"))
            .expect("the completion frame reached the model's history");
        assert_eq!(injected.role, Role::User);
        assert!(injected.text().contains("synthetic output line 1"));
        assert!(injected.text().contains("<task_output>"));
        let origin = injected.origin.as_ref().expect("trusted origin");
        assert_eq!(origin.kind, coda_llm::MessageOriginKind::TaskCompletion);
        assert_eq!(origin.presentation_item_id.as_deref(), Some("task:engine-a:task-0001"));
    }
    /// A child/subagent run (`is_main_context = false`) shares the SAME bus
    /// but must never drain the main inbox itself, and must still be able to
    /// stop normally with the item left untouched for the real main loop.
    #[tokio::test]
    async fn child_context_never_drains_main_inbox_and_stops_normally() {
        let bus = Arc::new(crate::message::MessageBus::new());
        bus.publish_main(&subagent_source("other-task", "other worker"), "not for this child", None, None)
            .unwrap();

        let client = MockLlmClient::new(vec![vec![Ok(StreamEvent::TextDelta("child done".into())), Ok(done())]]);
        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));

        // NOTE: no `.with_main_context()` — this is a plain (child-shaped) loop.
        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_message_bus(bus.clone())
            .with_tool_max_duration(None)
            .build();

        let mut history = vec![Message::user("go")];
        let result = agent.run(&mut history, &NullSink, None, CancellationToken::new()).await;

        assert!(result.is_ok(), "a child must be able to stop normally: {result:?}");
        assert_eq!(bus.pending_main_len(), 1, "a child must never drain the shared main inbox");
        assert!(main_agent_message_texts(&history).is_empty(), "no main-inbox item may leak into a child's own history");
    }

    /// Calling `ask_main` from a batch must NOT preempt remaining tools in
    /// that same batch (unlike steering) — it only queues onto the main
    /// inbox. The queued item is then drained at the NEXT iteration boundary
    /// when running in a main context.
    #[tokio::test]
    async fn ask_main_tool_call_does_not_skip_remaining_tools_in_batch() {
        use crate::tasks::{TaskExecutionMode, TaskKind, TaskManager};
        use crate::tools::AskMainTool;

        let bus = Arc::new(crate::message::MessageBus::new());
        let task_mgr = TaskManager::with_defaults("session");
        let caller_task =
            task_mgr.register(TaskKind::Subagent, "caller worker", "caller worker", None, TaskExecutionMode::Background).unwrap();

        let log = Arc::new(Mutex::new(Vec::new()));

        let client = MockLlmClient::new(vec![
            // Iteration 0: ask_main then tool_b, both in one batch.
            vec![
                Ok(StreamEvent::ToolUse(Content::ToolUse {
                    id: "am1".into(),
                    name: "ask_main".into(),
                    input_json: r#"{"text":"please review this"}"#.into(),
                    correlation: Correlation::default(),
                })),
                Ok(tool_use_event("t2", "tool_b")),
                Ok(done()),
            ],
            // Iteration 1: main context drains the just-queued item, then
            // the model produces its final text.
            vec![Ok(StreamEvent::TextDelta("all done".into())), Ok(done())],
        ]);

        let tools = Arc::new(ToolRegistry::new([
            Arc::new(AskMainTool) as Arc<dyn crate::tool::Tool>,
            dyn_tool(MockTool::new("tool_b", true, log.clone())),
        ]));

        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_message_bus(bus.clone())
            .with_task_manager(Arc::clone(&task_mgr))
            .with_caller_task_id(caller_task.id.clone())
            .with_main_context()
            .with_tool_max_duration(None)
            .build();

        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();

        // tool_b must have executed — ask_main must not have preempted it.
        assert_eq!(log.lock().unwrap().clone(), vec!["tool_b".to_owned()]);
        // The ask_main request must have been drained and injected by the
        // NEXT iteration's step 4c.
        assert_eq!(bus.pending_main_len(), 0);
        let injected = main_agent_message_texts(&history);
        assert_eq!(injected.len(), 1);
        assert!(injected[0].contains("please review this"));
    }

    /// A message that lands AFTER this iteration's step-4c drain but BEFORE
    /// the natural-stop decision (simulated here via a client that publishes
    /// to the bus as a side effect of `stream()`, which runs after 4c) must
    /// force one more iteration rather than being left to sit undelivered.
    #[tokio::test]
    async fn racing_main_publish_forces_continuation_instead_of_a_premature_stop() {
        struct RacingClient {
            bus: Arc<crate::message::MessageBus>,
            sequences: Mutex<VecDeque<Vec<Result<StreamEvent, LlmError>>>>,
        }
        #[async_trait]
        impl coda_llm::LlmClient for RacingClient {
            fn provider_id(&self) -> &str {
                "racing-mock"
            }
            async fn stream(&self, _: ChatRequest) -> Result<coda_llm::ResponseStream, LlmError> {
                // Simulate: iteration 0's step 4c already ran (saw nothing
                // pending) BEFORE this call; the background task's request
                // "arrives" only now, while the model is "generating".
                if self.bus.main_seq() == 0 {
                    self.bus
                        .publish_main(
                            &crate::message::MessageSource::Subagent {
                                task_id: "racer".into(),
                                label: "racer".into(),
                            },
                            "landed mid-turn",
                            None,
                            None,
                        )
                        .unwrap();
                }
                let events = self.sequences.lock().unwrap().pop_front().expect("ran out of sequences");
                let (tx, rx) = tokio::sync::mpsc::channel(64);
                tokio::spawn(async move {
                    for ev in events {
                        let _ = tx.send(ev).await;
                    }
                });
                Ok(coda_llm::ResponseStream::new(rx))
            }
        }

        let bus = Arc::new(crate::message::MessageBus::new());
        let client = Arc::new(RacingClient {
            bus: bus.clone(),
            sequences: Mutex::new(
                vec![
                    // Iteration 0: no tool calls — would naturally stop, EXCEPT
                    // the racing publish above just landed a pending item.
                    vec![Ok(StreamEvent::TextDelta("first pass".into())), Ok(done())],
                    // Iteration 1: step 4c drains the racer's item; model
                    // gives its real final answer.
                    vec![Ok(StreamEvent::TextDelta("second pass".into())), Ok(done())],
                ]
                .into_iter()
                .collect(),
            ),
        });

        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));
        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_message_bus(bus.clone())
            .with_main_context()
            .with_tool_max_duration(None)
            .build();

        let mut history = vec![Message::user("go")];
        let result = agent.run(&mut history, &NullSink, None, CancellationToken::new()).await;

        assert!(result.is_ok(), "{result:?}");
        assert_eq!(bus.pending_main_len(), 0, "the racing item must have been drained");
        let injected = main_agent_message_texts(&history);
        assert_eq!(injected.len(), 1);
        assert!(injected[0].contains("landed mid-turn"));
        // Both assistant turns actually ran (proves a second iteration
        // really happened rather than the run stopping after the first).
        let assistant_texts: Vec<String> =
            history.iter().filter(|m| m.role == Role::Assistant).map(|m| m.text()).collect();
        assert_eq!(assistant_texts, vec!["first pass".to_owned(), "second pass".to_owned()]);
    }

    /// The iteration-limit backstop fires BEFORE step 4c: a pending main
    /// item must be left untouched, not silently drained on a run that is
    /// about to be abandoned.
    #[tokio::test]
    async fn iteration_cap_before_4c_leaves_pending_main_item_untouched() {
        let bus = Arc::new(crate::message::MessageBus::new());
        bus.publish_main(&subagent_source("t1", "worker"), "never drained", None, None).unwrap();

        // Any client would do: max_iterations = 0 means the loop breaks at
        // step 2, before the model is ever called.
        let client = MockLlmClient::new(vec![]);
        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));

        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_message_bus(bus.clone())
            .with_main_context()
            .with_max_iterations(0)
            .with_tool_max_duration(None)
            .build();

        let mut history = vec![Message::user("go")];
        let result = agent.run(&mut history, &NullSink, None, CancellationToken::new()).await;

        assert!(result.is_ok(), "{result:?}");
        assert_eq!(bus.pending_main_len(), 1, "the pending item must survive an iteration-cap stop");
        assert!(main_agent_message_texts(&history).is_empty());
    }

    /// A caller cancel observed at the top of the loop (before step 4c) must
    /// likewise leave a pending main item untouched.
    #[tokio::test]
    async fn pre_cancelled_token_before_4c_leaves_pending_main_item_untouched() {
        let bus = Arc::new(crate::message::MessageBus::new());
        bus.publish_main(&subagent_source("t1", "worker"), "never drained", None, None).unwrap();

        let client = MockLlmClient::new(vec![]);
        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));

        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_message_bus(bus.clone())
            .with_main_context()
            .with_tool_max_duration(None)
            .build();

        let cancel = CancellationToken::new();
        cancel.cancel();
        let mut history = vec![Message::user("go")];
        let result = agent.run(&mut history, &NullSink, None, cancel).await;

        assert!(matches!(result, Err(AgentError::Cancelled)));
        assert_eq!(bus.pending_main_len(), 1, "a pre-cancelled run must never drain the main inbox");
    }

    // ── Non-blocking runtime: the yield contract (§6.2) ─────────────────────
    //
    // A fake tool hands back a running managed task exactly like
    // `run_command` does; its completion is driven by the test. The clock is
    // paused, so budgets of tens of seconds elapse deterministically.

    struct TaskTool {
        tool_name: &'static str,
        wait: Option<Duration>,
        /// Completes the task with this exit code after the delay.
        finish_after: Option<(Duration, i32)>,
        started: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl crate::tool::Tool for TaskTool {
        fn name(&self) -> &str { self.tool_name }
        fn description(&self) -> &str { self.tool_name }
        fn input_schema_json(&self) -> &str { "{}" }
        fn is_read_only(&self) -> bool { true }
        async fn execute(&self, _: &serde_json::Value, ctx: &ToolContext, _: CancellationToken) -> ToolOutcome {
            use crate::tool::ToolContextServiceExt;
            let manager = Arc::clone(ctx.get_task_manager().expect("task manager wired"));
            let task = manager
                .register(
                    crate::tasks::TaskKind::Shell,
                    self.tool_name,
                    self.tool_name,
                    None,
                    crate::tasks::TaskExecutionMode::Foreground,
                )
                .unwrap();
            self.started.lock().unwrap().push(task.id.clone());
            manager.append_output(&task.id, "partial output\n");
            let finish_after = self.finish_after;
            let (runner_task, runner_manager) = (Arc::clone(&task), Arc::clone(&manager));
            tokio::spawn(async move {
                let finished = async {
                    match finish_after {
                        Some((d, code)) => {
                            tokio::time::sleep(d).await;
                            code
                        }
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    code = finished => {
                        runner_task.set_tool_output(format!("exit code: {code}\nquick"));
                        if code == 0 {
                            runner_manager.complete(&runner_task.id, Some("exit code: 0".into()));
                        } else {
                            runner_manager.fail(&runner_task.id, Some(format!("exit code: {code}")));
                        }
                    }
                    _ = runner_task.cancel.cancelled() => { runner_manager.stop(&runner_task.id); }
                }
            });
            ToolResult::running_task(task.id.clone(), self.wait)
        }
    }

    fn task_tool(
        name: &'static str,
        wait: Option<Duration>,
        finish_after: Option<(Duration, i32)>,
        started: &Arc<Mutex<Vec<String>>>,
    ) -> Arc<dyn crate::tool::Tool> {
        Arc::new(TaskTool { tool_name: name, wait, finish_after, started: Arc::clone(started) })
    }

    fn task_manager_for_test() -> Arc<TaskManager> {
        TaskManager::new(
            "yield-tests",
            Some(std::env::temp_dir().join("coda-yield-tests")),
            64 * 1024,
            64,
        )
    }

    fn tool_result_text(request: &ChatRequest, tool_use_id: &str) -> (String, bool) {
        request
            .messages
            .iter()
            .flat_map(|m| m.content.iter())
            .find_map(|block| match block {
                Content::ToolResult { tool_use_id: id, content, is_error, .. } if id == tool_use_id => {
                    Some((content.clone(), *is_error))
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("no tool result for {tool_use_id}"))
    }

    fn two_turn_script(calls: &[(&str, &str)]) -> Vec<Vec<Result<StreamEvent, LlmError>>> {
        let mut first: Vec<_> = calls.iter().map(|(id, name)| Ok(tool_use_event(id, name))).collect();
        first.push(Ok(done()));
        vec![first, vec![Ok(StreamEvent::TextDelta("ok".into())), Ok(done())]]
    }

    #[tokio::test(start_paused = true)]
    async fn a_command_that_finishes_within_its_budget_returns_inline_unchanged() {
        let started = Arc::new(Mutex::new(Vec::new()));
        let manager = task_manager_for_test();
        let client = MockLlmClient::new(two_turn_script(&[("t1", "quick")]));
        let tools = Arc::new(ToolRegistry::new([task_tool(
            "quick", Some(Duration::from_secs(20)), Some((Duration::from_secs(3), 0)), &started,
        )]));
        let agent = AgentLoopBuilder::new(client.clone(), Arc::new(AllowAll), tools)
            .with_task_manager(Arc::clone(&manager))
            .with_main_context()
            .build();

        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();

        let (content, is_error) = tool_result_text(&client.requests.lock().unwrap()[1], "t1");
        assert_eq!(content, "exit code: 0\nquick", "the inline result keeps today's shape");
        assert!(!is_error);
        let task_id = started.lock().unwrap()[0].clone();
        assert_eq!(manager.get(&task_id).unwrap().mode, crate::tasks::TaskExecutionMode::Foreground,
            "a task observed inline is never handed to the background");
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_command_within_budget_is_an_inline_error() {
        let started = Arc::new(Mutex::new(Vec::new()));
        let client = MockLlmClient::new(two_turn_script(&[("t1", "failing")]));
        let tools = Arc::new(ToolRegistry::new([task_tool(
            "failing", Some(Duration::from_secs(20)), Some((Duration::from_secs(1), 2)), &started,
        )]));
        let agent = AgentLoopBuilder::new(client.clone(), Arc::new(AllowAll), tools)
            .with_task_manager(task_manager_for_test())
            .build();
        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();

        let (content, is_error) = tool_result_text(&client.requests.lock().unwrap()[1], "t1");
        assert_eq!(content, "exit code: 2\nquick");
        assert!(is_error);
    }

    #[tokio::test(start_paused = true)]
    async fn a_yield_returns_a_handle_and_skips_the_rest_of_the_batch() {
        let started = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::new(Mutex::new(Vec::new()));
        let manager = task_manager_for_test();
        let client = MockLlmClient::new(two_turn_script(&[("t1", "build"), ("t2", "test_after")]));
        let tools = Arc::new(ToolRegistry::new([
            task_tool("build", Some(Duration::from_secs(20)), None, &started),
            dyn_tool(MockTool::new("test_after", true, log.clone())),
        ]));
        let agent = AgentLoopBuilder::new(client.clone(), Arc::new(AllowAll), tools)
            .with_task_manager(Arc::clone(&manager))
            .with_main_context()
            .build();

        let begun = tokio::time::Instant::now();
        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();
        assert!(begun.elapsed() < Duration::from_secs(25), "the wait is bounded by the budget");

        let task_id = started.lock().unwrap()[0].clone();
        let request = client.requests.lock().unwrap()[1].clone();
        let (handle, is_error) = tool_result_text(&request, "t1");
        assert!(handle.starts_with(&format!("Still running as task {task_id} (started ")), "{handle}");
        assert!(handle.contains("Output so far:\npartial output"), "{handle}");
        assert!(handle.contains("do not poll or sleep"), "{handle}");
        assert!(!is_error);
        let (skipped, _) = tool_result_text(&request, "t2");
        assert_eq!(skipped, format!("Skipped: an earlier tool is still running as task {task_id}; re-plan."));
        assert!(log.lock().unwrap().is_empty(), "nothing planned after a yielded tool may run");

        let task = manager.find_task(&task_id).unwrap();
        assert_eq!(task.status(), crate::tasks::TaskRunStatus::Running, "yielding never stops the work");
        assert_eq!(task.mode(), crate::tasks::TaskExecutionMode::Background);
    }

    #[tokio::test(start_paused = true)]
    async fn a_message_does_not_cut_a_wait_short_but_background_now_does() {
        let started = Arc::new(Mutex::new(Vec::new()));
        let manager = task_manager_for_test();
        let steering = Arc::new(SteeringInbox::new());
        let client = MockLlmClient::new(two_turn_script(&[("t1", "review")]));
        let tools = Arc::new(ToolRegistry::new([task_tool(
            "review", Some(Duration::from_secs(30)), None, &started,
        )]));
        let agent = AgentLoopBuilder::new(client.clone(), Arc::new(AllowAll), tools)
            .with_task_manager(Arc::clone(&manager))
            .with_steering(Arc::clone(&steering))
            .with_main_context()
            .build();

        let inbox = Arc::clone(&steering);
        let controls = Arc::clone(&manager);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            inbox.enqueue("for OWASP it will be dry-run").unwrap();
            tokio::time::sleep(Duration::from_secs(8)).await;
            assert_eq!(controls.background_all(), 1);
        });

        let begun = tokio::time::Instant::now();
        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();
        assert_eq!(begun.elapsed(), Duration::from_secs(10), "only background-now ends the wait early");

        let request = client.requests.lock().unwrap()[1].clone();
        let (handle, _) = tool_result_text(&request, "t1");
        assert!(handle.contains("the user moved it to the background"), "{handle}");
        assert!(
            request.messages.iter().any(|m| m.role == Role::User && m.text().contains("for OWASP it will be dry-run")),
            "the message is delivered at the boundary the wait ended at"
        );
        let task = manager.find_task(&started.lock().unwrap()[0]).unwrap();
        assert_eq!(task.status(), crate::tasks::TaskRunStatus::Running, "the process stays alive");
    }

    #[tokio::test(start_paused = true)]
    async fn a_message_waits_for_the_command_to_finish_within_its_budget() {
        let started = Arc::new(Mutex::new(Vec::new()));
        let steering = Arc::new(SteeringInbox::new());
        let client = MockLlmClient::new(two_turn_script(&[("t1", "build")]));
        let tools = Arc::new(ToolRegistry::new([task_tool(
            "build", Some(Duration::from_secs(20)), Some((Duration::from_secs(8), 0)), &started,
        )]));
        let agent = AgentLoopBuilder::new(client.clone(), Arc::new(AllowAll), tools)
            .with_task_manager(task_manager_for_test())
            .with_steering(Arc::clone(&steering))
            .with_main_context()
            .build();

        let inbox = Arc::clone(&steering);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            inbox.enqueue("also run the linter").unwrap();
        });

        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();

        let request = client.requests.lock().unwrap()[1].clone();
        let (content, _) = tool_result_text(&request, "t1");
        assert_eq!(content, "exit code: 0\nquick", "the command's result arrives inline");
        assert!(request.messages.iter().any(|m| m.role == Role::User && m.text().contains("also run the linter")));
    }

    #[tokio::test(start_paused = true)]
    async fn background_now_ends_the_wait_without_stopping_the_work() {
        let started = Arc::new(Mutex::new(Vec::new()));
        let manager = task_manager_for_test();
        let client = MockLlmClient::new(two_turn_script(&[("t1", "server")]));
        let tools = Arc::new(ToolRegistry::new([task_tool("server", None, None, &started)]));
        let agent = AgentLoopBuilder::new(client.clone(), Arc::new(AllowAll), tools)
            .with_task_manager(Arc::clone(&manager))
            .with_tool_max_duration(None)
            .build();

        let controls = Arc::clone(&manager);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            assert_eq!(controls.background_all(), 1);
        });

        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();

        let (handle, _) = tool_result_text(&client.requests.lock().unwrap()[1], "t1");
        assert!(handle.contains("the user moved it to the background"), "{handle}");
        let task = manager.find_task(&started.lock().unwrap()[0]).unwrap();
        assert_eq!(task.status(), crate::tasks::TaskRunStatus::Running);
    }

    #[tokio::test(start_paused = true)]
    async fn interrupt_stops_only_the_task_awaited_in_the_foreground() {
        let started = Arc::new(Mutex::new(Vec::new()));
        let manager = task_manager_for_test();
        let earlier = manager
            .register(crate::tasks::TaskKind::Shell, "earlier", "earlier", None, crate::tasks::TaskExecutionMode::Foreground)
            .unwrap();
        earlier.try_promote_to_background().unwrap();

        let client = MockLlmClient::new(two_turn_script(&[("t1", "awaited")]));
        let tools = Arc::new(ToolRegistry::new([task_tool(
            "awaited", Some(Duration::from_secs(30)), None, &started,
        )]));
        let agent = AgentLoopBuilder::new(client, Arc::new(AllowAll), tools)
            .with_task_manager(Arc::clone(&manager))
            .with_main_context()
            .build();

        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(3)).await;
            trigger.cancel();
        });
        let mut history = vec![Message::user("go")];
        let result = agent.run(&mut history, &NullSink, None, cancel).await;
        assert!(matches!(result, Err(AgentError::Cancelled)));

        let awaited = manager.find_task(&started.lock().unwrap()[0]).unwrap();
        assert!(awaited.cancel.is_cancelled(), "Esc stops the task it was waiting on (D4)");
        assert!(!earlier.cancel.is_cancelled(), "already-backgrounded work keeps running (D4)");
    }

    #[tokio::test(start_paused = true)]
    async fn a_subagent_context_waits_for_the_command_without_a_budget() {
        let started = Arc::new(Mutex::new(Vec::new()));
        let client = MockLlmClient::new(two_turn_script(&[("t1", "slow")]));
        let tools = Arc::new(ToolRegistry::new([task_tool(
            "slow", None, Some((Duration::from_secs(300), 0)), &started,
        )]));
        let agent = AgentLoopBuilder::new(client.clone(), Arc::new(AllowAll), tools)
            .with_task_manager(task_manager_for_test())
            .build();
        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();

        let (content, _) = tool_result_text(&client.requests.lock().unwrap()[1], "t1");
        assert_eq!(content, "exit code: 0\nquick", "no budget: the result arrives inline");
    }

    // ── Steering prefixed with live tasks (Phase 3, §6.9) ────────────────

    fn steered_run(
        manager: Arc<TaskManager>,
        inbox: Arc<crate::SteeringInbox>,
    ) -> (AgentLoop, Arc<MockLlmClient>) {
        let client = MockLlmClient::new(vec![vec![Ok(StreamEvent::TextDelta("ok".into())), Ok(done())]]);
        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));
        let agent = AgentLoopBuilder::new(client.clone(), Arc::new(AllowAll), tools)
            .with_task_manager(manager)
            .with_steering(inbox)
            .with_main_context()
            .with_tool_max_duration(None)
            .build();
        (agent, client)
    }

    #[tokio::test]
    async fn steering_delivered_while_tasks_run_is_prefixed_with_the_live_task_list() {
        let manager = task_manager_for_test();
        let review = manager
            .register(crate::tasks::TaskKind::Shell, "review.ps1 -Post", "review.ps1 -Post", None, crate::tasks::TaskExecutionMode::Background)
            .unwrap();
        let inbox = Arc::new(crate::SteeringInbox::new());
        inbox.enqueue("make it a dry run").unwrap();
        let (agent, client) = steered_run(Arc::clone(&manager), Arc::clone(&inbox));

        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();

        let seen = client.requests.lock().unwrap()[0].messages.last().unwrap().text();
        assert!(seen.starts_with("[live-tasks]"), "{seen}");
        assert!(seen.contains(&review.id) && seen.contains("review.ps1 -Post"), "{seen}");
        assert!(seen.ends_with("make it a dry run"), "the user's words follow the list: {seen}");
        manager.stop(&review.id);
    }

    #[tokio::test]
    async fn steering_with_nothing_running_is_delivered_unchanged() {
        let manager = task_manager_for_test();
        let done_task = manager
            .register(crate::tasks::TaskKind::Shell, "cargo build", "cargo build", None, crate::tasks::TaskExecutionMode::Background)
            .unwrap();
        manager.complete(&done_task.id, Some("exit code: 0".into()));
        let inbox = Arc::new(crate::SteeringInbox::new());
        inbox.enqueue("and then run the tests").unwrap();
        let (agent, client) = steered_run(manager, inbox);

        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();

        let seen = client.requests.lock().unwrap()[0].messages.last().unwrap().text();
        assert_eq!(seen, "and then run the tests");
    }

    #[tokio::test]
    async fn a_pushed_completion_alone_is_not_prefixed() {
        let manager = task_manager_for_test();
        let live = manager
            .register(crate::tasks::TaskKind::Shell, "server", "server", None, crate::tasks::TaskExecutionMode::Background)
            .unwrap();
        let inbox = Arc::new(crate::SteeringInbox::new());
        inbox.push_item(crate::steering::InboxItemKind::TaskCompleted, "[task-completed] taskId=task-9");
        let (agent, client) = steered_run(Arc::clone(&manager), inbox);

        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();

        let seen = client.requests.lock().unwrap()[0].messages.last().unwrap().text();
        assert_eq!(seen, "[task-completed] taskId=task-9", "runtime items are not user messages");
        manager.stop(&live.id);
    }

    #[tokio::test]
    async fn operator_words_delivered_with_a_completion_still_start_an_exchange() {
        let manager = task_manager_for_test();
        let inbox = Arc::new(crate::SteeringInbox::new());
        inbox.push_item(crate::steering::InboxItemKind::TaskCompleted, "[task-completed] taskId=task-9");
        inbox.enqueue("now run the tests").unwrap();
        let (agent, client) = steered_run(manager, inbox);

        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();

        let messages = client.requests.lock().unwrap()[0].messages.clone();
        let [.., completion, operator] = messages.as_slice() else { panic!("{messages:?}") };
        assert_eq!(completion.role, Role::User);
        assert_eq!(completion.text(), "[task-completed] taskId=task-9");
        assert!(!crate::compaction::tail::is_exchange_start(completion));
        assert_eq!(operator.role, Role::User);
        assert_eq!(operator.text(), "now run the tests");
        assert!(crate::compaction::tail::is_exchange_start(operator));
    }

    #[tokio::test]
    async fn alternating_steering_runs_keep_arrival_order_in_separate_messages() {
        let manager = task_manager_for_test();
        let inbox = Arc::new(crate::SteeringInbox::new());
        inbox.push_item(crate::steering::InboxItemKind::TaskCompleted, "[task-completed] taskId=task-1");
        inbox.enqueue("check the logs").unwrap();
        inbox.enqueue("then the tests").unwrap();
        inbox.push_item(crate::steering::InboxItemKind::Deadline, "[deadline] taskId=task-2");
        let live = manager
            .register(crate::tasks::TaskKind::Shell, "server", "server", None, crate::tasks::TaskExecutionMode::Background)
            .unwrap();
        let (agent, client) = steered_run(Arc::clone(&manager), inbox);

        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();

        let messages = client.requests.lock().unwrap()[0].messages.clone();
        let [.., first, second, third] = messages.as_slice() else { panic!("{messages:?}") };
        assert_eq!(first.text(), "[task-completed] taskId=task-1");
        let operator = second.text();
        assert!(operator.starts_with("[live-tasks]"), "the brief leads the operator run: {operator}");
        assert!(operator.ends_with("check the logs\n\nthen the tests"), "{operator}");
        assert_eq!(third.text(), "[deadline] taskId=task-2");
        let starts: Vec<bool> =
            [first, second, third].into_iter().map(crate::compaction::tail::is_exchange_start).collect();
        assert_eq!(starts, vec![false, true, false]);
        manager.stop(&live.id);
    }

    #[test]
    fn post_compact_context_is_framed_as_a_runtime_injection() {
        let msg = post_compact_message("remember the plan");
        assert_eq!(msg.text(), "[post-compact-context]\nremember the plan");
        assert!(!crate::compaction::tail::is_exchange_start(&msg));
    }

    // ── Long tool calls wrapped as tasks (Phase 3 generic fallback) ──────

    struct RemoteTool {
        delay: Duration,
        detachable: bool,
    }

    #[async_trait]
    impl crate::tool::Tool for RemoteTool {
        fn name(&self) -> &str {
            "mcp__remote__query"
        }
        fn description(&self) -> &str {
            "remote"
        }
        fn input_schema_json(&self) -> &str {
            r#"{"type":"object"}"#
        }
        fn is_read_only(&self) -> bool {
            true
        }
        fn detachable(&self) -> bool {
            self.detachable
        }
        async fn execute(&self, _: &serde_json::Value, _: &ToolContext, _: CancellationToken) -> ToolOutcome {
            tokio::time::sleep(self.delay).await;
            ToolResult::ok("remote result")
        }
    }

    fn remote_run(delay: Duration, detachable: bool) -> (AgentLoop, Arc<MockLlmClient>, Arc<TaskManager>) {
        let manager = task_manager_for_test();
        let client = MockLlmClient::new(two_turn_script(&[("r1", "mcp__remote__query")]));
        let tools = Arc::new(ToolRegistry::new([
            Arc::new(RemoteTool { delay, detachable }) as Arc<dyn crate::tool::Tool>
        ]));
        let agent = AgentLoopBuilder::new(client.clone(), Arc::new(AllowAll), tools)
            .with_task_manager(Arc::clone(&manager))
            .with_main_context()
            .build();
        (agent, client, manager)
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_detachable_tool_call_yields_a_task_handle_and_keeps_running() {
        let (agent, client, manager) = remote_run(Duration::from_secs(120), true);
        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();

        let (content, is_error) = tool_result_text(&client.requests.lock().unwrap()[1], "r1");
        assert!(!is_error, "{content}");
        assert!(content.starts_with("Still running as task "), "{content}");
        let task = manager
            .list()
            .into_iter()
            .find(|t| t.kind == crate::tasks::TaskKind::Tool)
            .expect("the call runs as a tool task");
        assert_eq!(task.description, "mcp__remote__query");
        assert_eq!(task.status, crate::tasks::TaskRunStatus::Running, "yielding never stops the call");
        assert_eq!(task.mode, crate::tasks::TaskExecutionMode::Background);

        tokio::time::sleep(Duration::from_secs(200)).await;
        let finished = manager.get(&task.id).unwrap();
        assert_eq!(finished.status, crate::tasks::TaskRunStatus::Completed);
        assert_eq!(finished.result.as_deref(), Some("remote result"), "the report is the call's result");
    }

    #[tokio::test(start_paused = true)]
    async fn a_quick_detachable_tool_call_returns_its_result_inline() {
        let (agent, client, _manager) = remote_run(Duration::from_secs(2), true);
        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();
        let (content, is_error) = tool_result_text(&client.requests.lock().unwrap()[1], "r1");
        assert_eq!((content.as_str(), is_error), ("remote result", false));
    }

    #[tokio::test(start_paused = true)]
    async fn a_tool_that_is_not_detachable_never_becomes_a_task() {
        let (agent, client, manager) = remote_run(Duration::from_secs(120), false);
        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();
        let (content, _) = tool_result_text(&client.requests.lock().unwrap()[1], "r1");
        assert_eq!(content, "remote result", "it ran inline to the end");
        assert!(manager.list().is_empty());
    }

    // ── Planned restart: the cooperative safe point ─────────────────────────

    /// Asks for its own caller's suspension, as a drain would mid-batch.
    struct SuspendSelfTool;

    #[async_trait]
    impl crate::tool::Tool for SuspendSelfTool {
        fn name(&self) -> &str { "probe" }
        fn description(&self) -> &str { "probe" }
        fn input_schema_json(&self) -> &str { "{}" }
        fn is_read_only(&self) -> bool { true }
        async fn execute(&self, _: &serde_json::Value, ctx: &ToolContext, _: CancellationToken) -> ToolOutcome {
            use crate::tool::ToolContextServiceExt;
            let manager = ctx.get_task_manager().expect("task manager wired");
            let id = ctx.caller_task_id.as_deref().expect("runs as a task");
            assert_eq!(manager.request_suspend(id), crate::tasks::TaskActionResult::Ok);
            ToolResult::ok("probe result")
        }
    }

    fn register_subagent(manager: &TaskManager, parent: Option<&str>) -> Arc<crate::tasks::ManagedTask> {
        manager
            .register(
                crate::tasks::TaskKind::Subagent,
                "worker",
                "worker",
                parent,
                crate::tasks::TaskExecutionMode::Background,
            )
            .unwrap()
    }

    fn register_job(manager: &TaskManager, owner: &str) -> Arc<crate::tasks::ManagedTask> {
        manager
            .register(
                crate::tasks::TaskKind::Shell,
                "job",
                "job",
                Some(owner),
                crate::tasks::TaskExecutionMode::Background,
            )
            .unwrap()
    }

    async fn wait_for_status(task: &crate::tasks::ManagedTask, status: crate::tasks::TaskRunStatus) {
        for _ in 0..1_000 {
            if task.status() == status {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("task {} never reached {status:?} (is {:?})", task.id, task.status());
    }

    type RunHandle = tokio::task::JoinHandle<(Result<GoalStatus, AgentError>, Vec<Message>)>;

    fn spawn_run(agent: AgentLoop, history: Vec<Message>, cancel: CancellationToken) -> RunHandle {
        tokio::spawn(async move {
            let mut history = history;
            let result = agent.run(&mut history, &NullSink, None, cancel).await;
            (result, history)
        })
    }

    fn suspending_subagent(
        manager: &Arc<TaskManager>,
    ) -> (AgentLoop, Arc<MockLlmClient>, Arc<crate::tasks::ManagedTask>) {
        let owner = register_subagent(manager, None);
        let client = MockLlmClient::new(two_turn_script(&[("p1", "probe")]));
        let tools = Arc::new(ToolRegistry::new([dyn_tool(Arc::new(SuspendSelfTool))]));
        let agent = AgentLoopBuilder::new(client.clone(), Arc::new(AllowAll), tools)
            .with_task_manager(Arc::clone(manager))
            .with_caller_task_id(owner.id.clone())
            .build();
        (agent, client, owner)
    }

    #[tokio::test(start_paused = true)]
    async fn suspended_subagent_pauses_before_next_model_request_and_resumes() {
        use crate::tasks::{TaskActionResult, TaskRunStatus};
        let manager = task_manager_for_test();
        let (agent, client, owner) = suspending_subagent(&manager);
        let run = spawn_run(agent, vec![Message::user("go")], CancellationToken::new());

        wait_for_status(&owner, TaskRunStatus::Suspended).await;
        assert_eq!(client.requests.lock().unwrap().len(), 1, "paused before the next request");
        let checkpoint = manager.checkpoint(&owner.id).expect("a suspended task has a checkpoint");
        assert!(!checkpoint.parked);
        assert_eq!(checkpoint.steps_used, 1);
        let last = checkpoint.history.last().unwrap();
        assert!(
            last.content.iter().any(|b| matches!(
                b,
                Content::ToolResult { tool_use_id, .. } if tool_use_id == "p1"
            )),
            "the checkpoint ends with the finished batch's results: {last:?}"
        );

        tokio::time::sleep(Duration::from_secs(600)).await;
        assert_eq!(client.requests.lock().unwrap().len(), 1, "stays paused until resumed");
        assert!(!run.is_finished());

        assert_eq!(manager.request_resume(&owner.id), TaskActionResult::Ok);
        let (result, _) = run.await.unwrap();
        result.unwrap();
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(tool_result_text(&requests[1], "p1"), ("probe result".to_owned(), false));
        assert_eq!(owner.status(), TaskRunStatus::Running);
        assert!(manager.checkpoint(&owner.id).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_while_suspended_returns_cancelled() {
        let manager = task_manager_for_test();
        let (agent, client, owner) = suspending_subagent(&manager);
        let cancel = CancellationToken::new();
        let run = spawn_run(agent, vec![Message::user("go")], cancel.clone());

        wait_for_status(&owner, crate::tasks::TaskRunStatus::Suspended).await;
        cancel.cancel();
        let (result, _) = run.await.unwrap();
        assert!(matches!(result, Err(AgentError::Cancelled)), "{result:?}");
        assert_eq!(client.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn gate_is_inactive_for_main_context_and_non_subagent_tasks() {
        let manager = task_manager_for_test();
        let parent = register_subagent(&manager, None);
        assert_eq!(manager.request_suspend(&parent.id), crate::tasks::TaskActionResult::Ok);
        let tool_task = manager
            .register(
                crate::tasks::TaskKind::Tool,
                "call",
                "call",
                Some(&parent.id),
                crate::tasks::TaskExecutionMode::Foreground,
            )
            .unwrap();
        manager.suspend_all();

        for caller in [Some(tool_task.id.clone()), None] {
            let log = Arc::new(Mutex::new(Vec::new()));
            let client = MockLlmClient::new(two_turn_script(&[("t1", "tool_a")]));
            let tools = Arc::new(ToolRegistry::new([dyn_tool(MockTool::new("tool_a", true, log))]));
            let mut builder = AgentLoopBuilder::new(client.clone(), Arc::new(AllowAll), tools)
                .with_task_manager(Arc::clone(&manager));
            builder = match &caller {
                Some(id) => builder.with_caller_task_id(id.clone()),
                None => builder.with_main_context(),
            };
            let agent = builder.build();
            let mut history = vec![Message::user("go")];
            tokio::time::timeout(
                Duration::from_secs(60),
                agent.run(&mut history, &NullSink, None, CancellationToken::new()),
            )
            .await
            .unwrap_or_else(|_| panic!("caller {caller:?} must not pause"))
            .unwrap();
            assert_eq!(client.requests.lock().unwrap().len(), 2, "caller {caller:?}");
        }
        assert_eq!(tool_task.status(), crate::tasks::TaskRunStatus::Running);
    }

    #[tokio::test(start_paused = true)]
    async fn parked_subagent_suspends_without_a_model_call() {
        use crate::tasks::{TaskActionResult, TaskRunStatus};
        let manager = task_manager_for_test();
        let owner = register_subagent(&manager, None);
        let job = register_job(&manager, &owner.id);
        let client = MockLlmClient::new(vec![vec![
            Ok(StreamEvent::TextDelta("waiting for the job".into())),
            Ok(done()),
        ]]);
        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));
        let agent = AgentLoopBuilder::new(client.clone(), Arc::new(AllowAll), tools)
            .with_task_manager(Arc::clone(&manager))
            .with_caller_task_id(owner.id.clone())
            .with_steering(Arc::new(SteeringInbox::new()))
            .with_park_policy(park::ParkPolicy::subagent(owner.id.clone()))
            .build();
        let run = spawn_run(agent, vec![Message::user("go")], CancellationToken::new());

        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(client.requests.lock().unwrap().len(), 1);
        assert_eq!(owner.status(), TaskRunStatus::Running, "parked, not suspended");

        assert_eq!(manager.request_suspend(&owner.id), TaskActionResult::Ok);
        wait_for_status(&owner, TaskRunStatus::Suspended).await;
        let checkpoint = manager.checkpoint(&owner.id).unwrap();
        assert!(checkpoint.parked);
        assert_eq!(checkpoint.steps_used, 1);
        assert_eq!(checkpoint.history.last().unwrap().text(), "waiting for the job");

        assert_eq!(manager.request_resume(&owner.id), TaskActionResult::Ok);
        wait_for_status(&owner, TaskRunStatus::Running).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(!run.is_finished(), "resumed into the parked state");
        assert_eq!(client.requests.lock().unwrap().len(), 1, "no model call while parked");

        manager.complete(&job.id, Some("exit code: 0".into()));
        let (result, _) = run.await.unwrap();
        result.unwrap();
        assert_eq!(client.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn steps_offset_counts_toward_iteration_cap() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let client = MockLlmClient::new(vec![
            vec![Ok(tool_use_event("t1", "tool_a")), Ok(done())],
            vec![Ok(tool_use_event("t2", "tool_a")), Ok(done())],
        ]);
        let tools = Arc::new(ToolRegistry::new([dyn_tool(MockTool::new("tool_a", true, log))]));
        let agent = AgentLoopBuilder::new(client.clone(), Arc::new(AllowAll), tools)
            .with_max_iterations(3)
            .with_steps_offset(2)
            .with_tool_max_duration(None)
            .build();
        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();

        assert_eq!(client.requests.lock().unwrap().len(), 1, "2 of 3 steps were already used");
        assert_eq!(history.last().unwrap().text(), "(stopped: reached the maximum tool iterations)");
    }

    #[tokio::test(start_paused = true)]
    async fn start_parked_skips_the_first_model_call_until_inbox_has_work() {
        let manager = task_manager_for_test();
        let build = |owner: &str, client: &Arc<MockLlmClient>, steering: &Arc<SteeringInbox>| {
            AgentLoopBuilder::new(
                client.clone(),
                Arc::new(AllowAll),
                Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0])),
            )
            .with_task_manager(Arc::clone(&manager))
            .with_caller_task_id(owner.to_owned())
            .with_steering(Arc::clone(steering))
            .with_park_policy(park::ParkPolicy::subagent(owner.to_owned()))
            .with_start_parked(true)
            .build()
        };
        let restored = || vec![Message::user("go"), Message::assistant("parked earlier")];

        // Nothing left to wait for: it finishes as a natural stop would.
        let idle = register_subagent(&manager, None);
        let client = MockLlmClient::new(vec![]);
        let agent = build(&idle.id, &client, &Arc::new(SteeringInbox::new()));
        let mut history = restored();
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();
        assert!(client.requests.lock().unwrap().is_empty());
        assert_eq!(history.last().unwrap().text(), "parked earlier");

        // A live job: it parks until its inbox has work.
        let owner = register_subagent(&manager, None);
        let job = register_job(&manager, &owner.id);
        let steering = Arc::new(SteeringInbox::new());
        let client = MockLlmClient::new(vec![vec![
            Ok(StreamEvent::TextDelta("handled".into())),
            Ok(done()),
        ]]);
        let run = spawn_run(build(&owner.id, &client, &steering), restored(), CancellationToken::new());
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert!(client.requests.lock().unwrap().is_empty(), "no model call while parked");

        steering.enqueue("new instruction").expect("a parked agent accepts messages");
        tokio::time::sleep(Duration::from_secs(10)).await;
        {
            let requests = client.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert!(
                requests[0].messages.iter().any(|m| m.text().contains("new instruction")),
                "the woken turn delivers the message"
            );
        }
        manager.complete(&job.id, Some("exit code: 0".into()));
        let (result, _) = run.await.unwrap();
        result.unwrap();
        assert_eq!(client.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn start_parked_run_suspended_before_its_first_iteration_checkpoints_as_parked() {
        use crate::tasks::{TaskActionResult, TaskRunStatus};
        let manager = task_manager_for_test();
        let owner = register_subagent(&manager, None);
        let _job = register_job(&manager, &owner.id);
        assert_eq!(manager.request_suspend(&owner.id), TaskActionResult::Ok);
        let client = MockLlmClient::new(vec![]);
        let agent = AgentLoopBuilder::new(
            client.clone(),
            Arc::new(AllowAll),
            Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0])),
        )
        .with_task_manager(Arc::clone(&manager))
        .with_caller_task_id(owner.id.clone())
        .with_steering(Arc::new(SteeringInbox::new()))
        .with_park_policy(park::ParkPolicy::subagent(owner.id.clone()))
        .with_steps_offset(3)
        .with_start_parked(true)
        .build();
        let cancel = CancellationToken::new();
        let run = spawn_run(
            agent,
            vec![Message::user("go"), Message::assistant("parked earlier")],
            cancel.clone(),
        );
        wait_for_status(&owner, TaskRunStatus::Suspended).await;
        let checkpoint = manager.checkpoint(&owner.id).unwrap();
        assert!(checkpoint.parked, "still logically parked");
        assert_eq!(checkpoint.steps_used, 3);
        assert!(client.requests.lock().unwrap().is_empty());
        cancel.cancel();
        let _ = run.await;
    }

    #[tokio::test]
    async fn host_system_context_is_appended_to_every_request() {
        use crate::system_context::SystemContextHandle;

        let handle = SystemContextHandle::new();
        handle.apply("audit", Some("This conversation is audited.")).unwrap();
        let client = MockLlmClient::new(vec![
            vec![Ok(tool_use_event("t1", "tool_a")), Ok(done())],
            vec![Ok(StreamEvent::TextDelta("fin".into())), Ok(done())],
        ]);
        let log = Arc::new(Mutex::new(Vec::new()));
        let tools = Arc::new(ToolRegistry::new([
            MockTool::new("tool_a", true, log) as Arc<dyn crate::tool::Tool>
        ]));
        let agent = AgentLoopBuilder::new(client.clone(), Arc::new(AllowAll), tools)
            .with_system_prompt("BASE")
            .with_system_context(handle.clone())
            .build();
        let mut history = vec![Message::user("go")];
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();

        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for request in requests.iter() {
            let system = request.system.as_deref().unwrap();
            assert!(system.starts_with("BASE\n\n<host-context>"), "{system}");
            assert!(system.contains("This conversation is audited."));
        }
    }

    #[tokio::test]
    async fn host_system_context_alone_is_the_prompt_when_there_is_no_base() {
        use crate::system_context::SystemContextHandle;

        let handle = SystemContextHandle::new();
        let client = MockLlmClient::new(vec![
            vec![Ok(StreamEvent::TextDelta("a".into())), Ok(done())],
            vec![Ok(StreamEvent::TextDelta("b".into())), Ok(done())],
        ]);
        let tools = Arc::new(ToolRegistry::new([] as [Arc<dyn crate::tool::Tool>; 0]));
        let agent = AgentLoopBuilder::new(client.clone(), Arc::new(AllowAll), tools)
            .with_system_context(handle.clone())
            .build();
        let mut history = vec![Message::user("one")];
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();
        handle.apply("n", Some("note")).unwrap();
        history.push(Message::user("two"));
        agent.run(&mut history, &NullSink, None, CancellationToken::new()).await.unwrap();

        let requests = client.requests.lock().unwrap();
        assert_eq!(requests[0].system, None);
        assert!(requests[1].system.as_deref().unwrap().starts_with("<host-context>"));
    }
}
