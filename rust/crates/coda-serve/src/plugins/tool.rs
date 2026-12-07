//! Assistant tools for plugin management: a read-only `plugin_inventory` and
//! a gated `plugin_manage`. Both call the host's [`PluginService`]; neither
//! can approve executable components.

use std::sync::Arc;

use async_trait::async_trait;
use coda_agent::tool::{Tool, ToolContext, ToolOutcome, ToolResult};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::rpc::{resolve_relative_source, RESTARTING};
use super::service::{
    MarketplaceAddParams, PluginError, PluginErrorKind, PluginInventoryResult, PluginOpResult,
    PluginService,
};

pub const INVENTORY_NAME: &str = "plugin_inventory";
pub const MANAGE_NAME: &str = "plugin_manage";

const INVENTORY_DESCRIPTION: &str = "List the plugins installed and the marketplaces registered \
on the engine host: each plugin's name, version, source, enabled, trust, pending executable \
components, loaded (by this engine), requiresNewEngine, unsupported features and errors; each \
marketplace's id, kind and offered plugins. Read-only. A plugin is active in this conversation \
only when `loaded` is true.";

const MANAGE_DESCRIPTION: &str = "Manage plugins and marketplaces on the engine host (the \
machine Coda runs on). Plugins and marketplaces from the Claude Code and Copilot CLI ecosystems \
(`.claude-plugin/marketplace.json`, `.github/plugin/marketplace.json`, `plugin.json`) are \
installed natively with this tool; never tell the user to use another CLI.

Map requests onto actions:
- `claude plugin marketplace add <src>`, `/plugin marketplace add <src>` or `copilot plugin \
marketplace add <src>` -> `marketplace_add` with `source` (a directory, git URL or GitHub \
owner/repo; optional `id`, `ref`).
- `claude plugin install <p>@<m>`, `/plugin install <p>@<m>` or `copilot plugin install \
<p>@<m>` -> `install` with source `<p>@<m>`. Catalog entries with relative, github, url \
or git-subdir sources all install (git ones are cloned at their pinned ref/sha); npm and other \
source types are reported as unsupported.
- A git URL (`url#ref`) or a local plugin directory -> `install` with that source. An existing \
local checkout is registered in place (no clone).
- `enable`, `disable`, `update`, `remove` take `name` (`update` without a name updates every git \
install); `marketplace_update` and `marketplace_remove` take `id`.

Know the difference:
1. Cloning a repository or reading its files (e.g. reading a SKILL.md) is NOT installing.
2. install/enable registers the plugin on the engine host.
3. Executable components (MCP/LSP servers, hooks) need the user's explicit approval, which this \
tool cannot give. When approval is pending, ask the user to approve with `/plugin approve \
<name>` (TUI), `plugins/approve` (API) or `coda plugin approve <name>` (terminal).
4. Changes load only in a new engine/session. Never claim a plugin is active until \
`plugin_inventory` shows `loaded: true` (or the user reloads with `/plugin reload` or starts a \
new session).

Call `plugin_inventory` to see what is installed and what marketplaces offer.";

const MANAGE_SCHEMA: &str = r#"{
  "type": "object",
  "properties": {
    "action": {
      "type": "string",
      "enum": ["marketplace_add", "marketplace_update", "marketplace_remove", "install", "enable", "disable", "update", "remove"]
    },
    "source": {
      "type": "string",
      "description": "install: a local plugin directory, a git URL (url#ref) or name@marketplace. marketplace_add: a directory, git URL or GitHub owner/repo."
    },
    "id": { "type": "string", "description": "Marketplace id (marketplace_add: optional; marketplace_update: optional, all when absent; marketplace_remove: required)." },
    "ref": { "type": "string", "description": "marketplace_add: git branch, tag or commit." },
    "name": { "type": "string", "description": "Plugin name (enable, disable, remove; update: optional, all when absent)." }
  },
  "required": ["action"],
  "additionalProperties": false
}"#;

/// Read-only `plugin_inventory`.
pub struct PluginInventoryTool {
    service: Arc<PluginService>,
}

impl PluginInventoryTool {
    pub fn new(service: Arc<PluginService>) -> Self {
        Self { service }
    }
}

