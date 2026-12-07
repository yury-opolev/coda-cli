//! `coda plugin …` — a thin adapter over [`PluginService`]: it parses
//! arguments, asks for approval interactively, and formats results. Every
//! change is made by the service. Changes apply to the next engine instance.

use std::io::{IsTerminal, Write};
use std::path::PathBuf;

use clap::{Args, Subcommand};
#[cfg(test)]
use serde_json::{json, Value};

#[cfg(test)]
use super::install;
use super::service::{
    MarketplaceAddParams, MarketplaceSourceKind, PluginError, PluginErrorKind, PluginOpResult,
    PluginService, PluginStatus,
};

#[derive(Debug, Args)]
pub struct PluginArgs {
    #[command(subcommand)]
    pub command: PluginCommand,
}

#[derive(Debug, Subcommand)]
pub enum PluginCommand {
    /// List discovered plugins, their components and trust state.
    List {
        /// Print the plugin inventory as JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Install from a local directory (loaded in place), a git URL
    /// (`url[#ref]`, cloned into ~/.coda/plugins/<name>) or `name@marketplace`.
    Install {
        source: String,
        /// Approve executable components (hooks, MCP and LSP servers) without asking.
        #[arg(long)]
        yes: bool,
    },
    /// Enable a plugin (settings `plugins.enabled.<name> = true`).
    Enable { name: String },
    /// Disable a plugin without removing it.
    Disable { name: String },
    /// Update git-installed plugins and git marketplaces (all when no name).
    Update {
        name: Option<String>,
        #[arg(long)]
        yes: bool,
    },
    /// Remove a plugin: deletes a git install, or drops a path reference.
    Remove { name: String },
    /// Approve a plugin's executable components.
    Approve {
        name: String,
        #[arg(long)]
        yes: bool,
    },
    /// Manage plugin marketplaces.
    Marketplace {
        #[command(subcommand)]
        command: MarketplaceCommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum MarketplaceCommand {
    /// Register a marketplace: a local directory or a git repository.
    Add {
        id: String,
        /// A local directory, read in place.
        #[arg(long, conflicts_with = "git", required_unless_present = "git")]
        path: Option<PathBuf>,
        /// A git URL, a GitHub `owner/repo` or a local repository path; cloned.
        #[arg(long)]
        git: Option<String>,
        /// Branch or tag to track (git marketplaces).
        #[arg(long = "ref", requires = "git")]
        git_ref: Option<String>,
    },
    /// List registered marketplaces.
    List,
    /// Unregister a marketplace (a clone Coda made is deleted; directories are left alone).
    Remove { id: String },
    /// Pull git marketplaces (all when no id).
    Update { id: Option<String> },
}

/// Where the CLI reads and writes, injected for tests.
pub struct CliEnv<'a> {
    pub coda_dir: PathBuf,
    pub workspace: PathBuf,
    pub out: &'a mut dyn Write,
    /// Asks a yes/no question; `false` when nobody can answer.
    pub confirm: &'a mut dyn FnMut(&str) -> bool,
}

/// Entry point used by `coda plugin`. Returns the process exit code.
pub fn run(args: PluginArgs) -> i32 {
    let mut stdout = std::io::stdout();
    let mut confirm = |question: &str| -> bool {
        if !std::io::stdin().is_terminal() {
            return false;
        }
        print!("{question} [y/N] ");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).is_ok()
            && matches!(line.trim(), "y" | "Y" | "yes" | "YES")
    };
    let mut env = CliEnv {
        coda_dir: coda_auth::coda_dir(),
        workspace: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        out: &mut stdout,
        confirm: &mut confirm,
    };
    match execute(&mut env, args.command) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("coda plugin: {e}");
            if let Some(hint) = &e.hint {
                eprintln!("  hint: {hint}");
            }
            1
        }
    }
}

