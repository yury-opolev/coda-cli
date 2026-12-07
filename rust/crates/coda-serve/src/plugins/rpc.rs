//! Serve-side glue for plugin management.
//!
//! Runs the synchronous [`PluginService`] off the async runtime and turns
//! `approval: "prompt"` (and `plugins/approve` with `decision: "prompt"`)
//! into an ordinary `request/question` round-trip, so
//! `session/getPendingRequests`, `session/resolveRequest`,
//! `session/cancelRequest` and a client disconnect all apply.
//!
//! Approval outcomes:
//!
//! | reply | result |
//! |---|---|
//! | `Approve` (any case) | the keys shown are approved: `approved` |
//! | any other answer, a JSON-RPC error, `session/cancelRequest` | `denied`, nothing recorded |
//! | disconnect, timeout, malformed reply | `cancelled`, nothing recorded |
//!
//! The install or update itself is never undone; only the approval differs.

use std::sync::Arc;

use coda_proto::plugins::{
    ApprovalDecision, ApprovalMode, ApprovalOutcome, PluginApproveParams, PluginOpResult,
    PluginStatus,
};
use coda_tool::{AnswerOutcome, NoAnswerReason};
use serde::Serialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::service::{PluginError, PluginErrorKind, PluginService};
use crate::dispatch::RpcError;
use crate::prompts::WireUserQuestion;

/// The message of every plugin method on a host without a plugin home.
pub const UNAVAILABLE: &str = "plugin management is not available in this engine host";

/// Longest definition shown in an approval question, per component.
const DEFINITION_CAP: usize = 400;

const APPROVE: &str = "Approve";
const DENY: &str = "Deny";

/// `-32000` with `data.kind = "unsupported"`.
pub fn unavailable() -> RpcError {
    PluginError::new(PluginErrorKind::Unsupported, UNAVAILABLE).into()
}

/// Runs `f` on the blocking pool.
pub async fn run<T, F>(service: &Arc<PluginService>, f: F) -> Result<T, RpcError>
where
    T: Send + 'static,
    F: FnOnce(&PluginService) -> Result<T, PluginError> + Send + 'static,
{
    let service = Arc::clone(service);
    tokio::task::spawn_blocking(move || f(&service))
        .await
        .map_err(|e| RpcError::internal(format!("plugin operation failed: {e}")))?
        .map_err(RpcError::from)
}

pub fn to_value<T: Serialize>(value: &T) -> Result<Value, RpcError> {
    serde_json::to_value(value).map_err(|e| RpcError::internal(e.to_string()))
}

/// Applies `mode` to the result of an install or update.
pub async fn apply_approval_mode(
    service: &Arc<PluginService>,
    question: &WireUserQuestion,
    mode: ApprovalMode,
    result: PluginOpResult,
) -> Result<PluginOpResult, RpcError> {
    match mode {
        ApprovalMode::None => Ok(result),
        ApprovalMode::Prompt => prompt_for_approval(service, question, result).await,
    }
}

/// `plugins/approve`.
pub async fn approve(
    service: &Arc<PluginService>,
    question: &WireUserQuestion,
    p: PluginApproveParams,
) -> Result<PluginOpResult, RpcError> {
    match p.decision {
        ApprovalDecision::Approve => {
            if p.keys.is_empty() {
                return Err(RpcError::invalid_params(
                    "`decision: \"approve\"` requires the `keys` the user was shown",
                ));
            }
            run(service, move |s| s.approve(&p.name, &p.keys)).await
        }
        ApprovalDecision::Deny => run(service, move |s| s.deny(&p.name)).await,
        ApprovalDecision::Prompt => {
            let name = p.name.clone();
            let status = run(service, move |s| {
                let policy = s.policy();
                if !policy.enabled {
                    return Err(PluginError::new(
                        PluginErrorKind::NotAuthorized,
                        policy
                            .reason
                            .unwrap_or_else(|| "plugin management is disabled".into()),
                    ));
                }
                s.status(&name)
            })
            .await?;
            let base = PluginOpResult {
                operation: "approve".into(),
                status: if status.pending_approval.is_empty() {
                    "nothingPending"
                } else {
                    "approvalRequired"
                }
                .into(),
                approval: Some(ApprovalOutcome {
                    state: status.trust.clone(),
                    pending: status.pending_approval.clone(),
                    approved: Vec::new(),
                }),
                plugin: Some(status),
                ..Default::default()
            };
            prompt_for_approval(service, question, base).await
        }
    }
}

