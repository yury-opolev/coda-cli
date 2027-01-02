//! Shared request and interaction-response payloads for the additive serve API.
//!
//! The server applies semantic validation (bounds, fences and pending-request
//! kind) after deserialization. These DTOs define the actual parser shape.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Current Rust contract methods that require a completed handshake.
///
/// The `plugins/*` and `marketplaces/*` management methods are deliberately
/// absent: they act on the engine host's plugin home, not on a session, so a
/// client may inspect and change plugins before (or without) `initialize`.
pub const INITIALIZATION_GATED_METHODS: &[&str] = &[
    crate::messages::method::GET_HISTORY,
    crate::messages::method::GET_PENDING_REQUESTS,
    crate::messages::method::RESOLVE_REQUEST,
    crate::messages::method::CANCEL_REQUEST,
    crate::messages::method::CONFIG_SET,
    crate::messages::method::BACKGROUND_ALL,
    crate::messages::method::STOP_ALL_TASKS,
    crate::messages::method::TASK_BACKGROUND,
    crate::messages::method::TASK_STOP,
    crate::messages::method::TASK_SEND,
    crate::messages::method::ASK_ASIDE,
    crate::messages::method::PREPARE_RESTART,
    crate::messages::method::TASK_SUSPEND,
    crate::messages::method::TASK_RESUME,
    crate::messages::method::SUSPEND_ALL_TASKS,
    crate::messages::method::RESUME_ALL_TASKS,
    crate::messages::method::MCP_AUTH,
    crate::messages::method::MCP_ATTACH,
    crate::messages::method::SET_SYSTEM_CONTEXT,
    crate::messages::method::SET_NAME,
    crate::messages::method::CHECK_SAVED,
    crate::messages::method::HAND_OVER,
    crate::messages::method::TAKE_BACK,
];

/// Which tasks `session/listTasks` (and the model's `task_list`) return.
///
/// `active` is every task not yet finished — `running` (foreground or
/// background, with or without output, including parked subagents) or
/// `suspended` (paused at a safe point). `suspended` is only the suspended
/// ones. `terminal` is `completed`, `failed` and `stopped`. `all` is
/// everything, the behaviour when no filter is given. Filtering is
/// presentation only: no record, output or completion is affected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub enum TaskStatusFilter {
    Active,
    Suspended,
    Terminal,
    #[default]
    All,
}

impl TaskStatusFilter {
    /// Whether a task whose status has the wire spelling `status`
    /// (`running`, `suspended`, `completed`, `failed`, `stopped`) passes.
    pub fn admits_status(self, status: &str) -> bool {
        let live = matches!(status, "running" | "suspended");
        match self {
            TaskStatusFilter::Active => live,
            TaskStatusFilter::Suspended => status == "suspended",
            TaskStatusFilter::Terminal => !live,
            TaskStatusFilter::All => true,
        }
    }

    /// Parses the wire spelling; `None` for anything else.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "active" => Some(TaskStatusFilter::Active),
            "suspended" => Some(TaskStatusFilter::Suspended),
            "terminal" => Some(TaskStatusFilter::Terminal),
            "all" => Some(TaskStatusFilter::All),
            _ => None,
        }
    }
}

/// `session/listTasks`. Every field is optional; `{}` lists all tasks.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ListTasksParams {
    /// Absent means `all`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_filter: Option<TaskStatusFilter>,
}

/// A side question (`session/askAside`).
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct AskAsideParams {
    pub question: String,
}

/// Names one registered task (`task/background`, `task/stop`).
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TaskIdParams {
    pub task_id: String,
}

/// A user message for one running subagent (`task/send`).
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TaskSendParams {
    pub task_id: String,
    pub text: String,
}

/// `session/prepareRestart`. Every field is optional.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct PrepareRestartParams {
    /// How long to wait for running work before interrupting it. Default
    /// 600000, maximum 3600000; `0` interrupts immediately.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drain_timeout_ms: Option<u64>,
    /// Free text recorded in the restart file and the `[restart]` note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The last `notify_user` cursor the client has shown; later ones are
    /// saved and re-delivered after the restart. Absent means `0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_cursor: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SetModelParams {
    #[serde(default)]
    pub model: String,
}

