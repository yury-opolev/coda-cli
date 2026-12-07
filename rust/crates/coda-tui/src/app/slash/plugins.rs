//! Component commands: skills, plugins, marketplaces, setup, init, memory.
//!
//! Everything that installs, lists or configures something outside the
//! conversation.

use std::time::Duration;

use coda_proto::messages::{self, method};
use coda_proto::plugins::{
    MarketplaceListResult, PluginInventoryResult, PluginOpResult, PluginStatus,
};
use serde_json::{json, Value};

use super::super::serve::ReadFailure;
use super::super::App;
use super::plugins_view::{self, MarketplaceCommand, PluginCommand};
use crate::api::boot::BootError;
use crate::commands;
use crate::config;
use crate::transcript::NoticeLevel;

/// Bound on one plugin-management request. Generous: an install or update
/// may clone a repository, and git itself gives up after its own timeout.
const PLUGIN_CHANGE_TIMEOUT: Duration = Duration::from_secs(600);

impl App {
    /// `/init` — ask the agent to generate a CLAUDE.md for this project.
    pub(super) async fn cmd_init(&mut self) {
        let claude_md = self.paths.project_root.join("CLAUDE.md");
        if claude_md.exists() {
            self.notice(
                "CLAUDE.md already exists; not overwriting. Use /memory to view it.",
                NoticeLevel::Warning,
            );
            return;
        }
        let prompt = concat!(
            "Analyze this codebase and write a concise CLAUDE.md that captures: ",
            "the project purpose, key architecture decisions, important conventions, ",
            "build/test commands, and any gotchas worth knowing. ",
            "Write ONLY the raw Markdown content to CLAUDE.md using the write_file tool — ",
            "no additional commentary, no code fences around the file content."
        );
        self.notice("Sending analysis request to agent…", NoticeLevel::Info);
        self.submit_programmatic(prompt.to_string()).await;
    }

    /// `/memory` — display CLAUDE.md if it exists.
    pub(super) fn cmd_memory(&mut self) {
        let claude_md = self.paths.project_root.join("CLAUDE.md");
        self.output(format!("CLAUDE.md path: {}", claude_md.display()));
        match std::fs::read_to_string(&claude_md) {
            Ok(contents) => self.output(contents),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => self.notice(
                "CLAUDE.md not found. Run /init to generate one for this project.",
                NoticeLevel::Warning,
            ),
            Err(e) => self.notice(format!("Could not read CLAUDE.md: {e}"), NoticeLevel::Error),
        }
    }

    /// `/marketplace [list | add <source> … | update [<id>] | remove <id>]`.
    ///
    /// Every change is made by the engine host's plugin service over RPC, so
    /// it works the same against a local engine and an API-only one, and
    /// nothing is written on this machine.
    pub(super) async fn cmd_marketplace(&mut self, invocation: &commands::Invocation) {
        let command = match plugins_view::parse_marketplace(&invocation.args) {
            Ok(command) => command,
            Err(usage) => return self.notice(usage, NoticeLevel::Warning),
        };
        match command {
            MarketplaceCommand::List => {
                if let Ok(result) = self
                    .plugin_rpc::<MarketplaceListResult>(
                        "/marketplace list",
                        method::MARKETPLACES_LIST,
                        json!({}),
                    )
                    .await
                {
                    self.output(plugins_view::marketplace_list(&result.marketplaces));
                }
            }
            MarketplaceCommand::Add(params) => {
                let params = serde_json::to_value(&params).unwrap_or_else(|_| json!({}));
                self.plugin_send("/marketplace add", method::MARKETPLACES_ADD, params)
                    .await;
            }
            MarketplaceCommand::Update(id) => {
                let params = match id {
                    Some(id) => json!({ "id": id }),
                    None => json!({}),
                };
                self.plugin_send("/marketplace update", method::MARKETPLACES_UPDATE, params)
                    .await;
            }
            MarketplaceCommand::Remove(id) => {
                self.plugin_send(
                    "/marketplace remove",
                    method::MARKETPLACES_REMOVE,
                    json!({ "id": id }),
                )
                .await;
            }
            MarketplaceCommand::NotYet(sub) => self.notice(
                format!("/marketplace {sub} is not available yet; use /marketplace list."),
                NoticeLevel::Info,
            ),
        }
    }

