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
//! | `Approve`, but the engine began draining meanwhile | `cancelled`, nothing recorded |
//! | any other answer, a JSON-RPC error, `session/cancelRequest` | `denied`, nothing recorded |
//! | disconnect, timeout, malformed reply | `cancelled`, nothing recorded |
//!
//! A plugin whose definitions are too long to show in full is never asked
//! about: it stays pending (`approvalRequired`) with a warning naming the keys.
//! Several plugins aggregate (`aggregate`): nothing approved is the shared
//! failure state (`denied` when mixed and any was denied, else `cancelled`);
//! everything approved is `approved`; anything else is `partial`.
//!
//! The install or update itself is never undone; only the approval differs.

use std::path::Path;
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
use crate::state::requests::DEFAULT_DISPLAY_TEXT_CAP;

/// The message of every plugin method on a host without a plugin home.
pub const UNAVAILABLE: &str = "plugin management is not available in this engine host";

/// Longest definition (characters) shown in an approval question. Longer
/// ones are never truncated: the user is sent to `plugins/inventory`.
const DEFINITION_LIMIT: usize = 4_000;

/// Refusal of a change while the engine drains for a planned restart.
pub const RESTARTING: &str =
    "the engine is restarting; plugin changes are refused until it is back";

/// Whether the engine is draining for a planned restart.
pub type DrainCheck<'a> = &'a (dyn Fn() -> bool + Send + Sync);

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

/// Resolves a relative filesystem `source` (`.`, `..`, or starting with
/// `./`, `../`, `.\`, `..\`) against `base`; anything else is returned as is.
pub fn resolve_relative_source(source: &str, base: &Path) -> String {
    let source = source.trim();
    let relative = matches!(source, "." | "..")
        || ["./", "../", ".\\", "..\\"]
            .iter()
            .any(|p| source.starts_with(p));
    if relative {
        base.join(source).to_string_lossy().into_owned()
    } else {
        source.to_owned()
    }
}

/// A trimmed optional name or id; blank is absent.
pub fn trimmed(value: Option<String>) -> Option<String> {
    value.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

/// A trimmed required name or id.
pub fn required(value: Option<String>, field: &str) -> Result<String, RpcError> {
    trimmed(value).ok_or_else(|| RpcError::invalid_params(format!("`{field}` is required")))
}

/// Applies `mode` to the result of an install or update.
pub async fn apply_approval_mode(
    service: &Arc<PluginService>,
    question: &WireUserQuestion,
    draining: DrainCheck<'_>,
    mode: ApprovalMode,
    result: PluginOpResult,
) -> Result<PluginOpResult, RpcError> {
    match mode {
        ApprovalMode::None => Ok(result),
        ApprovalMode::Prompt => prompt_for_approval(service, question, draining, result).await,
    }
}

/// `plugins/approve`.
pub async fn approve(
    service: &Arc<PluginService>,
    question: &WireUserQuestion,
    draining: DrainCheck<'_>,
    mut p: PluginApproveParams,
) -> Result<PluginOpResult, RpcError> {
    p.name = required(Some(p.name), "name")?;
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
            prompt_for_approval(service, question, draining, base).await
        }
    }
}

/// What happened to one plugin's pending components.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// Everything shown was approved and nothing is left pending.
    Approved,
    /// Approved, but components remain pending.
    Partial,
    Denied,
    Cancelled,
    /// Not asked, or the approval could not be recorded.
    Pending,
}

impl Outcome {
    fn state(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::Partial => "partial",
            Self::Denied => "denied",
            Self::Cancelled => "cancelled",
            Self::Pending => "pending",
        }
    }
}

/// The overall approval state of several plugins' outcomes.
fn aggregate(outcomes: &[Outcome]) -> &'static str {
    let approved = |o: &Outcome| matches!(o, Outcome::Approved | Outcome::Partial);
    let failures: Vec<Outcome> = outcomes.iter().copied().filter(|o| !approved(o)).collect();
    if !outcomes.iter().any(approved) {
        match failures.first() {
            None => "pending",
            Some(first) if failures.iter().all(|o| o == first) => first.state(),
            Some(_) if failures.contains(&Outcome::Denied) => "denied",
            Some(_) => "cancelled",
        }
    } else if outcomes.iter().all(|o| *o == Outcome::Approved) {
        "approved"
    } else {
        "partial"
    }
}

/// The result `status` for an approval `state`.
fn status_for(state: &str) -> &str {
    if state == "pending" {
        "approvalRequired"
    } else {
        state
    }
}

