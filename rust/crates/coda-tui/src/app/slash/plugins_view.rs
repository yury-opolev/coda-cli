//! Pure parsing and formatting for `/plugin` and `/marketplace`.
//!
//! The engine host owns every plugin change; this module only turns what the
//! user typed into RPC parameters and what the engine answered into text.

use coda_proto::messages::{PluginsListResult, WirePluginComponents};
use coda_proto::plugins::{
    MarketplaceAddParams, MarketplaceSourceKind, MarketplaceStatus, PendingComponent,
    PluginErrorData, PluginInventoryResult, PluginOpResult, PluginStatus,
};
use serde_json::Value;

pub(crate) const PLUGIN_USAGE: &str = "Usage: /plugin [list | info <name> | install <source> | \
enable <name> | disable <name> | update [<name>] | remove <name> | approve <name> [--yes] | \
deny <name> | reload]";

pub(crate) const MARKETPLACE_USAGE: &str = "Usage: /marketplace [list | add <source> [--id <id>] \
[--ref <ref>] [--path | --git] | update [<id>] | remove <id>]";

/// The advice every change that needs a new engine ends with.
pub(crate) const RELOAD_ADVICE: &str =
    "Run /plugin reload to start a new engine on this conversation.";

/// A parsed `/marketplace` invocation.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum MarketplaceCommand {
    List,
    Add(MarketplaceAddParams),
    Update(Option<String>),
    Remove(String),
    /// A subcommand that exists elsewhere but not here yet.
    NotYet(String),
}

/// A parsed `/plugin` invocation.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PluginCommand {
    List,
    Info(String),
    Install(String),
    Enable(String),
    Disable(String),
    Update(Option<String>),
    Remove(String),
    Approve { name: String, yes: bool },
    Deny(String),
    Reload,
}