#[async_trait]
impl Tool for PluginInventoryTool {
    fn name(&self) -> &str {
        INVENTORY_NAME
    }

    fn description(&self) -> &str {
        INVENTORY_DESCRIPTION
    }

    fn input_schema_json(&self) -> &str {
        r#"{"type": "object", "properties": {}, "additionalProperties": false}"#
    }

    fn is_read_only(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        _input: &Value,
        _ctx: &ToolContext,
        cancel: CancellationToken,
    ) -> ToolOutcome {
        match cancellable(blocking(&self.service, |s| s.inventory()), &cancel).await {
            Err(cancelled) => cancelled,
            Ok(Ok(inventory)) => ToolResult::ok(compact_inventory(&inventory).to_string()),
            Ok(Err(e)) => error_result(&e),
        }
    }
}

/// Whether the engine is draining for a planned restart.
pub type DrainCheck = Arc<dyn Fn() -> bool + Send + Sync>;

/// `plugin_manage`: every mutation, behind the normal permission gate.
pub struct PluginManageTool {
    service: Arc<PluginService>,
    draining: DrainCheck,
}

impl PluginManageTool {
    pub fn new(service: Arc<PluginService>) -> Self {
        Self {
            service,
            draining: Arc::new(|| false),
        }
    }

    /// Refuses every change while `draining` answers `true`.
    pub fn with_drain_check(mut self, draining: DrainCheck) -> Self {
        self.draining = draining;
        self
    }
}

#[async_trait]
impl Tool for PluginManageTool {
    fn name(&self) -> &str {
        MANAGE_NAME
    }

    fn description(&self) -> &str {
        MANAGE_DESCRIPTION
    }

    fn input_schema_json(&self) -> &str {
        MANAGE_SCHEMA
    }

    fn is_read_only(&self) -> bool {
        false
    }

    async fn execute(
        &self,
        input: &Value,
        ctx: &ToolContext,
        cancel: CancellationToken,
    ) -> ToolOutcome {
        let text = |key: &str| {
            input
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        let action = text("action").unwrap_or_default();
        let base = std::path::Path::new(&ctx.working_directory);
        let required = |key: &str| {
            text(key).ok_or_else(|| ToolResult::error(format!("`{action}` requires `{key}`.")))
        };
        let op: Box<dyn FnOnce(&PluginService) -> Result<PluginOpResult, PluginError> + Send> =
            match action.as_str() {
                "marketplace_add" => {
                    let source = match required("source") {
                        Ok(s) => resolve_relative_source(&s, base),
                        Err(e) => return e,
                    };
                    let params = MarketplaceAddParams {
                        source,
                        id: text("id"),
                        git_ref: text("ref"),
                        kind: None,
                    };
                    Box::new(move |s| s.marketplace_add(&params))
                }
                "marketplace_update" => {
                    let id = text("id");
                    Box::new(move |s| s.marketplace_update(id.as_deref()))
                }
                "marketplace_remove" => match required("id") {
                    Ok(id) => Box::new(move |s| s.marketplace_remove(&id)),
                    Err(e) => return e,
                },
                "install" => match required("source") {
                    Ok(source) => {
                        let source = resolve_relative_source(&source, base);
                        Box::new(move |s| s.install(&source))
                    }
                    Err(e) => return e,
                },
                "enable" | "disable" => {
                    let enabled = action == "enable";
                    match required("name") {
                        Ok(name) => Box::new(move |s| s.set_enabled(&name, enabled)),
                        Err(e) => return e,
                    }
                }
                "update" => {
                    let name = text("name");
                    Box::new(move |s| s.update(name.as_deref()))
                }
                "remove" => match required("name") {
                    Ok(name) => Box::new(move |s| s.remove(&name)),
                    Err(e) => return e,
                },
                other => return ToolResult::error(format!(
                    "Unknown action '{other}'. Use one of: marketplace_add, marketplace_update, \
                         marketplace_remove, install, enable, disable, update, remove. This tool \
                         cannot approve executable components; only the user can."
                )),
            };
        if (self.draining)() {
            return ToolResult::error(RESTARTING);
        }
        match cancellable(blocking(&self.service, op), &cancel).await {
            Err(cancelled) => cancelled,
            Ok(Ok(result)) => ToolResult::ok(render_result(&result)),
            Ok(Err(e)) => error_result(&e),
        }
    }
}

/// Runs `work` unless `cancel` fires first. A cancelled blocking operation
/// keeps running to completion on its own thread.
async fn cancellable<T>(
    work: impl std::future::Future<Output = T>,
    cancel: &CancellationToken,
) -> Result<T, ToolResult> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(ToolResult::error(
            "cancelled; the operation may still complete on the engine host",
        )),
        r = work => Ok(r),
    }
}

