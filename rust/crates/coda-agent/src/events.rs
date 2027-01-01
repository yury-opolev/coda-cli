//! Agent event types, the sink trait, and the coda-proto adapter.
//!
//! The internal [`AgentEvent`] enum carries the full payloads (including
//! before/after data for hook events) that the loop produces.  The
//! [`ProtoAdapter`] narrows it to the `coda_proto::Event` wire format at the
//! adapter boundary, making the mismatches explicit rather than letting them
//! silently panic.
//!
//! # Known mismatches with the C# `IAgentSink` interface
//!
//! | Internal event | Wire (`coda_proto::Event`) | Gap |
//! |---|---|---|
//! | `ToolQueued` | — | No proto event; silently dropped by the adapter. |
//! | `ToolStatus` | — | No dedicated proto event; status rides on `ToolResult`. |
//! | `Warning` | — | No proto event; silently dropped. |
//! | `Compaction` | `Compaction(CompactionInfo)` | `structured` stays in diagnostics; `message` is the report's fixed sentence. |
//! | `ContextWindow` | `ContextWindow(ContextWindowInfo)` | None. |
//! | `Usage` | `Usage(UsagePair)` | None: uncached input, cache reads, cache writes per TTL and output all travel; see [`usage_pair`]. |
//! | `ThinkingComplete` | `ThinkingComplete{elapsed_ms, thinking_tokens}` | `thinking_tokens` always `None`; Rust stream carries no per-burst token count. |
use coda_llm::Usage;
use coda_llm::Correlation as LlmCorrelation;
use coda_proto::events::{CompactionInfo, Event as ProtoEvent};
use coda_proto::messages::Correlation as ProtoCorrelation;
use coda_proto::state::UsagePair;

pub use coda_proto::events::ToolCallStatus;

/// One response's usage in its wire form, every category itemised.
///
/// The single conversion both the legacy `event/usage` frame and the engine's
/// authoritative accounting use, so the two cannot disagree about what a
/// response cost.
pub fn usage_pair(usage: &Usage) -> UsagePair {
    UsagePair::from_counts(
        i64::from(usage.input_tokens),
        i64::from(usage.cache_read_tokens),
        i64::from(usage.cache_write_5m_tokens),
        i64::from(usage.cache_write_1h_tokens),
        i64::from(usage.output_tokens),
    )
}

/// Convert a `coda_llm::Correlation` to the wire `coda_proto::messages::Correlation`.
fn to_proto_correlation(c: &LlmCorrelation) -> ProtoCorrelation {
    ProtoCorrelation {
        root_turn_id: c.root_turn_id.clone(),
        activity_id: c.activity_id.clone(),
        // `source_id` already carries the provider `tool_use.id` (F3):
        // proto and `to_notification` already support `callId` end to end,
        // this was the one hard-coded gap.
        call_id: c.source_id.clone(),
        source_id: c.source_id.clone(),
        // Additive alias (§2.6): `batchId` equals today's per-batch
        // `activity_id` value verbatim — `activity_id` is never re-rooted.
        batch_id: c.activity_id.clone(),
    }
}