    /// `/plugin [list | info | install | enable | disable | update | remove |
    /// approve | deny | reload]`.
    ///
    /// Like `/marketplace`, every change is the engine host's. Installs and
    /// updates never ask the engine to prompt (`approval: "none"`): the
    /// request is awaited inline, so a question the engine raised meanwhile
    /// could not be answered. Pending components are reported instead and
    /// approved explicitly with `/plugin approve <name> --yes`.
    pub(super) async fn cmd_plugin(&mut self, invocation: &commands::Invocation) {
        let command = match plugins_view::parse_plugin(&invocation.args) {
            Ok(command) => command,
            Err(usage) => return self.notice(usage, NoticeLevel::Warning),
        };
        match command {
            PluginCommand::List => self.plugin_list().await,
            PluginCommand::Info(name) => {
                if let Some(plugin) = self.installed_plugin("/plugin info", &name).await {
                    self.output(plugins_view::plugin_info(&plugin));
                }
            }
            PluginCommand::Install(source) => {
                self.plugin_send(
                    "/plugin install",
                    method::PLUGINS_INSTALL,
                    json!({ "source": source, "approval": "none" }),
                )
                .await;
            }
            PluginCommand::Enable(name) => {
                self.plugin_send("/plugin enable", method::PLUGINS_ENABLE, json!({ "name": name }))
                    .await;
            }
            PluginCommand::Disable(name) => {
                self.plugin_send(
                    "/plugin disable",
                    method::PLUGINS_DISABLE,
                    json!({ "name": name }),
                )
                .await;
            }
            PluginCommand::Update(name) => {
                let mut params = json!({ "approval": "none" });
                if let Some(name) = name {
                    params["name"] = json!(name);
                }
                self.plugin_send("/plugin update", method::PLUGINS_UPDATE, params).await;
            }
            PluginCommand::Remove(name) => {
                self.plugin_send("/plugin remove", method::PLUGINS_REMOVE, json!({ "name": name }))
                    .await;
            }
            PluginCommand::Approve { name, yes } => self.plugin_approve(&name, yes).await,
            PluginCommand::Deny(name) => {
                self.plugin_send(
                    "/plugin deny",
                    method::PLUGINS_APPROVE,
                    json!({ "name": name, "decision": "deny" }),
                )
                .await;
            }
            PluginCommand::Reload => self.plugin_reload().await,
        }
    }

    /// One plugin-management request, bounded generously (a clone can take a
    /// while). A refusal is reported as an error with the engine's message,
    /// kind and hint; the error `data` is returned so a caller can react to a
    /// particular kind.
    async fn plugin_rpc<T: serde::de::DeserializeOwned>(
        &mut self,
        what: &str,
        rpc_method: &str,
        params: Value,
    ) -> Result<T, Option<Value>> {
        if !self.require_engine(what) {
            return Err(None);
        }
        let timeout = self.metadata_timeout.max(PLUGIN_CHANGE_TIMEOUT);
        match super::super::serve::bounded(timeout, self.fetch::<T>(rpc_method, Some(params))).await
        {
            Ok(value) => Ok(value),
            Err(failure) => {
                let data = match &failure {
                    ReadFailure::Refused(error) => error.data.clone(),
                    _ => None,
                };
                self.notice(
                    plugins_view::error_text(what, &failure.to_string(), data.as_ref()),
                    NoticeLevel::Error,
                );
                Err(data)
            }
        }
    }

    /// A mutation: sent, then its result rendered.
    pub(in crate::app) async fn plugin_change(
        &mut self,
        what: &str,
        rpc_method: &str,
        params: Value,
    ) -> Result<PluginOpResult, Option<Value>> {
        let result = self.plugin_rpc::<PluginOpResult>(what, rpc_method, params).await?;
        self.output(plugins_view::op_result(&result));
        Ok(result)
    }

    /// A mutation whose outcome the caller does not need: reported either way.
    async fn plugin_send(&mut self, what: &str, rpc_method: &str, params: Value) {
        let _ = self.plugin_change(what, rpc_method, params).await;
    }