async fn blocking<T, F>(service: &Arc<PluginService>, f: F) -> Result<T, PluginError>
where
    T: Send + 'static,
    F: FnOnce(&PluginService) -> Result<T, PluginError> + Send + 'static,
{
    let service = Arc::clone(service);
    tokio::task::spawn_blocking(move || f(&service))
        .await
        .unwrap_or_else(|e| {
            Err(PluginError::new(
                PluginErrorKind::Io,
                format!("plugin operation failed: {e}"),
            ))
        })
}

fn error_result(e: &PluginError) -> ToolResult {
    let kind = serde_json::to_value(e.kind)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
    let mut text = format!("Plugin operation failed ({kind}): {}", e.message);
    if let Some(hint) = &e.hint {
        text.push_str(&format!("\nHint: {hint}"));
    }
    ToolResult::error(text)
}

fn compact_inventory(inv: &PluginInventoryResult) -> Value {
    let plugins: Vec<Value> = inv
        .plugins
        .iter()
        .map(|p| {
            json!({
                "name": p.name,
                "version": p.version,
                "source": p.source,
                "enabled": p.enabled,
                "trust": p.trust,
                "pending": p.pending_approval.iter().map(|c| c.label.clone()).collect::<Vec<_>>(),
                "loaded": p.loaded,
                "requiresNewEngine": p.requires_new_engine,
                "unsupported": p.unsupported,
                "errors": p.errors,
            })
        })
        .collect();
    let marketplaces: Vec<Value> = inv
        .marketplaces
        .iter()
        .map(|m| {
            json!({
                "id": m.id,
                "kind": m.kind,
                "available": m.available,
                "offered": m.plugins.iter().map(|e| json!({
                    "name": e.name,
                    "installed": e.installed,
                    "supported": e.supported,
                    "reason": e.reason,
                })).collect::<Vec<_>>(),
                "errors": m.errors,
            })
        })
        .collect();
    json!({
        "plugins": plugins,
        "marketplaces": marketplaces,
        "errors": inv.errors,
        "management": inv.management,
    })
}