pub fn execute(env: &mut CliEnv, command: PluginCommand) -> Result<(), PluginError> {
    let svc = PluginService::new(env.coda_dir.clone(), env.workspace.clone());
    match command {
        PluginCommand::List { json } => list(env, &svc, json),
        PluginCommand::Install { source, yes } => {
            let r = svc.install(&source)?;
            report_migrations(env, &r);
            let plugin = r.plugin.as_ref().expect("install reports the plugin");
            writeln!(
                env.out,
                "Installed plugin '{}' from {} ({}).",
                plugin.name, plugin.source, plugin.root
            )
            .ok();
            for w in &r.warnings {
                writeln!(env.out, "  warning: {w}").ok();
            }
            approve(env, &svc, plugin, yes)
        }
        PluginCommand::Enable { name } => set_enabled(env, &svc, &name, true),
        PluginCommand::Disable { name } => set_enabled(env, &svc, &name, false),
        PluginCommand::Update { name, yes } => update(env, &svc, name.as_deref(), yes),
        PluginCommand::Remove { name } => remove(env, &svc, &name),
        PluginCommand::Approve { name, yes } => {
            let status = svc.status(&name)?;
            approve(env, &svc, &status, yes)
        }
        PluginCommand::Marketplace { command } => marketplace(env, &svc, command),
    }
}

fn report_migrations(env: &mut CliEnv, r: &PluginOpResult) {
    for note in &r.migrated {
        writeln!(env.out, "Migrated legacy settings: {note}").ok();
    }
}

// ── commands ─────────────────────────────────────────────────────────────────

fn list(env: &mut CliEnv, svc: &PluginService, as_json: bool) -> Result<(), PluginError> {
    let inventory = svc.inventory()?;
    if as_json {
        writeln!(
            env.out,
            "{}",
            serde_json::to_string_pretty(&inventory).unwrap_or_default()
        )
        .ok();
        return Ok(());
    }
    if inventory.plugins.is_empty() {
        writeln!(env.out, "No plugins found.").ok();
    }
    for p in &inventory.plugins {
        let c = &p.components;
        writeln!(
            env.out,
            "{} {}  [{}]  {}  trust: {}\n    {}\n    skills: {}  commands: {}  agents: {}  mcpServers: {}  hooks: {}  lspServers: {}",
            p.name,
            p.version.as_deref().unwrap_or(""),
            p.source,
            if p.enabled { "enabled" } else { "disabled" },
            p.trust,
            p.root,
            c.skills.len(),
            c.commands.len(),
            c.agents.len(),
            c.mcp_servers.len(),
            c.hooks.len(),
            c.lsp_servers.len(),
        )
        .ok();
        for pending in &p.pending_approval {
            writeln!(env.out, "    needs approval: {}", pending.label).ok();
        }
        if !p.unsupported.is_empty() {
            writeln!(env.out, "    unsupported: {}", p.unsupported.join(", ")).ok();
        }
        for e in &p.errors {
            writeln!(env.out, "    error: {e}").ok();
        }
    }
    for e in &inventory.errors {
        writeln!(env.out, "error: {e}").ok();
    }
    for note in &inventory.migrations_pending {
        writeln!(env.out, "pending migration: {note}").ok();
    }
    Ok(())
}

fn set_enabled(
    env: &mut CliEnv,
    svc: &PluginService,
    name: &str,
    enabled: bool,
) -> Result<(), PluginError> {
    let r = svc.set_enabled(name, enabled)?;
    report_migrations(env, &r);
    writeln!(
        env.out,
        "{} plugin '{}'. Start a new session to apply.",
        if enabled { "Enabled" } else { "Disabled" },
        r.plugin.as_ref().map_or(name, |p| p.name.as_str()),
    )
    .ok();
    Ok(())
}