/// One host-provided system-context block. Limits: `key` is 1–64 characters
/// of `[a-z0-9._-]`; `text` is plain text of at most 2000 characters.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SystemContextEntry {
    pub key: String,
    pub text: String,
}

/// `session/setSystemContext`. `text: null` (or absent) removes the key.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SetSystemContextParams {
    /// Must be the engine's active session id.
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// The block is for this session while this engine runs: it is not saved, and a fork does not get it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub transient: bool,
}

/// The keys now held, in the order they appear in the prompt. Never the text.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SetSystemContextResult {
    pub ok: bool,
    pub keys: Vec<String>,
}

/// `session/setName`. Only the person names a session: a client never sends a text of the model, of a
/// project or of another session here.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SetSessionNameParams {
    /// Must be the engine's active session id.
    #[serde(default)]
    pub session_id: String,
    /// 1 to 60 characters, without control, direction and invisible characters.
    #[serde(default)]
    pub name: String,
}

/// The name as it is kept: trimmed, with one space between its words.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SetSessionNameResult {
    pub ok: bool,
    pub name: String,
}

/// `session/checkSaved`.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct CheckSavedResult {
    /// The conversation in the session file is not the one that this engine read or saved last: another
    /// engine went on with the session. The next save of this one would replace that part.
    #[serde(default)]
    pub changed_elsewhere: bool,
}

/// `session/handOver`. From now on this engine saves nothing and begins no turn, until `session/takeBack`.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct HandOverResult {
    pub ok: bool,
    /// For `initialize.handOverKey` of the new engine. It works once. Missing when there is no lock that the
    /// new engine would need.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct HooksInfoParams {
    #[serde(default)]
    pub index: i32,
}

#[derive(Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct HooksTrustParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook_hash: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct RewindParams {
    /// Exchanges to remove. The legacy handler treats absence or zero as one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n: Option<u32>,
}

#[derive(Debug, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ForkParams {}

#[derive(Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct GetStateParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sections: Option<Vec<String>>,
}

#[derive(Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct GetEventsParams {
    #[serde(default)]
    pub engine_instance_id: String,
    #[serde(default)]
    pub after_cursor: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<i64>,
}

/// `session/pendingMessages` — non-destructive recovery of engine-owned user
/// notifications (Stage 2 `notify_user`).
///
/// `after_cursor` is the **bus's own cursor**, not an `EventBus` seq (see
/// `coda_agent::message` module docs) — `0` means "from the beginning".
/// Public and valid **before** `initialize`: an API-only external frontend
/// must be able to recover pending notifications without any local state.
///
/// `engine_instance_id`, when supplied, fences the read exactly like
/// `session/getHistory`'s: the bus is engine-process-scoped (a fresh process
/// starts a fresh bus at cursor `0`), so a cursor minted by a previous
/// process is not a position in the current one's ring. Supplying it lets a
/// client detect a silent engine replacement instead of reading a
/// coincidentally-valid cursor into the wrong process's notifications.
#[derive(Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct PendingMessagesParams {
    #[serde(default)]
    pub after_cursor: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_instance_id: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct GetHistoryParams {
    /// Absent means the live session; saved IDs are scoped to the engine workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Exact history-reset fence; stale values are refused, not ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_epoch: Option<i64>,
    /// Exact committed-length fence across pages of one logical read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_history_length: Option<i64>,
    /// Refuse a read from a replacement engine instance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_instance_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_index: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_live: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ListSessionsParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<i64>,
}

#[derive(Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ResolveRequestParams {
    #[serde(default)]
    pub request_id: String,
    /// Validated against the pending request: `{allow}`, `{answer}` or `{approve}`.
    #[serde(default)]
    pub outcome: Value,
}