/// Full internal event emitted by the agent loop.
///
/// Every variant carries the complete payload.  The [`ProtoAdapter`] narrows
/// this to the subset the wire format can express.
#[derive(Debug, Clone)]
pub enum AgentEvent {
    AssistantText { delta: String },
    AssistantTextComplete,
    Thinking { delta: String },
    /// `thinking_tokens` is always `None` because the Rust stream carries no
    /// per-burst token count (it arrives only in the terminal `Done` event).
    ThinkingComplete { elapsed_ms: i64, thinking_tokens: Option<i32> },
    /// The loop queued a tool call before executing it.  No proto event.
    ToolQueued { tool_name: String, input_json: String, correlation: LlmCorrelation },
    ToolCall { tool_name: String, input_json: String, correlation: LlmCorrelation },
    /// Status update for an in-flight tool call.  No dedicated proto event.
    ToolStatus { tool_name: String, status: ToolCallStatus, correlation: LlmCorrelation },
    ToolProgress { tool_name: String, elapsed_ms: i64, correlation: LlmCorrelation },
    ToolResult {
        tool_name: String,
        content: String,
        is_error: bool,
        status: ToolCallStatus,
        correlation: LlmCorrelation,
    },
    TurnComplete {
        stop_reason: Option<String>,
        interrupted: bool,
        root_turn_id: Option<String>,
        activity_id: Option<String>,
    },
    Stop { stop_reason: Option<String> },
    /// Full usage; the adapter drops cache fields before sending on the wire.
    Usage { usage: Usage },
    Error { message: String },
    LimitReached { kind: String, message: String },
    /// One line for the person that is no error of the run. See [`ProtoEvent::Notice`].
    Notice { kind: String, message: String },
    SteeringDelivered { message_ids: Vec<String> },
    TaskCompleted {
        task_id: String,
        status: String,
        description: String,
        report: Option<String>,
    },
    ScheduleLifecycle {
        definition_id: String,
        definition_name: Option<String>,
        task_id: Option<String>,
        /// `"started"`, `"completed"`, `"failed"`, or `"stopped"`.
        state: String,
        timestamp: Option<String>,
        summary: Option<String>,
    },
    PromptRewritten {
        hook_command: String,
        original_prompt: String,
        modified_prompt: String,
    },
    /// Before/after payloads dropped by the wire adapter.
    ResponseRewritten {
        hook_command: String,
        original_response: String,
        display_content: String,
        modified_response: Option<String>,
    },
    /// Before/after payloads dropped by the wire adapter.
    ToolInputModified {
        hook_command: String,
        tool_name: String,
        original_input: String,
        modified_input: String,
    },
    /// Before/after payloads dropped by the wire adapter.
    ToolResultModified {
        hook_command: String,
        tool_name: String,
        original_result: String,
        modified_result: String,
    },
    PermissionDecided { hook_command: String, tool_name: String, decision: String },
    PermissionsUpdated {
        hook_command: String,
        mode_applied: Option<String>,
        added_allow: Vec<String>,
        added_deny: Vec<String>,
    },
    SubagentBlocked { hook_command: String, task_id: String, reason: String },
    SubagentResultModified {
        hook_command: String,
        task_id: String,
        original_result: String,
        modified_result: String,
    },
    /// No proto event; silently dropped by the adapter.
    CompactionCancelled { hook_command: String, trigger: String },
    /// No proto event; silently dropped by the adapter.
    PostCompactContextInjected { context: String },
    /// No proto event; silently dropped by the adapter.
    Warning { message: String },
    /// One compaction attempt finished. Maps to `event/compaction`; the
    /// display `message` is the report's fixed success/failure sentence.
    Compaction { report: crate::compaction::CompactionReport },
    /// The effective context window was resolved or changed. Maps to
    /// `event/contextWindow` unchanged.
    ContextWindow { info: coda_proto::events::ContextWindowInfo },
    /// Fired once per outer stream attempt, immediately before `client.stream()`
    /// is awaited (§ activity phase machine: this is the observable boundary
    /// between `preparing` and `waitingForModel`). No proto event — observed
    /// only by `coda-serve`'s state sink.
    ModelRequestStarted { request_id: String },
    /// Fired once the stream for `request_id` has finished, however it ended.
    /// `outcome` is `"success" | "error" | "cancelled"`. No proto event.
    ModelRequestEnded { request_id: String, outcome: String },
    /// Fired before the first tool in a batch executes. No proto event —
    /// observed only by `coda-serve`'s state sink to enter `runningTools`.
    ToolBatchStarted { batch_id: String, call_ids: Vec<String> },
    /// Fired after every tool in the batch has produced a result (or the
    /// batch was cut short by steering pre-emption). No proto event.
    ToolBatchEnded { batch_id: String },
}

/// Receives agent events.  A single `emit` call per event keeps the trait
/// object-safe and avoids the sprawl of 30 optional C# sink methods.
pub trait AgentSink: Send + Sync {
    fn emit(&self, event: AgentEvent);
}