/// Shows pending executable components, asks, and approves exactly the
/// components shown.
fn approve(
    env: &mut CliEnv,
    svc: &PluginService,
    plugin: &PluginStatus,
    yes: bool,
) -> Result<(), PluginError> {
    if plugin.pending_approval.is_empty() {
        if plugin.trust == "approved" {
            writeln!(
                env.out,
                "All executable components of '{}' are approved.",
                plugin.name
            )
            .ok();
        }
        return Ok(());
    }
    writeln!(
        env.out,
        "Plugin '{}' ({}) wants to run:",
        plugin.name, plugin.source
    )
    .ok();
    for c in &plugin.pending_approval {
        writeln!(env.out, "  {}: {}", c.label, c.definition).ok();
    }
    let granted = yes || (env.confirm)("Approve these components?");
    if !granted {
        writeln!(
            env.out,
            "Not approved: they will not run. Approve later with `coda plugin approve {}`.",
            plugin.name
        )
        .ok();
        return Ok(());
    }
    let keys: Vec<String> = plugin
        .pending_approval
        .iter()
        .map(|c| c.key.clone())
        .collect();
    let r = svc.approve(&plugin.name, &keys)?;
    let approved = r.approval.map_or(0, |a| a.approved.len());
    writeln!(
        env.out,
        "Approved {approved} component(s). Start a new session to apply."
    )
    .ok();
    Ok(())
}

fn approve_all(
    env: &mut CliEnv,
    svc: &PluginService,
    r: &PluginOpResult,
    yes: bool,
) -> Result<(), PluginError> {
    for plugin in &r.plugins {
        approve(env, svc, plugin, yes)?;
    }
    Ok(())
}

fn short(commit: Option<&str>) -> &str {
    let c = commit.unwrap_or("");
    c.get(..12).unwrap_or(c)
}

/// Updates the given marketplaces; returns how many were fetched. With
/// `keep_going`, a failing marketplace is reported and the rest continue.
fn update_marketplaces(
    env: &mut CliEnv,
    svc: &PluginService,
    ids: &[String],
    yes: bool,
    keep_going: bool,
) -> Result<usize, PluginError> {
    let mut updated = 0;
    for id in ids {
        let r = match svc.marketplace_update(Some(id)) {
            Ok(r) => r,
            Err(e) if keep_going => {
                writeln!(env.out, "warning: marketplace '{id}' was not updated: {e}").ok();
                continue;
            }
            Err(e) => return Err(e),
        };
        report_migrations(env, &r);
        for w in &r.warnings {
            writeln!(env.out, "{w}.").ok();
        }
        if r.status != "unchanged" {
            let commit = r.marketplace.as_ref().and_then(|m| m.commit.as_deref());
            writeln!(env.out, "Updated marketplace '{id}' ({}).", short(commit)).ok();
            updated += 1;
        }
        approve_all(env, svc, &r, yes)?;
    }
    Ok(updated)
}

fn update(
    env: &mut CliEnv,
    svc: &PluginService,
    name: Option<&str>,
    yes: bool,
) -> Result<(), PluginError> {
    let markets = svc.marketplace_list()?;
    let mut updated = 0;
    // `svc.update` refreshes the marketplaces it needs itself (all git
    // marketplaces when updating everything); only an explicitly named
    // marketplace is updated here.
    let plugin_named = match name {
        Some(n) => {
            let ids: Vec<String> = markets
                .iter()
                .filter(|m| m.id == n)
                .map(|m| m.id.clone())
                .collect();
            updated += update_marketplaces(env, svc, &ids, yes, false)?;
            match svc.status(n) {
                Ok(_) => true,
                Err(e) if e.kind == PluginErrorKind::UnknownPlugin && !ids.is_empty() => false,
                Err(e) => return Err(e),
            }
        }
        None => true,
    };
    if plugin_named {
        let r = svc.update(name)?;
        report_migrations(env, &r);
        for w in &r.warnings {
            writeln!(env.out, "{w}.").ok();
            if w.starts_with("updated marketplace ") {
                updated += 1;
            }
        }
        if r.status != "unchanged" {
            for p in &r.plugins {
                let commit = p.origin.as_ref().and_then(|o| o.commit.as_deref());
                writeln!(env.out, "Updated '{}' to {}.", p.name, short(commit)).ok();
                updated += 1;
            }
        } else if let Some(n) = name {
            writeln!(env.out, "'{n}' is up to date.").ok();
        }
        approve_all(env, svc, &r, yes)?;
    }
    if updated == 0 && name.is_none() {
        writeln!(
            env.out,
            "Nothing to update (no git installs or git marketplaces)."
        )
        .ok();
    }
    Ok(())
}