/// Asks the user about every affected plugin with pending components.
async fn prompt_for_approval(
    service: &Arc<PluginService>,
    question: &WireUserQuestion,
    draining: DrainCheck<'_>,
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

    let mut outcomes: Vec<Outcome> = Vec::new();
    let mut approved = Vec::new();
    let mut pending = Vec::new();
    for plugin in candidates {
        let keys: Vec<String> = plugin
            .pending_approval
            .iter()
            .map(|c| c.key.clone())
            .collect();
        let Some(text) = approval_question(&plugin) else {
            result.warnings.push(format!(
                "'{}': definitions are too long to show in an approval prompt; review them with \
                 plugins/inventory and approve with plugins/approve {}",
                plugin.name,
                serde_json::to_string(&keys).unwrap_or_default()
            ));
            outcomes.push(Outcome::Pending);
            pending.extend(plugin.pending_approval.iter().cloned());
            continue;
        };
        let reply = question
            .ask_impl(
                &text,
                &[APPROVE.to_owned(), DENY.to_owned()],
                false,
                false,
                CancellationToken::new(),
            )
            .await;
        match reply.outcome {
            AnswerOutcome::Answered(answer)
                if answer.trim().eq_ignore_ascii_case(APPROVE) && draining() =>
            {
                result.warnings.push(format!(
                    "approval for '{}' was not recorded: {RESTARTING}",
                    plugin.name
                ));
                outcomes.push(Outcome::Cancelled);
                pending.extend(plugin.pending_approval.iter().cloned());
            }
            AnswerOutcome::Answered(answer) if answer.trim().eq_ignore_ascii_case(APPROVE) => {
                let name = plugin.name.clone();
                match run(service, move |s| s.approve(&name, &keys)).await {
                    Ok(done) => {
                        let outcome = done.approval.unwrap_or_default();
                        outcomes.push(
                            if outcome.state == "partial" || !outcome.pending.is_empty() {
                                Outcome::Partial
                            } else {
                                Outcome::Approved
                            },
                        );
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
                        outcomes.push(Outcome::Pending);
                        pending.extend(plugin.pending_approval.iter().cloned());
                    }
                }
            }
            AnswerOutcome::Answered(_) | AnswerOutcome::NoAnswer(NoAnswerReason::Declined) => {
                outcomes.push(Outcome::Denied);
                pending.extend(plugin.pending_approval.iter().cloned());
            }
            AnswerOutcome::NoAnswer(_) | AnswerOutcome::Parked { .. } => {
                outcomes.push(Outcome::Cancelled);
                pending.extend(plugin.pending_approval.iter().cloned());
            }
        }
    }

    let state = aggregate(&outcomes);
    result.status = status_for(state).into();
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
/// component with its full definition. `None` when a definition or the whole
/// question is too long to show untruncated.
pub fn approval_question(plugin: &PluginStatus) -> Option<String> {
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
        if definition.chars().count() > DEFINITION_LIMIT {
            return None;
        }
        text.push_str(&format!("\n- {}: {definition}", c.label));
    }
    text.push_str("\n\nThey will run with your permissions on the engine host. Approve them?");
    (text.len() <= DEFAULT_DISPLAY_TEXT_CAP).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use Outcome::*;

    #[test]
    fn the_overall_state_follows_the_per_plugin_outcomes() {
        assert_eq!(aggregate(&[Denied]), "denied");
        assert_eq!(aggregate(&[Cancelled, Cancelled]), "cancelled");
        assert_eq!(aggregate(&[Pending]), "pending");
        assert_eq!(aggregate(&[Cancelled, Denied]), "denied");
        assert_eq!(aggregate(&[Pending, Cancelled]), "cancelled");
        assert_eq!(aggregate(&[Approved, Approved]), "approved");
        assert_eq!(aggregate(&[Approved, Denied]), "partial");
        assert_eq!(aggregate(&[Approved, Pending]), "partial");
        assert_eq!(aggregate(&[Partial]), "partial");
        assert_eq!(status_for("pending"), "approvalRequired");
        assert_eq!(status_for("partial"), "partial");
    }

    #[test]
    fn relative_sources_resolve_against_the_base() {
        let base = Path::new("/ws");
        for source in [".", "..", "./p", "../p", ".\\p", "..\\p#main"] {
            assert_eq!(
                resolve_relative_source(source, base),
                base.join(source).to_string_lossy(),
                "{source}"
            );
        }
        for source in ["p@m", "owner/repo", "https://x/y.git", "/abs", ".hidden"] {
            assert_eq!(resolve_relative_source(source, base), source);
        }
    }
}