/// A one-line summary, guidance for what only the user can do, then the
/// full result.
fn render_result(r: &PluginOpResult) -> String {
    let subject = r
        .plugin
        .as_ref()
        .map(|p| format!(" plugin '{}'", p.name))
        .or_else(|| {
            r.marketplace
                .as_ref()
                .map(|m| format!(" marketplace '{}'", m.id))
        })
        .unwrap_or_default();
    let mut out = format!("{}: {}{}", r.operation, r.status, subject);
    if r.reload.required {
        out.push_str(" (needs a new engine)");
    }
    out.push('\n');
    let pending: Vec<(&str, Vec<&str>)> = r
        .plugin
        .iter()
        .chain(r.plugins.iter())
        .filter(|p| !p.pending_approval.is_empty())
        .map(|p| {
            (
                p.name.as_str(),
                p.pending_approval
                    .iter()
                    .map(|c| c.label.as_str())
                    .collect(),
            )
        })
        .collect();
    let mut seen = Vec::new();
    for (name, labels) in pending {
        if seen.contains(&name) {
            continue;
        }
        seen.push(name);
        out.push_str(&format!(
            "Executable components of '{name}' need the user's approval ({}). You cannot approve \
             them; ask the user to approve with `/plugin approve {name}` (TUI), `plugins/approve` \
             (API) or `coda plugin approve {name}` (terminal). Until then they never run.\n",
            labels.join(", ")
        ));
    }
    if r.reload.required {
        out.push_str(
            "The change loads only in a new engine/session (`/plugin reload` in the TUI or a new \
             session). Do not claim it is active until `plugin_inventory` shows `loaded: true`.\n",
        );
    }
    out.push_str(&serde_json::to_string(r).unwrap_or_default());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::test_support::{plugin, write};
    use std::path::{Path, PathBuf};

    struct Env {
        _home: tempfile::TempDir,
        _ws: tempfile::TempDir,
        coda: PathBuf,
        service: Arc<PluginService>,
    }

    fn env() -> Env {
        let home = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let coda = home.path().join(".coda");
        let service = Arc::new(PluginService::new(coda.clone(), ws.path().to_path_buf()));
        Env {
            _home: home,
            _ws: ws,
            coda,
            service,
        }
    }

    fn exec_plugin(root: &Path) {
        plugin(root, "exec");
        write(
            &root.join(".mcp.json"),
            r#"{"mcpServers":{"srv":{"command":"x"}}}"#,
        );
    }

    async fn run(tool: &dyn Tool, input: Value) -> ToolResult {
        tool.execute(&input, &ToolContext::new("."), CancellationToken::new())
            .await
    }

    #[test]
    fn the_description_maps_other_ecosystems_onto_actions() {
        let e = env();
        let manage = PluginManageTool::new(Arc::clone(&e.service));
        let d = manage.description();
        for phrase in [
            "claude plugin marketplace add",
            "/plugin marketplace add",
            "copilot plugin marketplace add",
            "marketplace_add",
            "<p>@<m>",
            ".claude-plugin/marketplace.json",
            ".github/plugin/marketplace.json",
            "plugin.json",
            "NOT installing",
            "/plugin approve <name>",
            "plugins/approve",
            "coda plugin approve <name>",
            "loaded: true",
            "/plugin reload",
            "in place",
            "git-subdir",
        ] {
            assert!(d.contains(phrase), "missing `{phrase}`");
        }
        assert!(d.len() <= 2500, "{} chars", d.len());
        assert!(
            !manage.is_read_only(),
            "mutations go through the permission gate"
        );
        assert!(PluginInventoryTool::new(Arc::clone(&e.service)).is_read_only());
        let schema: Value = serde_json::from_str(manage.input_schema_json()).unwrap();
        assert_eq!(
            schema["properties"]["action"]["enum"]
                .as_array()
                .unwrap()
                .len(),
            8
        );
        let _: Value =
            serde_json::from_str(PluginInventoryTool::new(e.service).input_schema_json()).unwrap();
    }

    #[tokio::test]
    async fn installing_an_executable_plugin_never_approves_it() {
        let e = env();
        let src = tempfile::tempdir().unwrap();
        let root = src.path().join("exec");
        exec_plugin(&root);
        let manage = PluginManageTool::new(Arc::clone(&e.service));
        let out = run(
            &manage,
            json!({"action": "install", "source": root.to_string_lossy()}),
        )
        .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("approval"), "{}", out.content);
        assert!(
            out.content.contains("/plugin approve exec"),
            "{}",
            out.content
        );
        assert!(out.content.contains("approvalRequired"), "{}", out.content);
        assert!(!e.coda.join("plugin-trust.json").exists());

        let inventory = run(&PluginInventoryTool::new(e.service), json!({})).await;
        assert!(!inventory.is_error);
        let v: Value = serde_json::from_str(&inventory.content).unwrap();
        let p = &v["plugins"][0];
        assert_eq!(p["name"], "exec");
        assert_eq!(p["pending"], json!(["mcpServer:srv"]));
        assert_eq!(p["loaded"], false);
        assert_eq!(p["requiresNewEngine"], true);
    }

    #[tokio::test]
    async fn marketplace_actions_reach_the_service() {
        let e = env();
        let m = tempfile::tempdir().unwrap();
        plugin(&m.path().join("plugins/alpha"), "alpha");
        write(
            &m.path().join(".claude-plugin/marketplace.json"),
            r#"{"name":"m","plugins":[{"name":"alpha","source":"./plugins/alpha"}]}"#,
        );
        let manage = PluginManageTool::new(Arc::clone(&e.service));
        let out = run(
            &manage,
            json!({"action": "marketplace_add", "source": m.path().to_string_lossy(), "id": "m"}),
        )
        .await;
        assert!(!out.is_error, "{}", out.content);
        let out = run(&manage, json!({"action": "install", "source": "alpha@m"})).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("installed"), "{}", out.content);
        let inventory = run(&PluginInventoryTool::new(Arc::clone(&e.service)), json!({})).await;
        let v: Value = serde_json::from_str(&inventory.content).unwrap();
        assert_eq!(v["marketplaces"][0]["id"], "m");
        assert_eq!(v["marketplaces"][0]["offered"][0]["name"], "alpha");
        for (action, extra) in [
            ("disable", json!({"name": "alpha"})),
            ("enable", json!({"name": "alpha"})),
            ("update", json!({"name": "alpha"})),
            ("remove", json!({"name": "alpha"})),
            ("marketplace_update", json!({})),
            ("marketplace_remove", json!({"id": "m"})),
        ] {
            let mut input = extra;
            input["action"] = json!(action);
            let out = run(&manage, input).await;
            assert!(!out.is_error, "{action}: {}", out.content);
        }
    }

    #[tokio::test]
    async fn a_cancelled_call_returns_a_cancellation_error() {
        let e = env();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let ctx = ToolContext::new(".");
        for tool in [
            Box::new(PluginInventoryTool::new(Arc::clone(&e.service))) as Box<dyn Tool>,
            Box::new(PluginManageTool::new(Arc::clone(&e.service))),
        ] {
            let out = tool
                .execute(
                    &json!({"action": "marketplace_update"}),
                    &ctx,
                    cancel.clone(),
                )
                .await;
            assert!(
                out.is_error && out.content.contains("cancelled"),
                "{}",
                out.content
            );
        }
    }

    #[tokio::test]
    async fn a_draining_engine_refuses_changes() {
        let e = env();
        let src = tempfile::tempdir().unwrap();
        let root = src.path().join("exec");
        exec_plugin(&root);
        let manage =
            PluginManageTool::new(Arc::clone(&e.service)).with_drain_check(Arc::new(|| true));
        let out = run(
            &manage,
            json!({"action": "install", "source": root.to_string_lossy()}),
        )
        .await;
        assert!(
            out.is_error && out.content.contains("restarting"),
            "{}",
            out.content
        );
        assert!(!e.coda.join("settings.json").exists(), "nothing changed");
    }

    #[tokio::test]
    async fn relative_sources_resolve_against_the_working_directory() {
        let e = env();
        let cwd = tempfile::tempdir().unwrap();
        plugin(&cwd.path().join("local"), "local");
        let manage = PluginManageTool::new(Arc::clone(&e.service));
        let out = manage
            .execute(
                &json!({"action": "install", "source": "./local"}),
                &ToolContext::new(cwd.path().to_string_lossy()),
                CancellationToken::new(),
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("plugin 'local'"), "{}", out.content);
    }

    #[tokio::test]
    async fn bad_input_and_service_errors_are_tool_errors() {
        let e = env();
        let manage = PluginManageTool::new(Arc::clone(&e.service));
        let out = run(&manage, json!({"action": "approve", "name": "x"})).await;
        assert!(
            out.is_error && out.content.contains("approve"),
            "{}",
            out.content
        );
        let out = run(&manage, json!({"action": "install"})).await;
        assert!(
            out.is_error && out.content.contains("source"),
            "{}",
            out.content
        );
        let out = run(&manage, json!({"action": "enable", "name": "ghost"})).await;
        assert!(out.is_error, "{}", out.content);
        assert!(out.content.contains("unknownPlugin"), "{}", out.content);

        write(
            &e.coda.join("settings.json"),
            r#"{"plugins":{"management":"disabled"}}"#,
        );
        let out = run(&manage, json!({"action": "install", "source": "a@m"})).await;
        assert!(
            out.is_error && out.content.contains("notAuthorized"),
            "{}",
            out.content
        );
    }
}