    /// `/plugin list`: the engine host's inventory, marked against what this
    /// engine loaded (`plugins/list`).
    async fn plugin_list(&mut self) {
        let loaded = if self.engine_connected() {
            self.ask::<messages::PluginsListResult>(method::PLUGINS_LIST, Some(json!({})))
                .await
                .ok()
        } else {
            None
        };
        match self
            .plugin_rpc::<PluginInventoryResult>("/plugin list", method::PLUGINS_INVENTORY, json!({}))
            .await
        {
            Ok(inventory) => self.output(plugins_view::plugin_list(&inventory, loaded.as_ref())),
            // An engine without the inventory still says what it loaded.
            Err(_) => {
                if let Some(loaded) = loaded {
                    self.output(loaded_list(&loaded));
                }
            }
        }
    }

    /// The installed plugin called `name`, from the engine host's inventory.
    pub(in crate::app) async fn installed_plugin(&mut self, what: &str, name: &str) -> Option<PluginStatus> {
        let inventory = self
            .plugin_rpc::<PluginInventoryResult>(what, method::PLUGINS_INVENTORY, json!({}))
            .await
            .ok()?;
        let found = inventory
            .plugins
            .into_iter()
            .find(|p| p.name.eq_ignore_ascii_case(name));
        if found.is_none() {
            self.notice(
                format!("No plugin named '{name}' is installed on the engine host. See /plugin list."),
                NoticeLevel::Warning,
            );
        }
        found
    }

    /// `/plugin approve <name> [--yes]`.
    ///
    /// Without `--yes` this only shows what is pending. With it, the pending
    /// components are read afresh, shown, and exactly their keys are sent: a
    /// definition that changed in between is refused by the engine
    /// (`approvalChanged`) rather than approved unseen.
    async fn plugin_approve(&mut self, name: &str, yes: bool) {
        let Some(plugin) = self.installed_plugin("/plugin approve", name).await else {
            return;
        };
        if !yes || plugin.pending_approval.is_empty() {
            return self.output(plugins_view::approval_review(&plugin));
        }
        self.output(plugins_view::approving(&plugin));
        let keys: Vec<String> = plugin.pending_approval.iter().map(|c| c.key.clone()).collect();
        let outcome = self
            .plugin_change(
                "/plugin approve",
                method::PLUGINS_APPROVE,
                json!({ "name": plugin.name, "decision": "approve", "keys": keys }),
            )
            .await;
        let changed = matches!(
            &outcome,
            Err(Some(data)) if data.get("kind").and_then(Value::as_str) == Some("approvalChanged")
        );
        if changed {
            self.notice(
                format!(
                    "Nothing was approved: the pending components of {} changed after they were \
                     read. Review them again with /plugin approve {}.",
                    plugin.name, plugin.name
                ),
                NoticeLevel::Warning,
            );
        }
    }

    /// `/plugin reload`: an explicit restart of the engine on this same saved
    /// conversation, so plugin changes load. Never automatic.
    async fn plugin_reload(&mut self) {
        if self.state.is_busy() || self.turn.is_some() {
            return self.notice(
                "A turn is running. Wait for it to finish (or /interrupt it) before /plugin reload.",
                NoticeLevel::Warning,
            );
        }
        let Some(session_id) = self.state.session_id.clone() else {
            return self.notice(
                "There is no session to reload: /plugin reload restarts the engine on the current \
                 conversation.",
                NoticeLevel::Warning,
            );
        };
        self.notice(
            "Restarting the engine to load plugin changes; this conversation is kept.",
            NoticeLevel::Info,
        );
        match self.restart_on_session(session_id, "Reloading plugins").await {
            Ok(true) => {
                match self
                    .ask::<messages::PluginsListResult>(method::PLUGINS_LIST, Some(json!({})))
                    .await
                {
                    Ok(loaded) => self.output(plugins_view::loaded_plugins(&loaded)),
                    Err(error) => self.notice(
                        format!("The engine restarted, but its plugins could not be read: {error}"),
                        NoticeLevel::Warning,
                    ),
                }
            }
            Ok(false) => {}
            Err(BootError::NotFound(_) | BootError::NoSessions) => self.notice(
                "This conversation has not been saved yet (it has no messages), so there is no \
                 session to restart the engine on. Nothing was changed; send a message first, \
                 then /plugin reload.",
                NoticeLevel::Error,
            ),
            Err(error) => self.notice(
                format!(
                    "Could not restart the engine: {error}. Nothing was changed; the current \
                     engine keeps running."
                ),
                NoticeLevel::Error,
            ),
        }
    }