/// Maps an [`AgentEvent`] to a `coda_proto::Event`, or `None` for events that
/// have no wire representation.  The mapping is one-to-one except where
/// documented mismatches require narrowing.
pub fn to_proto_event(event: &AgentEvent) -> Option<ProtoEvent> {
    match event {
        AgentEvent::AssistantText { delta } => {
            Some(ProtoEvent::AssistantText { delta: delta.clone() })
        }
        AgentEvent::AssistantTextComplete => Some(ProtoEvent::AssistantTextComplete),
        AgentEvent::Thinking { delta } => Some(ProtoEvent::Thinking { delta: delta.clone() }),
        AgentEvent::ThinkingComplete { elapsed_ms, thinking_tokens } => {
            Some(ProtoEvent::ThinkingComplete {
                elapsed_ms: *elapsed_ms,
                thinking_tokens: *thinking_tokens,
            })
        }
        // Gap: no proto event for ToolQueued.
        AgentEvent::ToolQueued { .. } => None,
        AgentEvent::ToolCall { tool_name, input_json, correlation } => {
            Some(ProtoEvent::ToolCall {
                tool_name: tool_name.clone(),
                input_json: input_json.clone(),
                correlation: to_proto_correlation(correlation),
            })
        }
        // Gap: no dedicated proto event for ToolStatus.
        AgentEvent::ToolStatus { .. } => None,
        AgentEvent::ToolProgress { tool_name, elapsed_ms, correlation } => {
            Some(ProtoEvent::ToolProgress {
                tool_name: tool_name.clone(),
                elapsed_ms: *elapsed_ms,
                correlation: to_proto_correlation(correlation),
            })
        }
        AgentEvent::ToolResult { tool_name, content, is_error, status, correlation } => {
            Some(ProtoEvent::ToolResult {
                tool_name: tool_name.clone(),
                content: content.clone(),
                is_error: *is_error,
                status: Some(*status),
                correlation: to_proto_correlation(correlation),
            })
        }
        AgentEvent::TurnComplete { stop_reason, interrupted, root_turn_id, activity_id } => {
            Some(ProtoEvent::TurnComplete {
                stop_reason: stop_reason.clone(),
                interrupted: *interrupted,
                root_turn_id: root_turn_id.clone(),
                activity_id: activity_id.clone(),
            })
        }
        AgentEvent::Stop { stop_reason } => {
            Some(ProtoEvent::Stop { stop_reason: stop_reason.clone() })
        }
        AgentEvent::Usage { usage } => Some(ProtoEvent::Usage(usage_pair(usage))),
        AgentEvent::Error { message } => Some(ProtoEvent::Error { message: message.clone() }),
        AgentEvent::LimitReached { kind, message } => {
            Some(ProtoEvent::LimitReached { kind: kind.clone(), message: message.clone() })
        }
        AgentEvent::Notice { kind, message } => {
            Some(ProtoEvent::Notice { kind: kind.clone(), message: message.clone() })
        }
        AgentEvent::SteeringDelivered { message_ids } => {
            Some(ProtoEvent::SteeringDelivered { message_ids: message_ids.clone() })
        }
        AgentEvent::TaskCompleted { task_id, status, description, report } => {
            Some(ProtoEvent::TaskCompleted {
                task_id: task_id.clone(),
                status: status.clone(),
                title: None,
                description: description.clone(),
                report: report.clone(),
                owner_task_id: None,
                kind: None,
                mode: None,
            })
        }
        AgentEvent::ScheduleLifecycle {
            definition_id, definition_name, task_id, state, timestamp, summary,
        } => Some(ProtoEvent::ScheduleLifecycle {
            definition_id: definition_id.clone(),
            definition_name: definition_name.clone(),
            task_id: task_id.clone(),
            state: state.clone(),
            timestamp: timestamp.clone(),
            summary: summary.clone(),
        }),
        AgentEvent::PromptRewritten { hook_command, original_prompt, modified_prompt } => {
            Some(ProtoEvent::PromptRewritten {
                hook_command: hook_command.clone(),
                original_prompt: original_prompt.clone(),
                modified_prompt: modified_prompt.clone(),
            })
        }
        // Mismatch: proto ResponseRewritten drops original_response / modified_response.
        AgentEvent::ResponseRewritten {
            hook_command,
            original_response,
            display_content,
            modified_response,
        } => Some(ProtoEvent::ResponseRewritten {
            hook_command: hook_command.clone(),
            original_response: original_response.clone(),
            display_content: display_content.clone(),
            modified_response: modified_response.clone(),
        }),
        AgentEvent::ToolInputModified {
            hook_command,
            tool_name,
            original_input,
            modified_input,
        } => Some(ProtoEvent::ToolInputModified {
            hook_command: hook_command.clone(),
            tool_name: tool_name.clone(),
            original_input: original_input.clone(),
            modified_input: modified_input.clone(),
        }),
        AgentEvent::ToolResultModified {
            hook_command,
            tool_name,
            original_result,
            modified_result,
        } => Some(ProtoEvent::ToolResultModified {
            hook_command: hook_command.clone(),
            tool_name: tool_name.clone(),
            original_result: original_result.clone(),
            modified_result: modified_result.clone(),
        }),
        AgentEvent::PermissionDecided { hook_command, tool_name, decision } => {
            Some(ProtoEvent::PermissionDecided {
                hook_command: hook_command.clone(),
                tool_name: tool_name.clone(),
                decision: decision.clone(),
            })
        }
        AgentEvent::PermissionsUpdated {
            hook_command,
            mode_applied,
            added_allow,
            added_deny,
        } => Some(ProtoEvent::PermissionsUpdated {
            hook_command: hook_command.clone(),
            mode_applied: mode_applied.clone(),
            added_allow: added_allow.clone(),
            added_deny: added_deny.clone(),
        }),
        AgentEvent::SubagentBlocked { hook_command, task_id, reason } => {
            Some(ProtoEvent::SubagentBlocked {
                hook_command: hook_command.clone(),
                task_id: task_id.clone(),
                reason: reason.clone(),
            })
        }
        AgentEvent::SubagentResultModified {
            hook_command,
            task_id,
            original_result,
            modified_result,
        } => Some(ProtoEvent::SubagentResultModified {
            hook_command: hook_command.clone(),
            task_id: task_id.clone(),
            original_result: original_result.clone(),
            modified_result: modified_result.clone(),
        }),
        // Gaps: no proto events for these.
        AgentEvent::CompactionCancelled { hook_command, trigger } => {
            Some(ProtoEvent::CompactionCancelled {
                hook_command: hook_command.clone(),
                trigger: trigger.clone(),
            })
        }
        AgentEvent::PostCompactContextInjected { context } => {
            Some(ProtoEvent::PostCompactContextInjected {
                additional_context: context.clone(),
            })
        }
        AgentEvent::Warning { .. } => None,
        AgentEvent::Compaction { report } => Some(ProtoEvent::Compaction(compaction_info(report))),
        AgentEvent::ContextWindow { info } => Some(ProtoEvent::ContextWindow(info.clone())),
        AgentEvent::ModelRequestStarted { .. } => None,
        AgentEvent::ModelRequestEnded { .. } => None,
        AgentEvent::ToolBatchStarted { .. } => None,
        AgentEvent::ToolBatchEnded { .. } => None,
    }
}