fn remove(env: &mut CliEnv, svc: &PluginService, name: &str) -> Result<(), PluginError> {
    let r = svc.remove(name)?;
    report_migrations(env, &r);
    let plugin = r.plugin.as_ref().expect("remove reports the plugin");
    let message = match (plugin.source.as_str(), r.status.as_str()) {
        ("path", "removed") => format!(
            "Removed the path reference to '{}'; its files were not touched.",
            plugin.name
        ),
        ("path", _) => format!(
            "'{}' comes from a referenced directory; it is now disabled.",
            plugin.name
        ),
        (source, _) if source.starts_with("marketplace:") => format!(
            "Disabled plugin '{}' ({source}); the marketplace is untouched.",
            plugin.name
        ),
        _ => format!("Removed '{}' ({}).", plugin.name, plugin.root),
    };
    writeln!(env.out, "{message} Start a new session to apply.").ok();
    Ok(())
}

fn marketplace(
    env: &mut CliEnv,
    svc: &PluginService,
    command: MarketplaceCommand,
) -> Result<(), PluginError> {
    match command {
        MarketplaceCommand::Add {
            id,
            path,
            git,
            git_ref,
        } => {
            let (source, kind) = match (path, git) {
                (Some(path), _) => (
                    path.to_string_lossy().into_owned(),
                    MarketplaceSourceKind::Directory,
                ),
                (None, Some(url)) => (url, MarketplaceSourceKind::Git),
                (None, None) => {
                    return Err(PluginError::new(
                        PluginErrorKind::InvalidParams,
                        "give --path <dir> or --git <url>",
                    ))
                }
            };
            let r = svc.marketplace_add(&MarketplaceAddParams {
                source,
                id: Some(id.clone()),
                git_ref,
                kind: Some(kind),
            })?;
            report_migrations(env, &r);
            let offered: Vec<&str> = r
                .marketplace
                .iter()
                .flat_map(|m| m.plugins.iter())
                .filter(|p| p.supported)
                .map(|p| p.name.as_str())
                .collect();
            writeln!(
                env.out,
                "Added marketplace '{id}' offering: {}. Install with `coda plugin install <name>@{id}`.",
                if offered.is_empty() { "(nothing)".to_owned() } else { offered.join(", ") }
            )
            .ok();
            Ok(())
        }
        MarketplaceCommand::List => {
            let markets = svc.marketplace_list()?;
            if markets.is_empty() {
                writeln!(env.out, "No marketplaces registered.").ok();
            }
            for m in &markets {
                let kind = match (&m.url, &m.git_ref) {
                    (Some(url), Some(r)) => format!("{} {url}#{r}", m.kind),
                    (Some(url), None) => format!("{} {url}", m.kind),
                    _ => m.kind.clone(),
                };
                writeln!(env.out, "{}  {}  {}", m.id, kind, m.path).ok();
                for e in &m.errors {
                    writeln!(env.out, "    error: {e}").ok();
                }
            }
            Ok(())
        }
        MarketplaceCommand::Remove { id } => {
            let r = svc.marketplace_remove(&id)?;
            report_migrations(env, &r);
            for w in &r.warnings {
                writeln!(env.out, "warning: {w}").ok();
            }
            if r.status == "unregistered" {
                writeln!(env.out, "Unregistered marketplace '{id}'.").ok();
            } else {
                writeln!(env.out, "Removed marketplace '{id}'.").ok();
            }
            Ok(())
        }
        MarketplaceCommand::Update { id } => {
            let keep_going = id.is_none();
            let ids: Vec<String> = match id {
                Some(id) => vec![id],
                None => svc
                    .marketplace_list()?
                    .into_iter()
                    .filter(|m| m.kind == "git")
                    .map(|m| m.id)
                    .collect(),
            };
            if update_marketplaces(env, svc, &ids, false, keep_going)? == 0 && ids.is_empty() {
                writeln!(env.out, "No git marketplaces to update.").ok();
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::test_support::{plugin, write};

    struct Harness {
        _home: tempfile::TempDir,
        _ws: tempfile::TempDir,
        coda: PathBuf,
        ws: PathBuf,
        out: Vec<u8>,
        answer: bool,
    }

    impl Harness {
        fn new() -> Self {
            let home = tempfile::tempdir().unwrap();
            let ws = tempfile::tempdir().unwrap();
            Self {
                coda: home.path().join(".coda"),
                ws: ws.path().to_path_buf(),
                _home: home,
                _ws: ws,
                out: Vec::new(),
                answer: false,
            }
        }

        fn run(&mut self, args: &[&str]) -> Result<String, String> {
            use clap::Parser;
            #[derive(Parser)]
            struct Cli {
                #[command(subcommand)]
                command: PluginCommand,
            }
            let mut argv = vec!["plugin"];
            argv.extend_from_slice(args);
            let cli = Cli::try_parse_from(argv).map_err(|e| e.to_string())?;
            self.out.clear();
            let answer = self.answer;
            let mut confirm = move |_: &str| answer;
            let mut env = CliEnv {
                coda_dir: self.coda.clone(),
                workspace: self.ws.clone(),
                out: &mut self.out,
                confirm: &mut confirm,
            };
            execute(&mut env, cli.command).map_err(|e| e.to_string())?;
            Ok(String::from_utf8_lossy(&self.out).into_owned())
        }

        fn settings(&self) -> Value {
            serde_json::from_str(&std::fs::read_to_string(self.coda.join("settings.json")).unwrap())
                .unwrap()
        }
    }

    #[test]
    fn a_local_path_install_is_a_reference_and_can_be_disabled_and_removed() {
        let mut h = Harness::new();
        let src = tempfile::tempdir().unwrap();
        plugin(&src.path().join("p"), "local-one");
        let out = h
            .run(&["install", &src.path().join("p").to_string_lossy()])
            .unwrap();
        assert!(
            out.contains("Installed plugin 'local-one' from path"),
            "{out}"
        );
        assert_eq!(
            h.settings()["plugins"]["paths"].as_array().unwrap().len(),
            1
        );

        h.run(&["disable", "local-one"]).unwrap();
        assert_eq!(h.settings()["plugins"]["enabled"]["local-one"], false);
        let listed = h.run(&["list"]).unwrap();
        assert!(
            listed.contains("local-one 1.0.0  [path]  disabled"),
            "{listed}"
        );
        h.run(&["enable", "local-one"]).unwrap();
        assert_eq!(h.settings()["plugins"]["enabled"]["local-one"], true);

        h.run(&["remove", "local-one"]).unwrap();
        assert!(h.settings()["plugins"]["paths"]
            .as_array()
            .unwrap()
            .is_empty());
        assert!(
            src.path().join("p/.claude-plugin/plugin.json").exists(),
            "files untouched"
        );
    }

    #[test]
    fn executable_components_need_an_answer_or_yes() {
        let mut h = Harness::new();
        let src = tempfile::tempdir().unwrap();
        let root = src.path().join("p");
        plugin(&root, "exec");
        write(
            &root.join(".mcp.json"),
            r#"{"mcpServers":{"srv":{"command":"x"}}}"#,
        );
        let out = h.run(&["install", &root.to_string_lossy()]).unwrap();
        assert!(
            out.contains("mcpServer:srv") && out.contains("Not approved"),
            "{out}"
        );
        assert!(h
            .run(&["list"])
            .unwrap()
            .contains("needs approval: mcpServer:srv"));

        let out = h.run(&["approve", "exec", "--yes"]).unwrap();
        assert!(out.contains("Approved 1 component"), "{out}");
        assert!(h.run(&["list"]).unwrap().contains("trust: approved"));

        // A changed definition asks again.
        write(
            &root.join(".mcp.json"),
            r#"{"mcpServers":{"srv":{"command":"y"}}}"#,
        );
        assert!(h
            .run(&["list"])
            .unwrap()
            .contains("needs approval: mcpServer:srv"));
        h.answer = true;
        assert!(h
            .run(&["approve", "exec"])
            .unwrap()
            .contains("Approved 1 component"));
    }

    #[test]
    fn marketplace_plugins_are_installed_by_enabling_them() {
        let mut h = Harness::new();
        let m = tempfile::tempdir().unwrap();
        plugin(&m.path().join("plugins/a"), "alpha");
        let out = h
            .run(&[
                "marketplace",
                "add",
                "local",
                "--path",
                &m.path().to_string_lossy(),
            ])
            .unwrap();
        assert!(out.contains("offering: alpha"), "{out}");
        assert!(h
            .run(&["list"])
            .unwrap()
            .contains("[marketplace:local]  disabled"));
        h.run(&["install", "alpha@local"]).unwrap();
        assert_eq!(h.settings()["plugins"]["enabled"]["alpha"], true);
        assert!(h
            .run(&["marketplace", "list"])
            .unwrap()
            .contains("local  directory"));
        h.run(&["marketplace", "remove", "local"]).unwrap();
        assert!(h.settings()["plugins"]["marketplaces"]
            .as_object()
            .unwrap()
            .is_empty());
        assert!(h
            .run(&["install", "alpha@nope"])
            .unwrap_err()
            .contains("no marketplace 'nope'"));
    }

    #[test]
    fn the_cli_and_the_service_share_state() {
        let mut h = Harness::new();
        let m = tempfile::tempdir().unwrap();
        plugin(&m.path().join("plugins/a"), "alpha");
        h.run(&[
            "marketplace",
            "add",
            "local",
            "--path",
            &m.path().to_string_lossy(),
        ])
        .unwrap();
        let svc = PluginService::new(h.coda.clone(), h.ws.clone());
        let inv = svc.inventory().unwrap();
        assert!(inv.marketplaces.iter().any(|m| m.id == "local"));

        svc.install("alpha@local").unwrap();
        let listed = h.run(&["list"]).unwrap();
        assert!(
            listed.contains("alpha 1.0.0  [marketplace:local]  enabled"),
            "{listed}"
        );
        let json: Value = serde_json::from_str(&h.run(&["list", "--json"]).unwrap()).unwrap();
        assert_eq!(json["plugins"][0]["name"], "alpha");
        assert_eq!(
            json["plugins"][0]["components"]["skills"][0],
            "alpha:review"
        );
        assert_eq!(json["marketplaces"][0]["id"], "local");
        assert_eq!(json["management"]["enabled"], true);
    }

    #[test]
    fn errors_carry_the_service_message() {
        let mut h = Harness::new();
        let err = h.run(&["enable", "ghost"]).unwrap_err();
        assert!(err.contains("no plugin named 'ghost'"), "{err}");
    }

    #[test]
    fn a_local_repository_given_with_git_is_cloned() {
        if install::git(None, &["--version"]).is_err() {
            return;
        }
        let mut h = Harness::new();
        let repo = tempfile::tempdir().unwrap();
        plugin(&repo.path().join("plugins/a"), "alpha");
        let g = |args: &[&str]| install::git(Some(repo.path()), args).unwrap();
        g(&["init", "--quiet"]);
        g(&["-c", "user.email=t@t", "-c", "user.name=t", "add", "."]);
        g(&[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "--quiet",
            "-m",
            "one",
        ]);
        let out = h
            .run(&[
                "marketplace",
                "add",
                "local-git",
                "--git",
                &repo.path().to_string_lossy(),
            ])
            .unwrap();
        assert!(out.contains("offering: alpha"), "{out}");
        assert_eq!(
            h.settings()["plugins"]["marketplaces"]["local-git"]["source"],
            "git"
        );
        assert!(h.coda.join("marketplaces/local-git/plugins/a").is_dir());

        let err = h
            .run(&["marketplace", "add", "d", "--path", "o/r"])
            .unwrap_err();
        assert!(err.contains("not a directory"), "{err}");
    }

    #[test]
    fn a_git_marketplace_can_track_a_ref() {
        if install::git(None, &["--version"]).is_err() {
            return;
        }
        let mut h = Harness::new();
        let repo = tempfile::tempdir().unwrap();
        plugin(&repo.path().join("plugins/a"), "alpha");
        let g = |args: &[&str]| install::git(Some(repo.path()), args).unwrap();
        g(&["init", "--quiet"]);
        g(&["-c", "user.email=t@t", "-c", "user.name=t", "add", "."]);
        g(&[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "--quiet",
            "-m",
            "one",
        ]);
        g(&["branch", "stable"]);
        let url = format!(
            "file://{}",
            repo.path().to_string_lossy().replace('\\', "/")
        );
        let out = h
            .run(&[
                "marketplace",
                "add",
                "pinned",
                "--git",
                &url,
                "--ref",
                "stable",
            ])
            .unwrap();
        assert!(out.contains("offering: alpha"), "{out}");
        assert_eq!(
            h.settings()["plugins"]["marketplaces"]["pinned"],
            json!({"source": "git", "url": url, "ref": "stable"})
        );
        let out = h.run(&["marketplace", "update", "pinned"]).unwrap();
        assert!(out.contains("Updated marketplace 'pinned'"), "{out}");
    }

    #[test]
    fn update_ignores_receipts_outside_the_user_plugin_directory() {
        let mut h = Harness::new();
        let root = h.ws.join(".coda/plugins/p");
        plugin(&root, "shipped");
        write(
            &root.join(install::RECEIPT_FILE),
            r#"{"source":"git","url":"https://x/r.git","ref":"--upload-pack=evil"}"#,
        );
        let out = h.run(&["update"]).unwrap();
        assert!(out.contains("Nothing to update"), "{out}");
        assert!(root.join(".claude-plugin/plugin.json").exists());
    }

    #[test]
    fn git_installs_write_a_receipt_and_update_to_new_commits() {
        if install::git(None, &["--version"]).is_err() {
            return;
        }
        let mut h = Harness::new();
        let repo = tempfile::tempdir().unwrap();
        plugin(repo.path(), "from-git");
        let g = |args: &[&str]| install::git(Some(repo.path()), args).unwrap();
        g(&["init", "--quiet"]);
        g(&["-c", "user.email=t@t", "-c", "user.name=t", "add", "."]);
        g(&[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "--quiet",
            "-m",
            "one",
        ]);
        let url = format!(
            "file://{}",
            repo.path().to_string_lossy().replace('\\', "/")
        );

        let out = h.run(&["install", &url]).unwrap();
        assert!(
            out.contains("Installed plugin 'from-git' from user"),
            "{out}"
        );
        let root = h.coda.join("plugins/from-git");
        let receipt = install::read_receipt(&root).unwrap();
        assert_eq!(receipt["source"], "git");
        assert_eq!(receipt["commit"], g(&["rev-parse", "HEAD"]));
        assert!(receipt["contentHash"].as_str().unwrap().len() == 64);
        assert!(!h
            .coda
            .join("plugins")
            .read_dir()
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with(".staging")));

        write(
            &repo.path().join("skills/review/SKILL.md"),
            "---\nname: review\n---\nv2",
        );
        g(&[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "--quiet",
            "-am",
            "two",
        ]);
        let out = h.run(&["update", "from-git"]).unwrap();
        assert!(out.contains("Updated 'from-git'"), "{out}");
        assert_eq!(
            install::read_receipt(&root).unwrap()["commit"],
            g(&["rev-parse", "HEAD"])
        );
        assert!(std::fs::read_to_string(root.join("skills/review/SKILL.md"))
            .unwrap()
            .ends_with("v2"));

        h.run(&["remove", "from-git"]).unwrap();
        assert!(!root.exists());
    }
}