    /// `/skill [<name> [args...]]` — list skills or run one by name.
    pub(super) async fn cmd_skill(&mut self, invocation: &commands::Invocation) {
        let words = invocation.words();

        if words.is_empty() {
            // No arguments: list available skills via the engine.
            match self
                .fetch::<messages::SkillsListResult>(
                    method::SKILLS_LIST,
                    Some(serde_json::json!({})),
                )
                .await
            {
                    Ok(result) => {
                        let text = if result.skills.is_empty() {
                            "No skills available.".to_string()
                        } else {
                            let mut out = String::from("Skills\n");
                            for s in &result.skills {
                                let mark = if s.enabled { "*" } else { " " };
                                out.push_str(&format!(
                                    "  {mark} {}  {}\n",
                                    s.name,
                                    s.description.as_deref().unwrap_or("")
                                ));
                            }
                            out.trim_end().to_string()
                        };
                        self.output(text);
                    }
                    Err(e) => self.notice(format!("Could not list skills: {e}"), NoticeLevel::Error),
                }
                return;
            }

        let name = words[0];
        let args: Vec<&str> = words[1..].to_vec();

        // Look up the SKILL.md in project-local and user-scoped dirs.
        let body = find_local_skill_body(&self.paths, name, &args);
        match body {
            Some(text) => {
                self.notice(format!("Running skill '{name}'…"), NoticeLevel::Info);
                self.submit_programmatic(text).await;
            }
            None => {
                // Plugin skills (`plugin:skill`) and skills on a remote engine
                // are not on this machine's disk: the engine's `skill` tool
                // resolves them, and reports what exists when it cannot.
                self.notice(format!("Running skill '{name}' via the engine…"), NoticeLevel::Info);
                self.submit_programmatic(skill_tool_prompt(name, &args)).await;
            }
        }
    }
}

/// The plugins this engine loaded (`plugins/list`), for an engine that has no
/// `plugins/inventory`.
fn loaded_list(result: &messages::PluginsListResult) -> String {
    if result.plugins.is_empty() {
        return "No plugins loaded in this engine.".to_string();
    }
    let mut out = String::from("Plugins loaded in this engine\n");
    for p in &result.plugins {
        out.push_str(&plugin_line(p));
    }
    for e in &result.errors {
        out.push_str(&format!("  ! {e}\n"));
    }
    out.trim_end().to_string()
}

/// One loaded plugin: name, version, source, state and problems.
fn plugin_line(p: &messages::WirePlugin) -> String {
    let c = &p.components;
    let mut line = format!(
        "  {} {}  [{}]  {}  skills:{} agents:{} mcp:{} hooks:{}",
        p.name,
        p.version.as_deref().unwrap_or(""),
        p.source.as_deref().unwrap_or("?"),
        if p.enabled { "enabled" } else { "disabled" },
        c.skills.len() + c.commands.len(),
        c.agents.len(),
        c.mcp_servers.len(),
        c.hooks.len(),
    );
    if !p.pending_approval.is_empty() {
        line.push_str(&format!("  needs approval: {} (/plugin approve {})", p.pending_approval.join(", "), p.name));
    }
    line.push('\n');
    for e in &p.errors {
        line.push_str(&format!("    ! {e}\n"));
    }
    line
}

/// Reads a skill body from local SKILL.md files, binding positional args.
///
/// Searches project-scoped then user-scoped skill directories. Returns the
/// bound body, or `None` when no matching skill is found.
fn find_local_skill_body(paths: &config::Paths, name: &str, args: &[&str]) -> Option<String> {
    for dir in [paths.skills_project(), paths.skills_user()] {
        let skill_md = dir.join(name).join("SKILL.md");
        if let Ok(body) = std::fs::read_to_string(&skill_md) {
            return Some(bind_skill_args(&body, args));
        }
    }
    None
}

/// The prompt that asks the model to run a skill through the `skill` tool.
fn skill_tool_prompt(name: &str, args: &[&str]) -> String {
    if args.is_empty() {
        format!("Use the `skill` tool to load the skill `{name}`, then follow its instructions.")
    } else {
        format!(
            "Use the `skill` tool to load the skill `{name}` with arguments `{}`, then follow its instructions.",
            args.join(" ")
        )
    }
}