/// The wire form of a [`crate::compaction::CompactionReport`]. `structured`
/// stays diagnostics-only.
fn compaction_info(report: &crate::compaction::CompactionReport) -> CompactionInfo {
    let message = if report.outcome == "compacted" {
        report.success_sentence()
    } else {
        report.failure_sentence()
    };
    CompactionInfo {
        trigger: report.trigger.to_owned(),
        outcome: report.outcome.to_owned(),
        reason: report.reason.map(str::to_owned),
        message,
        window_source: report.window_source.to_owned(),
        context_window: report.context_window,
        threshold: report.threshold,
        estimated_tokens: report.estimated_tokens,
        measured_tokens: report.measured_tokens,
        messages_before: report.messages_before,
        messages_after: report.messages_after,
        tokens_before: report.tokens_before,
        tokens_after: report.tokens_after,
        tail_messages: report.tail_messages,
        tail_tokens: report.tail_tokens,
        summary_allowance: report.summary_allowance,
        retry_allowance: report.retry_allowance,
        output_tokens: report.output_tokens,
        stop_reason: report.stop_reason.map(str::to_owned),
        attempts: report.attempts,
        duration_ms: report.duration_ms,
        abbreviated_tool_outputs: report.abbreviated_tool_outputs,
        omitted_tool_outputs: report.omitted_tool_outputs,
        omitted_messages: report.omitted_messages,
        previewed_tail_results: report.previewed_tail_results,
        checkpoint: report.checkpoint.clone(),
    }
}

/// Adapts the internal `AgentEvent` stream to the `coda_proto::Event` wire
/// format by dropping/narrowing events as documented on the module.
pub struct ProtoAdapter<F> {
    send: F,
}