/// Splits arguments on whitespace, keeping `"double quoted"` runs together
/// so a path with spaces stays one argument.
pub(crate) fn split_args(args: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut started = false;
    for ch in args.chars() {
        match ch {
            '"' => {
                quoted = !quoted;
                started = true;
            }
            c if c.is_whitespace() && !quoted => {
                if started {
                    out.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            c => {
                current.push(c);
                started = true;
            }
        }
    }
    if started {
        out.push(current);
    }
    out
}

pub(crate) fn parse_marketplace(args: &str) -> Result<MarketplaceCommand, String> {
    let words = split_args(args);
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let usage = || Err(MARKETPLACE_USAGE.to_string());
    match words.as_slice() {
        [] | ["list"] => Ok(MarketplaceCommand::List),
        ["add", rest @ ..] => {
            let mut params = MarketplaceAddParams::default();
            let mut source = None;
            let mut iter = rest.iter();
            while let Some(word) = iter.next() {
                match *word {
                    "--id" => params.id = Some(iter.next().ok_or(MARKETPLACE_USAGE)?.to_string()),
                    "--ref" => {
                        params.git_ref = Some(iter.next().ok_or(MARKETPLACE_USAGE)?.to_string())
                    }
                    "--path" => params.kind = Some(MarketplaceSourceKind::Directory),
                    "--git" => params.kind = Some(MarketplaceSourceKind::Git),
                    flag if flag.starts_with("--") => return usage(),
                    value if source.is_none() => source = Some(value.to_string()),
                    _ => return usage(),
                }
            }
            match source {
                Some(source) => {
                    params.source = source;
                    Ok(MarketplaceCommand::Add(params))
                }
                None => usage(),
            }
        }
        ["update"] => Ok(MarketplaceCommand::Update(None)),
        ["update", id] => Ok(MarketplaceCommand::Update(Some((*id).to_string()))),
        ["remove", id] => Ok(MarketplaceCommand::Remove((*id).to_string())),
        [sub, ..] if ["browse", "search"].contains(sub) => {
            Ok(MarketplaceCommand::NotYet((*sub).to_string()))
        }
        _ => usage(),
    }
}

pub(crate) fn parse_plugin(args: &str) -> Result<PluginCommand, String> {
    let words = split_args(args);
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let owned = |s: &&str| (*s).to_string();
    match words.as_slice() {
        [] | ["list"] => Ok(PluginCommand::List),
        ["info", name] => Ok(PluginCommand::Info(owned(name))),
        ["install", source] => Ok(PluginCommand::Install(owned(source))),
        ["enable", name] => Ok(PluginCommand::Enable(owned(name))),
        ["disable", name] => Ok(PluginCommand::Disable(owned(name))),
        ["update"] => Ok(PluginCommand::Update(None)),
        ["update", name] => Ok(PluginCommand::Update(Some(owned(name)))),
        ["remove", name] => Ok(PluginCommand::Remove(owned(name))),
        ["approve", name] => Ok(PluginCommand::Approve { name: owned(name), yes: false }),
        ["approve", name, "--yes"] | ["approve", "--yes", name] => {
            Ok(PluginCommand::Approve { name: owned(name), yes: true })
        }
        ["deny", name] => Ok(PluginCommand::Deny(owned(name))),
        ["reload"] => Ok(PluginCommand::Reload),
        _ => Err(PLUGIN_USAGE.to_string()),
    }
}

/// An engine refusal: the message, then the kind and hint the engine sent.
pub(crate) fn error_text(what: &str, message: &str, data: Option<&Value>) -> String {
    let mut out = format!("{what} failed: {message}");
    let data = data.and_then(|d| serde_json::from_value::<PluginErrorData>(d.clone()).ok());
    if let Some(data) = data {
        if let Ok(Value::String(kind)) = serde_json::to_value(data.kind) {
            out.push_str(&format!(" [{kind}]"));
        }
        if let Some(hint) = data.hint.filter(|h| !h.trim().is_empty()) {
            out.push_str(&format!("\nHint: {hint}"));
        }
    }
    out
}

fn version_suffix(version: Option<&str>) -> String {
    version.map(|v| format!(" {v}")).unwrap_or_default()
}

/// Where a plugin came from, for a status line: `marketplace m`, a URL, or
/// the source scope.
fn source_phrase(p: &PluginStatus) -> String {
    if let Some(m) = p.origin.as_ref().and_then(|o| o.marketplace.as_deref()) {
        return format!("marketplace {m}");
    }
    if let Some(m) = p.source.strip_prefix("marketplace:") {
        return format!("marketplace {m}");
    }
    if let Some(url) = p.origin.as_ref().and_then(|o| o.url.as_deref()) {
        return url.to_string();
    }
    if p.source == "path" {
        return p.root.clone();
    }
    p.source.clone()
}

fn headline(r: &PluginOpResult) -> String {
    let plugin = r.plugin.as_ref();
    let name = plugin.map(|p| p.name.as_str()).unwrap_or("");
    let named = plugin
        .map(|p| format!("{}{}", p.name, version_suffix(p.version.as_deref())))
        .unwrap_or_default();
    let market = r.marketplace.as_ref().map(|m| m.id.as_str()).unwrap_or("");
    match (r.operation.as_str(), r.status.as_str()) {
        ("install", _) => match plugin {
            Some(p) => format!("Installed {named} from {}.", source_phrase(p)),
            None => "Installed.".to_string(),
        },
        ("enable", _) | (_, "enabled") => format!("Enabled {named}."),
        ("disable", _) => format!("Disabled {named}."),
        ("update", "updated") if plugin.is_some() => format!("Updated {named}."),
        ("update", "unchanged") if plugin.is_some() => format!("{named} is already up to date."),
        ("update", "updated") => "Updated plugins.".to_string(),
        ("update", "unchanged") => "Plugins are already up to date.".to_string(),
        ("remove", "removed") => format!("Removed {named}."),
        ("remove", "disabled") => {
            format!("Disabled {named} (its files are not Coda's to delete).")
        }
        ("approve", "approved") => format!("Approved the pending components of {named}."),
        ("approve", "partial") => {
            format!("Approved some components of {named}; others are still pending.")
        }
        ("approve", "nothingPending") | ("deny", "nothingPending") => {
            format!("{named} has nothing waiting for approval.")
        }
        ("deny", _) => format!(
            "Denied the pending components of {named}; nothing was recorded and they will not run."
        ),
        ("marketplaceAdd", _) => {
            let count = r.marketplace.as_ref().map_or(0, |m| m.plugins.len());
            format!("Added marketplace {market} ({count} plugin(s) offered).")
        }
        ("marketplaceUpdate", "updated") if !market.is_empty() => {
            format!("Updated marketplace {market}.")
        }
        ("marketplaceUpdate", "unchanged") if !market.is_empty() => {
            format!("Marketplace {market} is already up to date.")
        }
        ("marketplaceUpdate", status) => format!("Marketplaces {status}."),
        ("marketplaceRemove", _) => format!("Removed marketplace {market}."),
        (operation, status) if !name.is_empty() => format!("{operation} {name}: {status}."),
        (operation, status) => format!("{operation}: {status}."),
    }
}

fn definition_text(c: &PendingComponent) -> String {
    serde_json::to_string(&c.definition).unwrap_or_default()
}

fn pending_lines(out: &mut String, pending: &[PendingComponent]) {
    for c in pending {
        out.push_str(&format!("\n  - {}: {}", c.label, definition_text(c)));
    }
}

/// The result of a mutation: what happened, what still needs the user, and
/// whether a new engine is needed.
pub(crate) fn op_result(r: &PluginOpResult) -> String {
    let mut out = headline(r);
    for p in &r.plugins {
        out.push_str(&format!(
            "\n  {}{}  {}",
            p.name,
            version_suffix(p.version.as_deref()),
            p.trust
        ));
    }
    if let Some(approval) = &r.approval {
        if !approval.approved.is_empty() {
            out.push_str(&format!("\nApproved: {}", approval.approved.join(", ")));
        }
        if !approval.pending.is_empty() {
            out.push_str("\nNeeds your approval before it runs (on the engine host):");
            pending_lines(&mut out, &approval.pending);
            match r.plugin.as_ref().map(|p| p.name.as_str()) {
                Some(name) => out.push_str(&format!(
                    "\nRun /plugin approve {name} --yes to approve exactly these, or /plugin deny {name}."
                )),
                None => out.push_str("\nReview them with /plugin approve <name>."),
            }
        }
    }
    for p in r.plugin.iter().chain(&r.plugins) {
        if !p.unsupported.is_empty() {
            out.push_str(&format!(
                "\n{} uses features Coda does not support yet: {}",
                p.name,
                p.unsupported.join(", ")
            ));
        }
    }
    for warning in &r.warnings {
        out.push_str(&format!("\nWarning: {warning}"));
    }
    for note in &r.migrated {
        out.push_str(&format!("\nMigrated: {note}"));
    }
    if r.reload.required {
        out.push_str("\nNot active in this engine yet: ");
        out.push_str(
            r.reload
                .reason
                .as_deref()
                .unwrap_or("plugins are discovered when an engine starts"),
        );
        out.push_str(".\n");
        out.push_str(RELOAD_ADVICE);
    }
    out
}

fn trust_text(p: &PluginStatus) -> String {
    if p.pending_approval.is_empty() {
        p.trust.clone()
    } else {
        let labels: Vec<&str> = p.pending_approval.iter().map(|c| c.label.as_str()).collect();
        format!("{} ({})", p.trust, labels.join(", "))
    }
}

fn reload_marker(p: &PluginStatus) -> Option<&'static str> {
    if !p.requires_new_engine {
        None
    } else if p.loaded {
        Some("changed — takes effect after /plugin reload")
    } else {
        Some("installed — not loaded until /plugin reload")
    }
}

/// `/plugin list`: everything installed on the engine host, marked with what
/// the running engine actually loaded.
pub(crate) fn plugin_list(inv: &PluginInventoryResult, loaded: Option<&PluginsListResult>) -> String {
    let mut out = String::new();
    if inv.plugins.is_empty() {
        out.push_str("No plugins installed on the engine host.");
    } else {
        out.push_str("Plugins on the engine host");
        for p in &inv.plugins {
            out.push_str(&format!(
                "\n  {}{}  [{}]  {}  trust: {}",
                p.name,
                version_suffix(p.version.as_deref()),
                p.source,
                if p.enabled { "enabled" } else { "disabled" },
                trust_text(p),
            ));
            if let Some(marker) = reload_marker(p) {
                out.push_str(&format!("  ({marker})"));
            }
            if !p.pending_approval.is_empty() {
                out.push_str(&format!("\n    approve with /plugin approve {}", p.name));
            }
            if !p.unsupported.is_empty() {
                out.push_str(&format!("\n    unsupported: {}", p.unsupported.join(", ")));
            }
            for e in &p.errors {
                out.push_str(&format!("\n    ! {e}"));
            }
        }
    }
    if let Some(loaded) = loaded {
        let gone: Vec<String> = loaded
            .plugins
            .iter()
            .filter(|l| !inv.plugins.iter().any(|p| p.name.eq_ignore_ascii_case(&l.name)))
            .map(|l| format!("{}{}", l.name, version_suffix(l.version.as_deref())))
            .collect();
        if !gone.is_empty() {
            out.push_str(&format!(
                "\nLoaded in this engine but no longer installed: {} (gone after /plugin reload)",
                gone.join(", ")
            ));
        }
    }
    for e in &inv.errors {
        out.push_str(&format!("\n  ! {e}"));
    }
    if !inv.management.enabled {
        out.push_str(&format!(
            "\nPlugin management is disabled on the engine host{}.",
            inv.management
                .reason
                .as_deref()
                .map(|r| format!(": {r}"))
                .unwrap_or_default()
        ));
    }
    out
}

fn component_line(out: &mut String, label: &str, items: &[String]) {
    if !items.is_empty() {
        out.push_str(&format!("\n  {label}: {}", items.join(", ")));
    }
}

fn components(out: &mut String, c: &WirePluginComponents) {
    component_line(out, "skills", &c.skills);
    component_line(out, "commands", &c.commands);
    component_line(out, "agents", &c.agents);
    component_line(out, "mcp servers", &c.mcp_servers);
    component_line(out, "hooks", &c.hooks);
    component_line(out, "lsp servers", &c.lsp_servers);
}

/// `/plugin info <name>`.
pub(crate) fn plugin_info(p: &PluginStatus) -> String {
    let mut out = format!("Plugin {}{}", p.name, version_suffix(p.version.as_deref()));
    if let Some(d) = p.description.as_deref().filter(|d| !d.is_empty()) {
        out.push_str(&format!("\n  {d}"));
    }
    out.push_str(&format!("\nSource: {}\nRoot: {}", p.source, p.root));
    out.push_str(&format!(
        "\nState: {}\nTrust: {}",
        if p.enabled { "enabled" } else { "disabled" },
        p.trust
    ));
    let loaded = match (p.loaded, p.loaded_version.as_deref()) {
        (true, Some(v)) => format!("yes ({v})"),
        (true, None) => "yes".to_string(),
        (false, _) => "no".to_string(),
    };
    out.push_str(&format!("\nLoaded in this engine: {loaded}"));
    if let Some(marker) = reload_marker(p) {
        out.push_str(&format!(" — {marker}"));
    }
    if let Some(o) = &p.origin {
        out.push_str(&format!("\nOrigin: {}", o.kind));
        for (label, value) in [
            ("url", &o.url),
            ("ref", &o.git_ref),
            ("commit", &o.commit),
            ("subdir", &o.subdir),
            ("marketplace", &o.marketplace),
            ("installed", &o.installed_at),
        ] {
            if let Some(value) = value {
                out.push_str(&format!("\n  {label}: {value}"));
            }
        }
    }
    out.push_str("\nComponents:");
    let before = out.len();
    components(&mut out, &p.components);
    if out.len() == before {
        out.push_str(" none");
    }
    if !p.pending_approval.is_empty() {
        out.push_str("\nPending approval:");
        pending_lines(&mut out, &p.pending_approval);
        out.push_str(&format!("\nRun /plugin approve {} --yes to approve exactly these.", p.name));
    }
    if !p.unsupported.is_empty() {
        out.push_str(&format!("\nUnsupported: {}", p.unsupported.join(", ")));
    }
    for e in &p.errors {
        out.push_str(&format!("\n! {e}"));
    }
    for n in &p.notes {
        out.push_str(&format!("\nNote: {n}"));
    }
    out
}

/// `/plugin approve <name>` without `--yes`: what would be approved.
pub(crate) fn approval_review(p: &PluginStatus) -> String {
    if p.pending_approval.is_empty() {
        return format!("{} has nothing waiting for approval (trust: {}).", p.name, p.trust);
    }
    let mut out = format!(
        "{}{} ({}) wants to run these executable components on the engine host:",
        p.name,
        version_suffix(p.version.as_deref()),
        p.source
    );
    pending_lines(&mut out, &p.pending_approval);
    out.push_str(&format!(
        "\nThey would run with the engine host's permissions.\nRun /plugin approve {} --yes to approve exactly these.",
        p.name
    ));
    out
}

/// `/plugin approve <name> --yes`: the components about to be approved.
pub(crate) fn approving(p: &PluginStatus) -> String {
    let mut out = format!("Approving for {}:", p.name);
    pending_lines(&mut out, &p.pending_approval);
    out
}

/// `/marketplace list`.
pub(crate) fn marketplace_list(markets: &[MarketplaceStatus]) -> String {
    if markets.is_empty() {
        return "No marketplaces registered on the engine host. Use /marketplace add <source>."
            .to_string();
    }
    let mut out = String::from("Marketplaces on the engine host");
    for m in markets {
        let location = m.url.as_deref().unwrap_or(&m.path);
        out.push_str(&format!("\n  {}  [{}]  {}", m.id, m.kind, location));
        if let Some(r) = &m.git_ref {
            out.push_str(&format!("#{r}"));
        }
        if m.legacy {
            out.push_str("  (legacy setting)");
        }
        if !m.available {
            out.push_str("  (not available yet)");
        }
        for e in &m.plugins {
            let mut line = format!("\n    {}{}", e.name, version_suffix(e.version.as_deref()));
            if e.installed {
                line.push_str("  installed");
            } else if e.supported {
                line.push_str(&format!("  /plugin install {}@{}", e.name, m.id));
            } else {
                line.push_str(&format!(
                    "  unsupported{}",
                    e.reason.as_deref().map(|r| format!(": {r}")).unwrap_or_default()
                ));
            }
            out.push_str(&line);
        }
        for e in &m.errors {
            out.push_str(&format!("\n    ! {e}"));
        }
    }
    out
}

/// After `/plugin reload`: what the new engine loaded.
pub(crate) fn loaded_plugins(r: &PluginsListResult) -> String {
    if r.plugins.is_empty() {
        return "The new engine loaded no plugins.".to_string();
    }
    let names: Vec<String> = r
        .plugins
        .iter()
        .map(|p| format!("{}{}", p.name, version_suffix(p.version.as_deref())))
        .collect();
    format!("Plugins loaded in the new engine: {}", names.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use coda_proto::plugins::{ApprovalOutcome, PluginOrigin, ReloadAdvice};
    use serde_json::json;

    fn alpha() -> PluginStatus {
        PluginStatus {
            name: "alpha".into(),
            version: Some("1.0.0".into()),
            source: "marketplace:m".into(),
            root: "/h/.coda/m/plugins/alpha".into(),
            enabled: true,
            trust: "notRequired".into(),
            ..Default::default()
        }
    }

    fn pending() -> PendingComponent {
        PendingComponent {
            label: "mcpServer:srv".into(),
            kind: "mcpServer".into(),
            name: "srv".into(),
            key: "k1".into(),
            definition: json!({"command": "node", "args": ["server.js"]}),
        }
    }

    #[test]
    fn arguments_split_on_whitespace_and_keep_quoted_runs() {
        assert_eq!(split_args(r#"add "C:\My Repo" --id m"#), ["add", r"C:\My Repo", "--id", "m"]);
        assert_eq!(split_args("  a   b "), ["a", "b"]);
        assert_eq!(split_args(r#""""#), [""]);
    }

    #[test]
    fn marketplace_commands_parse_their_flags() {
        let parsed = parse_marketplace("add https://x/y.git --id m --ref v1 --git").unwrap();
        assert_eq!(
            parsed,
            MarketplaceCommand::Add(MarketplaceAddParams {
                source: "https://x/y.git".into(),
                id: Some("m".into()),
                git_ref: Some("v1".into()),
                kind: Some(MarketplaceSourceKind::Git),
            })
        );
        assert!(matches!(
            parse_marketplace("add D:/m --path").unwrap(),
            MarketplaceCommand::Add(p) if p.kind == Some(MarketplaceSourceKind::Directory)
        ));
        assert_eq!(parse_marketplace("").unwrap(), MarketplaceCommand::List);
        assert_eq!(parse_marketplace("update").unwrap(), MarketplaceCommand::Update(None));
        assert_eq!(
            parse_marketplace("update m").unwrap(),
            MarketplaceCommand::Update(Some("m".into()))
        );
        assert_eq!(parse_marketplace("remove m").unwrap(), MarketplaceCommand::Remove("m".into()));
        assert_eq!(
            parse_marketplace("browse").unwrap(),
            MarketplaceCommand::NotYet("browse".into())
        );
        for bad in ["add", "add --id m", "add a b", "add a --id", "add a --bogus", "remove", "x"] {
            assert_eq!(parse_marketplace(bad), Err(MARKETPLACE_USAGE.to_string()), "{bad}");
        }
    }

    #[test]
    fn plugin_commands_parse() {
        assert_eq!(parse_plugin("").unwrap(), PluginCommand::List);
        assert_eq!(parse_plugin("install a@m").unwrap(), PluginCommand::Install("a@m".into()));
        assert_eq!(
            parse_plugin("approve a --yes").unwrap(),
            PluginCommand::Approve { name: "a".into(), yes: true }
        );
        assert_eq!(
            parse_plugin("approve a").unwrap(),
            PluginCommand::Approve { name: "a".into(), yes: false }
        );
        assert_eq!(parse_plugin("update").unwrap(), PluginCommand::Update(None));
        assert_eq!(parse_plugin("reload").unwrap(), PluginCommand::Reload);
        assert_eq!(parse_plugin("deny a").unwrap(), PluginCommand::Deny("a".into()));
        // There is no engine-initiated prompt in the TUI, so no --prompt.
        for bad in ["install a --prompt", "enable", "approve", "prune", "reload now"] {
            assert_eq!(parse_plugin(bad), Err(PLUGIN_USAGE.to_string()), "{bad}");
        }
    }

    #[test]
    fn an_install_names_the_plugin_version_source_and_the_reload() {
        let r = PluginOpResult {
            operation: "install".into(),
            status: "installed".into(),
            plugin: Some(alpha()),
            reload: ReloadAdvice {
                required: true,
                reason: Some("plugins are discovered when an engine starts".into()),
                how: None,
            },
            ..Default::default()
        };
        let text = op_result(&r);
        assert!(text.starts_with("Installed alpha 1.0.0 from marketplace m."), "{text}");
        assert!(text.ends_with(RELOAD_ADVICE), "{text}");
    }

    #[test]
    fn pending_components_come_with_their_definitions_and_the_next_command() {
        let mut plugin = alpha();
        plugin.trust = "pending".into();
        plugin.pending_approval = vec![pending()];
        let r = PluginOpResult {
            operation: "install".into(),
            status: "approvalRequired".into(),
            plugin: Some(plugin.clone()),
            approval: Some(ApprovalOutcome {
                state: "pending".into(),
                pending: vec![pending()],
                approved: vec![],
            }),
            warnings: vec!["w1".into()],
            migrated: vec!["moved marketplaces".into()],
            ..Default::default()
        };
        let text = op_result(&r);
        assert!(text.contains(r#"mcpServer:srv: {"command":"node","args":["server.js"]}"#), "{text}");
        assert!(text.contains("/plugin approve alpha --yes"), "{text}");
        assert!(text.contains("Warning: w1"), "{text}");
        assert!(text.contains("Migrated: moved marketplaces"), "{text}");
        assert!(!text.contains("/plugin reload"), "no reload advice when not required: {text}");

        let review = approval_review(&plugin);
        assert!(review.contains("mcpServer:srv"), "{review}");
        assert!(review.contains("Run /plugin approve alpha --yes to approve exactly these"));
        assert!(approval_review(&alpha()).contains("nothing waiting"));
    }

    #[test]
    fn errors_carry_the_kind_and_the_hint() {
        let data = json!({"kind": "unknownPlugin", "hint": "see /plugin list"});
        assert_eq!(
            error_text("Install", "no plugin 'x'", Some(&data)),
            "Install failed: no plugin 'x' [unknownPlugin]\nHint: see /plugin list"
        );
        assert_eq!(error_text("Install", "boom", None), "Install failed: boom");
        assert_eq!(error_text("Install", "boom", Some(&json!("odd"))), "Install failed: boom");
    }

    #[test]
    fn the_list_marks_what_needs_a_new_engine() {
        let mut fresh = alpha();
        fresh.requires_new_engine = true;
        fresh.unsupported = vec!["outputStyles".into()];
        fresh.errors = vec!["bad hook".into()];
        let mut gated = alpha();
        gated.name = "beta".into();
        gated.trust = "pending".into();
        gated.pending_approval = vec![pending()];
        gated.loaded = true;
        let inv = PluginInventoryResult {
            plugins: vec![fresh, gated],
            ..Default::default()
        };
        let loaded: PluginsListResult = serde_json::from_value(json!({
            "plugins": [{"name": "beta"}, {"name": "old", "version": "0.1"}]
        }))
        .unwrap();
        let text = plugin_list(&inv, Some(&loaded));
        assert!(
            text.contains("alpha 1.0.0  [marketplace:m]  enabled  trust: notRequired  (installed — not loaded until /plugin reload)"),
            "{text}"
        );
        assert!(text.contains("unsupported: outputStyles"), "{text}");
        assert!(text.contains("! bad hook"), "{text}");
        assert!(text.contains("trust: pending (mcpServer:srv)"), "{text}");
        assert!(text.contains("no longer installed: old 0.1"), "{text}");
        assert!(text.contains("Plugin management is disabled"), "{text}");
    }

    #[test]
    fn info_shows_the_origin_components_and_pending_definitions() {
        let mut p = alpha();
        p.origin = Some(PluginOrigin {
            kind: "git".into(),
            url: Some("https://x/alpha.git".into()),
            git_ref: Some("main".into()),
            commit: Some("abc123".into()),
            ..Default::default()
        });
        p.components.skills = vec!["alpha:hello".into()];
        p.pending_approval = vec![pending()];
        let text = plugin_info(&p);
        for needle in [
            "Plugin alpha 1.0.0",
            "url: https://x/alpha.git",
            "ref: main",
            "commit: abc123",
            "skills: alpha:hello",
            r#"mcpServer:srv: {"command":"node","args":["server.js"]}"#,
            "Loaded in this engine: no",
        ] {
            assert!(text.contains(needle), "{needle} missing from {text}");
        }
    }

    #[test]
    fn marketplaces_list_their_offers() {
        let m = MarketplaceStatus {
            id: "m".into(),
            kind: "git".into(),
            url: Some("file:///r".into()),
            available: true,
            plugins: vec![coda_proto::plugins::CatalogEntryStatus {
                name: "alpha".into(),
                supported: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        let text = marketplace_list(&[m]);
        assert!(text.contains("m  [git]  file:///r"), "{text}");
        assert!(text.contains("alpha  /plugin install alpha@m"), "{text}");
        assert!(marketplace_list(&[]).contains("No marketplaces"));
    }

    #[test]
    fn the_reload_report_names_what_loaded() {
        let r: PluginsListResult =
            serde_json::from_value(json!({"plugins": [{"name": "alpha", "version": "1.2.3"}]}))
                .unwrap();
        assert_eq!(loaded_plugins(&r), "Plugins loaded in the new engine: alpha 1.2.3");
    }
}