/// Substitutes skill argument placeholders in a single pass, preventing
/// re-expansion of substituted values.
///
/// Rules (matching C# `SkillArgumentBinder`):
/// - `$$`         → literal `$`
/// - `$ARGUMENTS` → all positional args joined by a single space (case-sensitive)
/// - `$N` (N ≥ 1) → the N-th positional arg, or empty if out of range
/// - `$identifier` → empty (named args from frontmatter; treated as unknown
///                   here because the Rust TUI does not parse frontmatter)
/// - bare `$`     → kept as-is
pub fn bind_skill_args(body: &str, args: &[&str]) -> String {
    let mut out = String::with_capacity(body.len());
    let mut chars = body.char_indices().peekable();

    while let Some((_, c)) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }

        match chars.peek() {
            Some((_, '$')) => {
                // $$ → literal $
                chars.next();
                out.push('$');
            }
            Some((_, d)) if d.is_ascii_digit() => {
                let d = *d;
                let mut num_str = String::new();
                num_str.push(d);
                chars.next();
                while let Some(&(_, nd)) = chars.peek() {
                    if nd.is_ascii_digit() {
                        num_str.push(nd);
                        chars.next();
                    } else {
                        break;
                    }
                }
                let n: usize = num_str.parse().unwrap_or(0);
                if n >= 1 && n <= args.len() {
                    out.push_str(args[n - 1]);
                }
                // $0 or out-of-range → push nothing (renders as empty)
            }
            Some((_, d)) if d.is_alphabetic() || *d == '_' => {
                let mut name = String::new();
                while let Some(&(_, nc)) = chars.peek() {
                    if nc.is_alphanumeric() || nc == '_' {
                        name.push(nc);
                        chars.next();
                    } else {
                        break;
                    }
                }
                if name == "ARGUMENTS" {
                    out.push_str(&args.join(" "));
                }
                // Any other named identifier → empty (unknown; no frontmatter)
            }
            _ => {
                // Bare `$` not followed by a recognisable pattern → keep.
                out.push('$');
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bind_skill_args_substitutes_positional_placeholders() {
        let body = "Translate to $1: $ARGUMENTS";
        let result = bind_skill_args(body, &["French", "Hello world"]);
        assert_eq!(result, "Translate to French: French Hello world");
    }

    #[test]
    fn bind_skill_args_handles_missing_args_gracefully() {
        // Out-of-range positionals render as empty (not left as literal `$3`).
        let result = bind_skill_args("Do $1 and $3", &["first"]);
        assert_eq!(result, "Do first and ");
    }

    #[test]
    fn bind_skill_args_double_dollar_produces_a_literal_dollar() {
        assert_eq!(bind_skill_args("Cost: $$10", &[]), "Cost: $10");
    }

    #[test]
    fn bind_skill_args_double_dollar_is_not_re_expanded() {
        // $$ → $, then $1 on the next pass must NOT be expanded.
        assert_eq!(bind_skill_args("$$1", &["ignored"]), "$1");
    }

    #[test]
    fn bind_skill_args_substituted_value_is_not_re_expanded() {
        // The value "$ARGUMENTS" inserted for $1 must not trigger a second pass.
        assert_eq!(bind_skill_args("$1", &["$ARGUMENTS"]), "$ARGUMENTS");
    }

    #[test]
    fn bind_skill_args_positional_zero_renders_empty() {
        assert_eq!(bind_skill_args("$0", &["a"]), "");
    }

    #[test]
    fn bind_skill_args_unknown_identifier_renders_empty() {
        // $nonexistent is not $ARGUMENTS and not positional → empty.
        assert_eq!(bind_skill_args("$nonexistent", &["val"]), "");
    }

    #[test]
    fn bind_skill_args_arguments_is_case_sensitive() {
        // $arguments (lowercase) is NOT the special $ARGUMENTS token → empty.
        assert_eq!(bind_skill_args("$arguments", &["val"]), "");
    }

    #[test]
    fn unknown_local_skills_are_delegated_to_the_skill_tool() {
        assert_eq!(
            skill_tool_prompt("deep-review:review", &[]),
            "Use the `skill` tool to load the skill `deep-review:review`, then follow its instructions."
        );
        assert!(skill_tool_prompt("x", &["a", "b"]).contains("with arguments `a b`"));
    }
}