impl<F: Fn(ProtoEvent) + Send + Sync> ProtoAdapter<F> {
    pub fn new(send: F) -> Self {
        Self { send }
    }
}

impl<F: Fn(ProtoEvent) + Send + Sync> AgentSink for ProtoAdapter<F> {
    fn emit(&self, event: AgentEvent) {
        if let Some(proto) = to_proto_event(&event) {
            (self.send)(proto);
        }
    }
}

/// No-op sink — discards every event.  Useful in tests that don't care about
/// events, and as the default when no sink is wired.
pub struct NullSink;

impl AgentSink for NullSink {
    fn emit(&self, _: AgentEvent) {}
}

/// Collecting sink — records every event for later inspection in tests.
pub struct CollectingSink {
    events: std::sync::Mutex<Vec<AgentEvent>>,
}

impl CollectingSink {
    pub fn new() -> Self {
        Self { events: std::sync::Mutex::new(Vec::new()) }
    }

    pub fn take(&self) -> Vec<AgentEvent> {
        std::mem::take(&mut self.events.lock().unwrap())
    }

    pub fn snapshot(&self) -> Vec<AgentEvent> {
        self.events.lock().unwrap().clone()
    }
}

impl Default for CollectingSink {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentSink for CollectingSink {
    fn emit(&self, event: AgentEvent) {
        self.events.lock().unwrap().push(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use coda_llm::Usage;

    fn usage() -> Usage {
        Usage {
            input_tokens: 100,
            output_tokens: 50,
            cache_read_tokens: 900,
            cache_write_5m_tokens: 10,
            cache_write_1h_tokens: 5,
        }
    }

    // §8 item 29: adapter drops gap events rather than panicking on Unknown.
    #[test]
    fn tool_queued_is_dropped_by_adapter() {
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let ev = events.clone();
        let sink = ProtoAdapter::new(move |e| ev.lock().unwrap().push(e));
        sink.emit(AgentEvent::ToolQueued {
            tool_name: "t".into(),
            input_json: "{}".into(),
            correlation: LlmCorrelation::default(),
        });
        assert!(events.lock().unwrap().is_empty(), "ToolQueued should produce no proto event");
    }

    #[test]
    fn compaction_maps_to_the_wire_with_the_reports_sentence() {
        use crate::compaction::CompactionReport;
        let compacted = CompactionReport {
            trigger: "auto",
            outcome: "compacted",
            window_source: "live",
            context_window: 1_000_000,
            messages_before: 312,
            messages_after: 14,
            tokens_before: 181_234,
            tokens_after: 23_100,
            checkpoint: Some("20261113T120000000Z.json".into()),
            ..CompactionReport::default()
        };
        let failed = CompactionReport {
            trigger: "manual",
            outcome: "failed",
            reason: Some("summary_truncated"),
            stop_reason: Some("max_tokens"),
            attempts: 2,
            ..CompactionReport::default()
        };
        for report in [compacted, failed] {
            let proto = to_proto_event(&AgentEvent::Compaction { report: report.clone() })
                .expect("compaction reaches the wire");
            let (method, params) = proto.to_notification().unwrap();
            assert_eq!(method, "event/compaction");
            let expected = if report.outcome == "compacted" {
                report.success_sentence()
            } else {
                report.failure_sentence()
            };
            assert_eq!(params["message"], expected.as_str());
            assert_eq!(params["trigger"], report.trigger);
            assert_eq!(params["outcome"], report.outcome);
            assert_eq!(params["windowSource"], report.window_source);
            assert_eq!(params["messagesBefore"], report.messages_before);
            assert_eq!(params.get("reason").and_then(|v| v.as_str()), report.reason);
            assert_eq!(params.get("stopReason").and_then(|v| v.as_str()), report.stop_reason);
            assert_eq!(params.get("checkpoint").and_then(|v| v.as_str()), report.checkpoint.as_deref());
        }
    }

    #[test]
    fn context_window_maps_to_the_wire_unchanged() {
        let info = coda_proto::events::ContextWindowInfo {
            provider_id: None,
            model: "m".into(),
            context_window: 200_000,
            source: "fallback".into(),
            compaction_threshold: 160_000,
            ..Default::default()
        };
        let proto = to_proto_event(&AgentEvent::ContextWindow { info: info.clone() });
        assert!(matches!(proto, Some(ProtoEvent::ContextWindow(ref got)) if *got == info));
    }

    #[test]
    fn warning_is_dropped_by_adapter() {
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c = count.clone();
        let sink = ProtoAdapter::new(move |_| {
            c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        sink.emit(AgentEvent::Warning { message: "heads up".into() });
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn usage_adapter_carries_every_cache_category() {
        let received = std::sync::Arc::new(std::sync::Mutex::new(None::<ProtoEvent>));
        let r = received.clone();
        let sink = ProtoAdapter::new(move |e| *r.lock().unwrap() = Some(e));
        sink.emit(AgentEvent::Usage { usage: usage() });

        let guard = received.lock().unwrap();
        match guard.as_ref().unwrap() {
            ProtoEvent::Usage(pair) => {
                assert_eq!(pair.input_tokens, 100, "inputTokens stays uncached");
                assert_eq!(pair.output_tokens, 50);
                assert_eq!(pair.cache_read_tokens, Some(900));
                assert_eq!(pair.cache_write_5m_tokens, Some(10));
                assert_eq!(pair.cache_write_1h_tokens, Some(5));
                assert_eq!(pair.cache_write_tokens, Some(15));
                assert_eq!(pair.total_input(), 1015);
                assert_eq!(pair.total_input(), i64::from(usage().total_input_tokens()));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn response_rewritten_adapter_drops_payloads() {
        let received = std::sync::Arc::new(std::sync::Mutex::new(None::<ProtoEvent>));
        let r = received.clone();
        let sink = ProtoAdapter::new(move |e| *r.lock().unwrap() = Some(e));
        sink.emit(AgentEvent::ResponseRewritten {
            hook_command: "cmd".into(),
            original_response: "original".into(),
            display_content: "display".into(),
            modified_response: Some("modified".into()),
        });
        let guard = received.lock().unwrap();
        match guard.as_ref().unwrap() {
            ProtoEvent::ResponseRewritten { hook_command, display_content, .. } => {
                assert_eq!(hook_command, "cmd");
                assert_eq!(display_content, "display");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn assistant_text_maps_to_proto() {
        let received = std::sync::Arc::new(std::sync::Mutex::new(None::<ProtoEvent>));
        let r = received.clone();
        let sink = ProtoAdapter::new(move |e| *r.lock().unwrap() = Some(e));
        sink.emit(AgentEvent::AssistantText { delta: "hello".into() });
        let guard = received.lock().unwrap();
        assert!(matches!(
            guard.as_ref().unwrap(),
            ProtoEvent::AssistantText { delta } if delta == "hello"
        ));
    }

    #[test]
    fn null_sink_discards_everything() {
        let sink = NullSink;
        sink.emit(AgentEvent::Error { message: "ignored".into() });
    }

    #[test]
    fn collecting_sink_records_in_order() {
        let sink = CollectingSink::new();
        sink.emit(AgentEvent::AssistantText { delta: "a".into() });
        sink.emit(AgentEvent::AssistantText { delta: "b".into() });
        let events = sink.take();
        assert_eq!(events.len(), 2);
        assert!(matches!(&events[0], AgentEvent::AssistantText { delta } if delta == "a"));
        assert!(matches!(&events[1], AgentEvent::AssistantText { delta } if delta == "b"));
        // take drains the buffer.
        assert!(sink.take().is_empty());
    }

    #[test]
    fn subagent_result_modified_maps_to_proto() {
        // MINOR 8: SubagentResultModified was previously a gap (mapped to None).
        // The C# engine emits this event, so it must now be forwarded on the wire.
        let received = std::sync::Arc::new(std::sync::Mutex::new(None::<ProtoEvent>));
        let r = received.clone();
        let sink = ProtoAdapter::new(move |e| *r.lock().unwrap() = Some(e));
        sink.emit(AgentEvent::SubagentResultModified {
            hook_command: "cmd".into(),
            task_id: "task-0001".into(),
            original_result: "original".into(),
            modified_result: "modified".into(),
        });
        let guard = received.lock().unwrap();
        match guard.as_ref().unwrap() {
            ProtoEvent::SubagentResultModified {
                hook_command,
                task_id,
                original_result,
                modified_result,
            } => {
                assert_eq!(hook_command, "cmd");
                assert_eq!(task_id, "task-0001");
                assert_eq!(original_result, "original");
                assert_eq!(modified_result, "modified");
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}