/// Asks the user about every affected plugin with pending components.
async fn prompt_for_approval(
    service: &Arc<PluginService>,
    question: &WireUserQuestion,
    mut result: PluginOpResult,
) -> Result<PluginOpResult, RpcError> {
    let mut candidates: Vec<PluginStatus> = Vec::new();
    for status in result.plugin.iter().chain(result.plugins.iter()) {
        if !status.pending_approval.is_empty()
            && !candidates
                .iter()
                .any(|c| c.name.eq_ignore_ascii_case(&status.name))
        {
            candidates.push(status.clone());
        }
    }
    if candidates.is_empty() {
        return Ok(result);
    }

    let mut states: Vec<&'static str> = Vec::new();
    let mut approved = Vec::new();
    let mut pending = Vec::new();
    for plugin in candidates {
        let keys: Vec<String> = plugin
            .pending_approval
            .iter()
            .map(|c| c.key.clone())
            .collect();
        let reply = question
            .ask_impl(
                &approval_question(&plugin),
                &[APPROVE.to_owned(), DENY.to_owned()],
                false,
                false,
                CancellationToken::new(),
            )
            .await;
        match reply.outcome {
            AnswerOutcome::Answered(answer) if answer.trim().eq_ignore_ascii_case(APPROVE) => {
                let name = plugin.name.clone();
                match run(service, move |s| s.approve(&name, &keys)).await {
                    Ok(done) => {
                        let outcome = done.approval.unwrap_or_default();
                        states.push(if outcome.state == "partial" {
                            "partial"
                        } else {
                            "approved"
                        });
                        approved.extend(outcome.approved);
                        pending.extend(outcome.pending);
                        result.reload.required |= done.reload.required;
                        if result.reload.required && result.reload.reason.is_none() {
                            result.reload = done.reload.clone();
                        }
                        if let Some(updated) = done.plugin {
                            replace_status(&mut result, updated);
                        }
                    }
                    Err(e) => {
                        // Typically `approvalChanged`: the definition changed
                        // while the user was looking at it.
                        result.warnings.push(format!(
                            "approval for '{}' was not recorded: {}",
                            plugin.name, e.message
                        ));
                        states.push("pending");
                        pending.extend(plugin.pending_approval.iter().cloned());
                    }
                }
            }
            AnswerOutcome::Answered(_) | AnswerOutcome::NoAnswer(NoAnswerReason::Declined) => {
                states.push("denied");
                pending.extend(plugin.pending_approval.iter().cloned());
            }
            AnswerOutcome::NoAnswer(_) | AnswerOutcome::Parked { .. } => {
                states.push("cancelled");
                pending.extend(plugin.pending_approval.iter().cloned());
            }
        }
    }

    let state = if states.iter().all(|s| *s == states[0]) {
        states[0]
    } else {
        "partial"
    };
    result.status = match state {
        "approved" | "partial" if !approved.is_empty() => "approved",
        "pending" => "approvalRequired",
        other => other,
    }
    .into();
    result.approval = Some(ApprovalOutcome {
        state: state.into(),
        pending,
        approved,
    });
    Ok(result)
}

fn replace_status(result: &mut PluginOpResult, updated: PluginStatus) {
    if let Some(p) = result.plugin.as_mut().filter(|p| p.name == updated.name) {
        *p = updated.clone();
    }
    for p in result.plugins.iter_mut().filter(|p| p.name == updated.name) {
        *p = updated.clone();
    }
}

/// The approval question: the plugin, where it comes from, and every pending
/// component with its definition.
pub fn approval_question(plugin: &PluginStatus) -> String {
    let mut text =
        format!(
        "Plugin '{}'{} from {} ({}) wants to run these executable components on the engine host:\n",
        plugin.name,
        plugin.version.as_deref().map(|v| format!(" {v}")).unwrap_or_default(),
        plugin.source,
        plugin.root,
    );
    for c in &plugin.pending_approval {
        let definition = serde_json::to_string(&c.definition).unwrap_or_default();
        text.push_str(&format!(
            "\n- {}: {}",
            c.label,
            truncate(&definition, DEFINITION_CAP)
        ));
    }
    text.push_str("\n\nThey will run with your permissions on the engine host. Approve them?");
    text
}

fn truncate(text: &str, cap: usize) -> String {
    if text.chars().count() <= cap {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(cap).collect();
    out.push('…');
    out
}
