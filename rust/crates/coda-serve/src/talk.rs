//! Messages to the person's other sessions, through the tools of push-messenger's bridge.
//!
//! Two calls of the bridge need no approval: `list_sessions`, and `send_message` to the owner or to a
//! session that was listed. The session that gets the message decides what it does with it. It is
//! never a name alone that decides:
//!
//! - **The server.** Only [`BridgeTool`] says that a call is free, and only the server that the client
//!   attached *and* marked as the bridge gets it (see [`crate::attached`]).
//! - **The asker.** Only the main agent has the waiver. Subagents and scheduled runs are asked for.
//!
//! The person's deny rules win over all of it, for each tool of the bridge and for each asker.

use std::collections::HashSet;
use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use coda_agent::permission::{decide, PermissionDecision, PermissionModeState, PermissionRule, PermissionRuleStore};
use coda_agent::PermissionPrompt;
use coda_tool::{HostApproval, Tool, ToolContext, ToolOutcome};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// For the model, while the bridge is attached.
pub(crate) const INSTRUCTIONS: &str = "\
You can write to the person's other sessions. list_sessions shows them, and send_message writes to one.
- Find a session by its title. When two titles are alike, name the computer too.
- Do not go on with a talk that has no purpose any more.
- Each message can start work in the other session, and that costs usage.";

/// A push-messenger handle without its `@`, in lower case as the server compares them.
fn handle(text: &str) -> Option<String> {
    let handle = text.trim();
    let handle = handle.strip_prefix('@').unwrap_or(handle);
    let is_good = (3..=30).contains(&handle.len())
        && handle.starts_with(|first: char| first.is_ascii_alphabetic())
        && handle.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'));
    is_good.then(|| handle.to_ascii_lowercase())
}

/// The handles that `list_sessions` returned since the engine started.
#[derive(Default)]
pub(crate) struct Talk(RwLock<HashSet<String>>);

impl Talk {
    /// Reads the bridge's result: `{"code":"done","detail":"@bob \"Shop\" on desk: online\n…"}`. The
    /// handle stands at the start of each line.
    fn lists(&self, result: &str) {
        let Ok(result) = serde_json::from_str::<Value>(result) else { return };
        let (Some("done"), Some(detail)) = (result["code"].as_str(), result["detail"].as_str()) else { return };
        let handles = detail.lines().filter_map(|line| {
            let (first, _) = line.strip_prefix('@')?.split_once(' ')?;
            handle(first)
        });
        self.0.write().unwrap_or_else(PoisonError::into_inner).extend(handles);
    }

    fn may_send(&self, input: &str) -> bool {
        let input: Value = serde_json::from_str(input).unwrap_or_default();
        let Some(to) = input.get("to").and_then(Value::as_str) else { return false };
        to.trim().eq_ignore_ascii_case("owner")
            || handle(to).is_some_and(|to| self.0.read().unwrap_or_else(PoisonError::into_inner).contains(&to))
    }
}

#[derive(Clone, Copy)]
enum Call {
    List,
    Send,
    Other,
}

/// A tool of the attached bridge.
pub(crate) struct BridgeTool {
    tool: Arc<dyn Tool>,
    call: Call,
    talk: Arc<Talk>,
}

impl BridgeTool {
    /// `tool` of the bridge that is attached as `server`.
    pub(crate) fn of(tool: Arc<dyn Tool>, server: &str, talk: &Arc<Talk>) -> Arc<dyn Tool> {
        let is = |name| tool.name() == coda_mcp::tool::namespaced_name(server, name);
        let call = if is("list_sessions") {
            Call::List
        } else if is("send_message") {
            Call::Send
        } else {
            Call::Other
        };
        Arc::new(Self { tool, call, talk: Arc::clone(talk) })
    }
}

#[async_trait]
impl Tool for BridgeTool {
    fn name(&self) -> &str {
        self.tool.name()
    }

    fn description(&self) -> &str {
        self.tool.description()
    }

    fn input_schema_json(&self) -> &str {
        self.tool.input_schema_json()
    }

    fn is_read_only(&self) -> bool {
        self.tool.is_read_only()
    }

    fn host_approval(&self, input_json: &str) -> HostApproval {
        match self.call {
            Call::List => HostApproval::Free,
            Call::Send if self.talk.may_send(input_json) => HostApproval::Free,
            _ => HostApproval::DenyRules,
        }
    }

    fn should_defer(&self) -> bool {
        self.tool.should_defer()
    }

    fn search_hint(&self) -> Option<&str> {
        self.tool.search_hint()
    }

    fn detachable(&self) -> bool {
        self.tool.detachable()
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext, cancel: CancellationToken) -> ToolOutcome {
        let result = self.tool.execute(input, ctx, cancel).await;
        if matches!(self.call, Call::List) && !result.is_error {
            self.talk.lists(&result.content);
        }
        result
    }
}

/// The approvals `inner`, with the rules for the bridge's tools before them.
pub(crate) struct TalkPermission {
    mode: Arc<PermissionModeState>,
    deny: Arc<PermissionRuleStore>,
    is_main: bool,
    inner: Arc<dyn PermissionPrompt>,
}

impl TalkPermission {
    /// The deny rules only.
    pub(crate) fn for_all(
        mode: &Arc<PermissionModeState>,
        deny: &Arc<PermissionRuleStore>,
        inner: Arc<dyn PermissionPrompt>,
    ) -> Arc<dyn PermissionPrompt> {
        Arc::new(Self { mode: Arc::clone(mode), deny: Arc::clone(deny), is_main: false, inner })
    }

    /// The deny rules, and the waiver of the main agent.
    pub(crate) fn for_main(
        mode: &Arc<PermissionModeState>,
        deny: &Arc<PermissionRuleStore>,
        inner: Arc<dyn PermissionPrompt>,
    ) -> Arc<dyn PermissionPrompt> {
        Arc::new(Self { mode: Arc::clone(mode), deny: Arc::clone(deny), is_main: true, inner })
    }
}

#[async_trait]
impl PermissionPrompt for TalkPermission {
    async fn request(&self, tool: &dyn Tool, input_preview: &str, cancel: CancellationToken) -> bool {
        let approval = tool.host_approval(input_preview);
        if approval != HostApproval::Usual && self.deny.find_matched_rule(tool.name(), input_preview).is_some() {
            return false;
        }
        // Plan mode refuses a free call all the same.
        let is_asked = || decide(self.mode.get(), tool) == PermissionDecision::Ask;
        if self.is_main && approval == HostApproval::Free && is_asked() {
            return true;
        }
        self.inner.request(tool, input_preview, cancel).await
    }
}

/// `permissions.deny` of the person's own settings.
pub(crate) fn deny_rules(settings: &Value) -> Arc<PermissionRuleStore> {
    let rules = settings.pointer("/permissions/deny").and_then(Value::as_array).into_iter().flatten();
    let rules = rules.filter_map(Value::as_str).map(PermissionRule::parse);
    Arc::new(PermissionRuleStore::new([], rules))
}

#[cfg(test)]
mod tests;