#[derive(Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct CancelRequestParams {
    #[serde(default)]
    pub request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ConfigSetParams {
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub value: Value,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct GetPendingRequestsResult {
    pub requests: Vec<crate::state::PendingRequestDto>,
    pub engine_instance_id: String,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub enum RequestResolutionState {
    Resolved,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ResolveRequestResult {
    pub ok: bool,
    pub state: RequestResolutionState,
    pub request_id: String,
    pub outcome: String,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct CancelRequestResult {
    pub ok: bool,
    pub request_id: String,
    pub applied_default: String,
    pub outcome: String,
    /// Echoes the optional reason; the existing response uses null when absent.
    pub reason: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_tasks_params_accept_the_four_filters_and_refuse_others() {
        let parse = |v: Value| serde_json::from_value::<ListTasksParams>(v);
        assert_eq!(parse(serde_json::json!({})).unwrap().status_filter, None);
        for (wire, filter) in [
            ("active", TaskStatusFilter::Active),
            ("suspended", TaskStatusFilter::Suspended),
            ("terminal", TaskStatusFilter::Terminal),
            ("all", TaskStatusFilter::All),
        ] {
            let params = parse(serde_json::json!({ "statusFilter": wire })).unwrap();
            assert_eq!(params.status_filter, Some(filter));
            assert_eq!(TaskStatusFilter::parse(wire), Some(filter));
        }
        let error = parse(serde_json::json!({ "statusFilter": "done" })).unwrap_err().to_string();
        assert!(error.contains("done") && error.contains("active"), "{error}");
        assert_eq!(TaskStatusFilter::parse("Active"), None);
    }

    #[test]
    fn prepare_restart_params_camel_case() {
        let params: PrepareRestartParams = serde_json::from_value(serde_json::json!({
            "drainTimeoutMs": 0, "reason": "upgrade", "deliveredCursor": 12
        }))
        .unwrap();
        assert_eq!(params.drain_timeout_ms, Some(0));
        assert_eq!(params.reason.as_deref(), Some("upgrade"));
        assert_eq!(params.delivered_cursor, Some(12));
        let empty: PrepareRestartParams = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(empty, PrepareRestartParams::default());
        assert_eq!(serde_json::to_value(&empty).unwrap(), serde_json::json!({}));

        let result = crate::responses::PrepareRestartResult {
            ok: true,
            restart_file: "C:\\w\\.coda\\sessions\\s1.restart.json".into(),
            drained: false,
            interrupted_tasks: 1,
            interrupted_requests: 0,
            suspended_tasks: vec!["task-00000002".into()],
        };
        assert_eq!(serde_json::to_value(&result).unwrap(), serde_json::json!({
            "ok": true, "restartFile": "C:\\w\\.coda\\sessions\\s1.restart.json",
            "drained": false, "interruptedTasks": 1, "interruptedRequests": 0,
            "suspendedTasks": ["task-00000002"],
        }));
    }

    #[test]
    fn task_suspension_methods_are_initialization_gated() {
        use crate::messages::method as m;
        for method in [
            m::PREPARE_RESTART, m::TASK_SUSPEND, m::TASK_RESUME, m::SUSPEND_ALL_TASKS,
            m::RESUME_ALL_TASKS,
        ] {
            assert!(INITIALIZATION_GATED_METHODS.contains(&method), "{method}");
        }
    }

    #[test]
    fn each_filter_admits_exactly_its_statuses() {
        let admitted = |filter: TaskStatusFilter| -> Vec<&str> {
            ["running", "suspended", "completed", "failed", "stopped"]
                .into_iter()
                .filter(|status| filter.admits_status(status))
                .collect()
        };
        assert_eq!(admitted(TaskStatusFilter::Active), ["running", "suspended"]);
        assert_eq!(admitted(TaskStatusFilter::Suspended), ["suspended"]);
        assert_eq!(admitted(TaskStatusFilter::Terminal), ["completed", "failed", "stopped"]);
        assert_eq!(admitted(TaskStatusFilter::All).len(), 5);
    }
}
