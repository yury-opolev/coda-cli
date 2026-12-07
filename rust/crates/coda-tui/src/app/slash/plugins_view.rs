//! Pure parsing and formatting for `/plugin` and `/marketplace`.
//!
//! The engine host owns every plugin change; this module only turns what the
//! user typed into RPC parameters and what the engine answered into text.
//! Everything the engine sends back — names, versions, paths, definitions,
//! messages, hints — is someone else's text (a plugin manifest, a git remote)
//! and goes through [`line`] before it is shown.

use coda_proto::messages::{PluginsListResult, WirePluginComponents};
use coda_proto::plugins::{
    MarketplaceAddParams, MarketplaceSourceKind, MarketplaceStatus, PendingComponent,
    PluginErrorData, PluginInventoryResult, PluginOpResult, PluginStatus,
};
use serde_json::Value;

use super::super::serve::ReadFailure;
use crate::render::untrusted_line as line;
use crate::transcript::NoticeLevel;

pub(crate) const PLUGIN_USAGE: &str = "Usage: /plugin [list | info <name> | install <source> | \
enable <name> | disable <name> | update [<name>] | remove <name> | approve <name> [--yes] | \
deny <name> | reload]";

pub(crate) const MARKETPLACE_USAGE: &str = "Usage: /marketplace [list | add <source> [--id <id>] \
[--ref <ref>] [--path | --git] | update [<id>] | remove <id>]";

/// What a command line with an unclosed quote is told, before the usage.
const UNMATCHED_QUOTE: &str = "Unmatched \" in the arguments.";

/// The advice every change that needs a new engine ends with.
pub(crate) const RELOAD_ADVICE: &str =
    "Run /plugin reload to start a new engine on this conversation.";

/// What a request the engine never answered is told. It is not a failure:
/// a clone may simply be slow, and the engine host may still finish it.
pub(crate) const TIMEOUT_ADVICE: &str = "The engine did not answer in time; the operation may \
still complete on the engine host — check /plugin list.";

/// Appended to the notice shown before a request that may clone.
pub(crate) const MAY_TAKE_A_WHILE: &str = "(this may take a while for git sources)";

/// One thing to show: a notice (one line — notices are wrapped, not split on
/// line breaks) or a command-output block (which keeps its lines).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Emit {
    Notice(String, NoticeLevel),
    Output(String),
}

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
/// so a path with spaces stays one argument. `None` when a quote is never
/// closed: guessing where the argument ends would act on a different one.
pub(crate) fn split_args(args: &str) -> Option<Vec<String>> {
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
    if quoted {
        return None;
    }
    if started {
        out.push(current);
    }
    Some(out)
}

fn words_or_usage(args: &str, usage: &str) -> Result<Vec<String>, String> {
    split_args(args).ok_or_else(|| format!("{UNMATCHED_QUOTE} {usage}"))
}

pub(crate) fn parse_marketplace(args: &str) -> Result<MarketplaceCommand, String> {
    let words = words_or_usage(args, MARKETPLACE_USAGE)?;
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

/// `/plugin marketplace <args…>` (Claude Code's spelling): the arguments
/// for `/marketplace`, or `None` for any other `/plugin` command.
pub(crate) fn marketplace_alias(args: &str) -> Option<&str> {
    let trimmed = args.trim_start();
    let rest = trimmed.strip_prefix("marketplace")?;
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then(|| rest.trim_start())
}

pub(crate) fn parse_plugin(args: &str) -> Result<PluginCommand, String> {
    let words = words_or_usage(args, PLUGIN_USAGE)?;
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

/// The notice shown before a request that may take a while.
pub(crate) fn long_running(doing: &str) -> String {
    format!("{doing} on the engine host… {MAY_TAKE_A_WHILE}")
}

/// A request that produced no answer: a refusal (with the engine's kind and
/// hint), a broken connection, or silence — which is not reported as a
/// failure, because the engine host may still complete the change.
pub(crate) fn failure(what: &str, failure: &ReadFailure) -> Vec<Emit> {
    let timed_out = match failure {
        ReadFailure::Silent(_) => true,
        ReadFailure::Transport(coda_client::ClientError::Io(error)) => {
            error.kind() == std::io::ErrorKind::TimedOut
        }
        _ => false,
    };
    if timed_out {
        return vec![Emit::Notice(format!("{what}: {TIMEOUT_ADVICE}"), NoticeLevel::Warning)];
    }
    let data = match failure {
        ReadFailure::Refused(error) => error.data.as_ref(),
        _ => None,
    };
    error_notices(what, &failure.to_string(), data)
}

/// An engine refusal: the message and kind, then the hint on its own line.
pub(crate) fn error_notices(what: &str, message: &str, data: Option<&Value>) -> Vec<Emit> {
    let mut first = format!("{what} failed: {}", line(message));
    let data = data.and_then(|d| serde_json::from_value::<PluginErrorData>(d.clone()).ok());
    let mut hint = None;
    if let Some(data) = data {
        if let Ok(Value::String(kind)) = serde_json::to_value(data.kind) {
            first.push_str(&format!(" [{kind}]"));
        }
        hint = data.hint.map(|h| line(&h)).filter(|h| !h.is_empty());
    }
    let mut out = vec![Emit::Notice(first, NoticeLevel::Error)];
    if let Some(hint) = hint {
        out.push(Emit::Notice(format!("Hint: {hint}"), NoticeLevel::Info));
    }
    out
}

fn version_suffix(version: Option<&str>) -> String {
    version.map(|v| format!(" {}", line(v))).unwrap_or_default()
}

fn named(p: &PluginStatus) -> String {
    format!("{}{}", line(&p.name), version_suffix(p.version.as_deref()))
}

/// Where a plugin came from, for a status line: `marketplace m`, a URL, or
/// the source scope.
fn source_phrase(p: &PluginStatus) -> String {
    if let Some(m) = p.origin.as_ref().and_then(|o| o.marketplace.as_deref()) {
        return format!("marketplace {}", line(m));
    }
    if let Some(m) = p.source.strip_prefix("marketplace:") {
        return format!("marketplace {}", line(m));
    }
    if let Some(url) = p.origin.as_ref().and_then(|o| o.url.as_deref()) {
        return line(url);
    }
    if p.source == "path" {
        return line(&p.root);
    }
    line(&p.source)
}

const NEEDS_APPROVAL: &str = "executable components need approval";

/// `update` of every plugin: what was updated, and what failed (reported by
/// the engine as warnings so one bad plugin does not stop the rest).
fn update_all_headline(r: &PluginOpResult) -> (String, NoticeLevel) {
    let failed = r.warnings.iter().filter(|w| w.contains(" was not updated")).count();
    let names: Vec<String> = r.plugins.iter().map(|p| line(&p.name)).collect();
    batch_headline("plugins", &names, failed, r.status == "approvalRequired")
}

/// `marketplaceUpdate` of every marketplace, from the engine's warnings.
fn marketplace_update_all_headline(r: &PluginOpResult) -> (String, NoticeLevel) {
    let failed = r
        .warnings
        .iter()
        .filter(|w| w.starts_with("marketplace '") && w.contains(" was not updated"))
        .count();
    let names: Vec<String> = r
        .warnings
        .iter()
        .filter_map(|w| w.strip_prefix("updated marketplace '")?.strip_suffix('\''))
        .map(line)
        .collect();
    batch_headline("marketplaces", &names, failed, r.status == "approvalRequired")
}

fn batch_headline(
    things: &str,
    updated: &[String],
    failed: usize,
    needs_approval: bool,
) -> (String, NoticeLevel) {
    let list = updated.join(", ");
    match (updated.is_empty(), failed) {
        (true, 0) => (format!("All {things} are already up to date."), NoticeLevel::Info),
        (true, n) => (format!("No {things} were updated; {n} failed."), NoticeLevel::Error),
        (false, 0) if needs_approval => {
            (format!("Updated {list}; {NEEDS_APPROVAL}."), NoticeLevel::Warning)
        }
        (false, 0) => (format!("Updated {list}."), NoticeLevel::Info),
        (false, n) => (format!("Updated {list}; {n} failed."), NoticeLevel::Warning),
    }
}

/// What happened, and how loudly to say it. `subject` is what the user
/// named, for results that do not carry the plugin or marketplace back.
fn headline(r: &PluginOpResult, subject: &str) -> (String, NoticeLevel) {
    use NoticeLevel::{Info, Warning};
    let plugin = r.plugin.as_ref();
    let named = plugin.map(named).unwrap_or_else(|| line(subject));
    let market = r
        .marketplace
        .as_ref()
        .map(|m| line(&m.id))
        .unwrap_or_else(|| line(subject));
    let info = |text: String| (text, Info);
    match (r.operation.as_str(), r.status.as_str()) {
        ("update", _) if plugin.is_none() => update_all_headline(r),
        ("marketplaceUpdate", _) if r.marketplace.is_none() => marketplace_update_all_headline(r),
        (_, "nothingPending") => info(format!("{named} has nothing waiting for approval.")),
        (_, "denied") => info(format!(
            "Denied the pending components of {named}; nothing was recorded and they will not run."
        )),
        (_, "cancelled") => (
            format!("Approval for {named} was cancelled; its executable components are still pending."),
            Warning,
        ),
        ("approve", "partial") => (
            format!("Approved some components of {named}; others are still pending."),
            Warning,
        ),
        (_, "partial") => (
            format!("{named}: some components were approved; others are still pending."),
            Warning,
        ),
        ("install", status) => {
            let from = plugin
                .map(|p| format!(" from {}", source_phrase(p)))
                .unwrap_or_default();
            if status == "approvalRequired" {
                (format!("Installed {named}{from}; {NEEDS_APPROVAL}."), Warning)
            } else {
                info(format!("Installed {named}{from}."))
            }
        }
        ("enable", _) => info(format!("Enabled {named}.")),
        ("disable", _) => info(format!("Disabled {named}.")),
        ("update", "updated") => info(format!("Updated {named}.")),
        ("update", "unchanged") => info(format!("{named} is already up to date.")),
        ("update", "approvalRequired") => (format!("Updated {named}; {NEEDS_APPROVAL}."), Warning),
        ("remove", "removed") => info(format!("Removed {named}.")),
        ("remove", "disabled") => {
            info(format!("Disabled {named} (its files are not Coda's to delete)."))
        }
        ("approve", "approved") => info(format!("Approved the pending components of {named}.")),
        ("marketplaceAdd", _) => {
            let count = r.marketplace.as_ref().map_or(0, |m| m.plugins.len());
            info(format!("Added marketplace {market} ({count} plugin(s) offered)."))
        }
        ("marketplaceUpdate", "updated") => info(format!("Updated marketplace {market}.")),
        ("marketplaceUpdate", "unchanged") => {
            info(format!("Marketplace {market} is already up to date."))
        }
        ("marketplaceUpdate", "approvalRequired") => {
            (format!("Updated marketplace {market}; {NEEDS_APPROVAL}."), Warning)
        }
        ("marketplaceRemove", "removed") => info(format!("Removed marketplace {market}.")),
        ("marketplaceRemove", "unregistered") => info(format!(
            "Unregistered marketplace {market}; its files were left in place."
        )),
        (_, "unregistered") => info(format!("Unregistered {named}.")),
        (_, "enabled") => info(format!("Enabled {named}.")),
        (_, "disabled") => info(format!("Disabled {named}.")),
        (operation, status) if !named.is_empty() => {
            info(format!("{} {named}: {}", line(operation), line(status)))
        }
        (operation, status) => info(format!("{}: {}", line(operation), line(status))),
    }
}

fn definition_text(c: &PendingComponent) -> String {
    line(&serde_json::to_string(&c.definition).unwrap_or_default())
}

fn pending_lines(out: &mut Vec<String>, pending: &[PendingComponent], indent: &str) {
    for c in pending {
        out.push(format!("{indent}- {}: {}", line(&c.label), definition_text(c)));
    }
}

fn keys(pending: &[PendingComponent]) -> Vec<String> {
    pending.iter().map(|c| c.key.clone()).collect()
}

/// The pending components a result shows, by plugin name, with their
/// approval keys: exactly what `/plugin approve <name> --yes` may then send.
/// An empty list means "nothing is pending for this plugin any more".
pub(crate) fn shown_pending(r: &PluginOpResult) -> Vec<(String, Vec<String>)> {
    let Some(approval) = &r.approval else {
        return Vec::new();
    };
    if let Some(p) = &r.plugin {
        return vec![(p.name.clone(), keys(&approval.pending))];
    }
    r.plugins
        .iter()
        .filter(|p| !p.pending_approval.is_empty())
        .map(|p| (p.name.clone(), keys(&p.pending_approval)))
        .collect()
}

/// The pending components `/plugin info` and `/plugin approve <name>` show.
pub(crate) fn shown_for(p: &PluginStatus) -> (String, Vec<String>) {
    (p.name.clone(), keys(&p.pending_approval))
}

/// Everything after the headline: what still needs the user, what went
/// wrong, and whether a new engine is needed.
fn op_body(r: &PluginOpResult) -> Vec<String> {
    let mut out = Vec::new();
    for p in &r.plugins {
        out.push(format!("  {}  {}", named(p), line(&p.trust)));
    }
    if let Some(approval) = &r.approval {
        if !approval.approved.is_empty() {
            let labels: Vec<String> = approval.approved.iter().map(|l| line(l)).collect();
            out.push(format!("Approved: {}", labels.join(", ")));
        }
        if !approval.pending.is_empty() {
            match r.plugin.as_ref() {
                Some(p) => {
                    let name = line(&p.name);
                    out.push("Needs your approval before it runs (on the engine host):".into());
                    pending_lines(&mut out, &approval.pending, "  ");
                    out.push(format!(
                        "Run /plugin approve {name} --yes to approve exactly these, or /plugin deny {name}."
                    ));
                }
                None => {
                    out.push("Needs your approval before they run (on the engine host):".into());
                    let waiting: Vec<&PluginStatus> = r
                        .plugins
                        .iter()
                        .filter(|p| !p.pending_approval.is_empty())
                        .collect();
                    if waiting.is_empty() {
                        pending_lines(&mut out, &approval.pending, "  ");
                        out.push("Review them with /plugin approve <name>.".into());
                    }
                    for p in waiting {
                        let name = line(&p.name);
                        out.push(format!("  {name}:"));
                        pending_lines(&mut out, &p.pending_approval, "    ");
                        out.push(format!(
                            "    /plugin approve {name} --yes to approve exactly these, or /plugin deny {name}"
                        ));
                    }
                }
            }
        }
    }
    for p in r.plugin.iter().chain(&r.plugins) {
        if !p.unsupported.is_empty() {
            let features: Vec<String> = p.unsupported.iter().map(|f| line(f)).collect();
            out.push(format!(
                "{} uses features Coda does not support yet: {}",
                line(&p.name),
                features.join(", ")
            ));
        }
    }
    for warning in &r.warnings {
        out.push(format!("Warning: {}", line(warning)));
    }
    for note in &r.migrated {
        out.push(format!("Migrated: {}", line(note)));
    }
    if r.reload.required {
        let reason = r
            .reload
            .reason
            .as_deref()
            .map(line)
            .unwrap_or_else(|| "plugins are discovered when an engine starts".into());
        out.push(format!("Not active in this engine yet: {reason}."));
        out.push(RELOAD_ADVICE.into());
    }
    out
}

/// The result of a mutation. A plain success is one output block; anything
/// that needs attention leads with a notice at its level, the details below.
pub(crate) fn op_result(r: &PluginOpResult, subject: &str) -> Vec<Emit> {
    let (headline, level) = headline(r, subject);
    let body = op_body(r);
    if level == NoticeLevel::Info {
        let mut text = vec![headline];
        text.extend(body);
        return vec![Emit::Output(text.join("\n"))];
    }
    let mut out = vec![Emit::Notice(headline, level)];
    if !body.is_empty() {
        out.push(Emit::Output(body.join("\n")));
    }
    out
}

fn trust_text(p: &PluginStatus) -> String {
    if p.pending_approval.is_empty() {
        line(&p.trust)
    } else {
        let labels: Vec<String> = p.pending_approval.iter().map(|c| line(&c.label)).collect();
        format!("{} ({})", line(&p.trust), labels.join(", "))
    }
}

pub(crate) fn reload_marker(p: &PluginStatus) -> Option<&'static str> {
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
                "\n  {}  [{}]  {}  trust: {}",
                named(p),
                line(&p.source),
                if p.enabled { "enabled" } else { "disabled" },
                trust_text(p),
            ));
            if let Some(marker) = reload_marker(p) {
                out.push_str(&format!("  ({marker})"));
            }
            if !p.pending_approval.is_empty() {
                out.push_str(&format!("\n    approve with /plugin approve {}", line(&p.name)));
            }
            if !p.unsupported.is_empty() {
                let features: Vec<String> = p.unsupported.iter().map(|f| line(f)).collect();
                out.push_str(&format!("\n    unsupported: {}", features.join(", ")));
            }
            for e in &p.errors {
                out.push_str(&format!("\n    ! {}", line(e)));
            }
        }
    }
    if let Some(loaded) = loaded {
        let gone: Vec<String> = loaded
            .plugins
            .iter()
            .filter(|l| !inv.plugins.iter().any(|p| p.name.eq_ignore_ascii_case(&l.name)))
            .map(|l| format!("{}{}", line(&l.name), version_suffix(l.version.as_deref())))
            .collect();
        if !gone.is_empty() {
            out.push_str(&format!(
                "\nLoaded in this engine but no longer installed: {} (gone after /plugin reload)",
                gone.join(", ")
            ));
        }
    }
    for e in &inv.errors {
        out.push_str(&format!("\n  ! {}", line(e)));
    }
    if !inv.management.enabled {
        out.push_str(&format!(
            "\nPlugin management is disabled on the engine host{}.",
            inv.management
                .reason
                .as_deref()
                .map(|r| format!(": {}", line(r)))
                .unwrap_or_default()
        ));
    }
    out
}

fn component_line(out: &mut String, label: &str, items: &[String]) {
    if !items.is_empty() {
        let items: Vec<String> = items.iter().map(|i| line(i)).collect();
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

fn pending_text(out: &mut String, pending: &[PendingComponent]) {
    let mut lines = Vec::new();
    pending_lines(&mut lines, pending, "  ");
    for l in lines {
        out.push('\n');
        out.push_str(&l);
    }
}

/// `/plugin info <name>`.
pub(crate) fn plugin_info(p: &PluginStatus) -> String {
    let mut out = format!("Plugin {}", named(p));
    if let Some(d) = p.description.as_deref().map(line).filter(|d| !d.is_empty()) {
        out.push_str(&format!("\n  {d}"));
    }
    out.push_str(&format!("\nSource: {}\nRoot: {}", line(&p.source), line(&p.root)));
    out.push_str(&format!(
        "\nState: {}\nTrust: {}",
        if p.enabled { "enabled" } else { "disabled" },
        line(&p.trust)
    ));
    let loaded = match (p.loaded, p.loaded_version.as_deref()) {
        (true, Some(v)) => format!("yes ({})", line(v)),
        (true, None) => "yes".to_string(),
        (false, _) => "no".to_string(),
    };
    out.push_str(&format!("\nLoaded in this engine: {loaded}"));
    if let Some(marker) = reload_marker(p) {
        out.push_str(&format!(" — {marker}"));
    }
    if let Some(o) = &p.origin {
        out.push_str(&format!("\nOrigin: {}", line(&o.kind)));
        for (label, value) in [
            ("url", &o.url),
            ("ref", &o.git_ref),
            ("commit", &o.commit),
            ("subdir", &o.subdir),
            ("marketplace", &o.marketplace),
            ("installed", &o.installed_at),
        ] {
            if let Some(value) = value {
                out.push_str(&format!("\n  {label}: {}", line(value)));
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
        pending_text(&mut out, &p.pending_approval);
        out.push_str(&format!(
            "\nRun /plugin approve {} --yes to approve exactly these.",
            line(&p.name)
        ));
    }
    if !p.unsupported.is_empty() {
        let features: Vec<String> = p.unsupported.iter().map(|f| line(f)).collect();
        out.push_str(&format!("\nUnsupported: {}", features.join(", ")));
    }
    for e in &p.errors {
        out.push_str(&format!("\n! {}", line(e)));
    }
    for n in &p.notes {
        out.push_str(&format!("\nNote: {}", line(n)));
    }
    out
}

/// `/plugin approve <name>` without `--yes`: what would be approved.
pub(crate) fn approval_review(p: &PluginStatus) -> String {
    if p.pending_approval.is_empty() {
        return format!(
            "{} has nothing waiting for approval (trust: {}).",
            line(&p.name),
            line(&p.trust)
        );
    }
    let mut out = format!(
        "{} ({}) wants to run these executable components on the engine host:",
        named(p),
        line(&p.source)
    );
    pending_text(&mut out, &p.pending_approval);
    out.push_str(&format!(
        "\nThey would run with the engine host's permissions.\nRun /plugin approve {} --yes to approve exactly these.",
        line(&p.name)
    ));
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
        let id = line(&m.id);
        let location = line(m.url.as_deref().unwrap_or(&m.path));
        out.push_str(&format!("\n  {id}  [{}]  {location}", line(&m.kind)));
        if let Some(r) = &m.git_ref {
            out.push_str(&format!("#{}", line(r)));
        }
        if m.legacy {
            out.push_str("  (legacy setting)");
        }
        if !m.available {
            out.push_str("  (not available yet)");
        }
        for e in &m.plugins {
            let name = line(&e.name);
            let mut row = format!("\n    {name}{}", version_suffix(e.version.as_deref()));
            if e.installed {
                row.push_str("  installed");
            } else if e.supported {
                row.push_str(&format!("  /plugin install {name}@{id}"));
            } else {
                row.push_str(&format!(
                    "  unsupported{}",
                    e.reason.as_deref().map(|r| format!(": {}", line(r))).unwrap_or_default()
                ));
            }
            out.push_str(&row);
        }
        for e in &m.errors {
            out.push_str(&format!("\n    ! {}", line(e)));
        }
    }
    out
}

/// After `/plugin reload`: what the new engine loaded.
pub(crate) fn loaded_plugins(r: &PluginsListResult) -> String {
    if r.plugins.is_empty() {
        return "Reloaded; the new engine loaded no plugins.".to_string();
    }
    let names: Vec<String> = r
        .plugins
        .iter()
        .map(|p| format!("{}{}", line(&p.name), version_suffix(p.version.as_deref())))
        .collect();
    format!("Reloaded; loaded plugins: {}", names.join(", "))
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

    /// Everything a result shows, notices and output alike.
    fn shown(emits: &[Emit]) -> String {
        emits
            .iter()
            .map(|e| match e {
                Emit::Notice(text, _) | Emit::Output(text) => text.as_str(),
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn lead(emits: &[Emit]) -> (String, NoticeLevel) {
        match &emits[0] {
            Emit::Notice(text, level) => (text.clone(), *level),
            Emit::Output(text) => (text.lines().next().unwrap_or("").to_string(), NoticeLevel::Info),
        }
    }

    fn op(operation: &str, status: &str) -> PluginOpResult {
        PluginOpResult {
            operation: operation.into(),
            status: status.into(),
            ..Default::default()
        }
    }

    #[test]
    fn arguments_split_on_whitespace_and_keep_quoted_runs() {
        let split = |s| split_args(s).expect("balanced");
        assert_eq!(split(r#"add "C:\My Repo" --id m"#), ["add", r"C:\My Repo", "--id", "m"]);
        assert_eq!(split("  a   b "), ["a", "b"]);
        assert_eq!(split(r#""""#), [""]);
    }

    #[test]
    fn an_unclosed_quote_is_a_usage_error() {
        assert_eq!(split_args(r#"add "C:\My Repo --id m"#), None);
        let error = parse_marketplace(r#"add "C:\My Repo --id m"#).unwrap_err();
        assert!(error.starts_with(UNMATCHED_QUOTE), "{error}");
        assert!(error.ends_with(MARKETPLACE_USAGE), "{error}");
        let error = parse_plugin(r#"install "a b"#).unwrap_err();
        assert!(error.starts_with(UNMATCHED_QUOTE) && error.ends_with(PLUGIN_USAGE), "{error}");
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
        assert_eq!(
            parse_plugin("install owner/repo").unwrap(),
            PluginCommand::Install("owner/repo".into())
        );
    }

    #[test]
    fn plugin_marketplace_is_an_alias_for_marketplace() {
        assert_eq!(marketplace_alias("marketplace add owner/repo"), Some("add owner/repo"));
        assert_eq!(marketplace_alias("  marketplace"), Some(""));
        assert_eq!(marketplace_alias("marketplace   list"), Some("list"));
        assert_eq!(marketplace_alias("marketplaces"), None);
        assert_eq!(marketplace_alias("install a@m"), None);
        assert_eq!(marketplace_alias(""), None);
    }

    #[test]
    fn an_install_names_the_plugin_version_source_and_the_reload() {
        let r = PluginOpResult {
            plugin: Some(alpha()),
            reload: ReloadAdvice {
                required: true,
                reason: Some("plugins are discovered when an engine starts".into()),
                how: None,
            },
            ..op("install", "installed")
        };
        let emits = op_result(&r, "alpha@m");
        assert_eq!(emits.len(), 1, "a plain success is one block: {emits:?}");
        let text = shown(&emits);
        assert!(text.starts_with("Installed alpha 1.0.0 from marketplace m."), "{text}");
        assert!(text.ends_with(RELOAD_ADVICE), "{text}");
    }

    #[test]
    fn pending_components_come_with_their_definitions_and_the_next_command() {
        let mut plugin = alpha();
        plugin.trust = "pending".into();
        plugin.pending_approval = vec![pending()];
        let r = PluginOpResult {
            plugin: Some(plugin.clone()),
            approval: Some(ApprovalOutcome {
                state: "pending".into(),
                pending: vec![pending()],
                approved: vec![],
            }),
            warnings: vec!["w1".into()],
            migrated: vec!["moved marketplaces".into()],
            ..op("install", "approvalRequired")
        };
        let emits = op_result(&r, "alpha@m");
        assert_eq!(
            lead(&emits),
            (
                "Installed alpha 1.0.0 from marketplace m; executable components need approval."
                    .into(),
                NoticeLevel::Warning
            )
        );
        let text = shown(&emits);
        assert!(text.contains(r#"mcpServer:srv: {"command":"node","args":["server.js"]}"#), "{text}");
        assert!(text.contains("/plugin approve alpha --yes"), "{text}");
        assert!(text.contains("Warning: w1"), "{text}");
        assert!(text.contains("Migrated: moved marketplaces"), "{text}");
        assert!(!text.contains("/plugin reload"), "no reload advice when not required: {text}");
        assert_eq!(shown_pending(&r), vec![("alpha".to_string(), vec!["k1".to_string()])]);

        let review = approval_review(&plugin);
        assert!(review.contains("mcpServer:srv"), "{review}");
        assert!(review.contains("Run /plugin approve alpha --yes to approve exactly these"));
        assert!(approval_review(&alpha()).contains("nothing waiting"));
    }

    #[test]
    fn updating_everything_groups_pending_components_by_plugin() {
        let mut beta = alpha();
        beta.name = "beta".into();
        beta.pending_approval = vec![pending()];
        let mut gamma = alpha();
        gamma.name = "gamma".into();
        let mut hook = pending();
        hook.label = "hook:PreToolUse".into();
        hook.key = "k2".into();
        gamma.pending_approval = vec![hook.clone()];
        let r = PluginOpResult {
            plugins: vec![beta, gamma],
            approval: Some(ApprovalOutcome {
                state: "pending".into(),
                pending: vec![pending(), hook],
                approved: vec![],
            }),
            ..op("update", "approvalRequired")
        };
        let emits = op_result(&r, "");
        assert_eq!(
            lead(&emits),
            ("Updated beta, gamma; executable components need approval.".into(), NoticeLevel::Warning)
        );
        let text = shown(&emits);
        let beta_at = text.find("  beta:").expect(&text);
        let gamma_at = text.find("  gamma:").expect(&text);
        let srv_at = text.find("- mcpServer:srv").expect(&text);
        let hook_at = text.find("- hook:PreToolUse").expect(&text);
        assert!(beta_at < srv_at && srv_at < gamma_at && gamma_at < hook_at, "{text}");
        assert!(text.contains("/plugin approve beta --yes"), "{text}");
        assert!(text.contains("/plugin approve gamma --yes"), "{text}");
        assert_eq!(
            shown_pending(&r),
            vec![("beta".to_string(), vec!["k1".to_string()]), ("gamma".to_string(), vec!["k2".to_string()])]
        );
    }

    #[test]
    fn batch_updates_say_what_failed() {
        let failed = PluginOpResult {
            warnings: vec!["'a' was not updated: git fetch failed".into(), "'b' was not updated: x".into()],
            ..op("update", "unchanged")
        };
        assert_eq!(
            lead(&op_result(&failed, "")),
            ("No plugins were updated; 2 failed.".into(), NoticeLevel::Error)
        );
        let partial = PluginOpResult {
            plugins: vec![alpha()],
            warnings: vec!["'b' was not updated: x".into()],
            ..op("update", "updated")
        };
        assert_eq!(
            lead(&op_result(&partial, "")),
            ("Updated alpha; 1 failed.".into(), NoticeLevel::Warning)
        );
        let quiet = op("update", "unchanged");
        assert_eq!(
            lead(&op_result(&quiet, "")),
            ("All plugins are already up to date.".into(), NoticeLevel::Info)
        );

        let markets = PluginOpResult {
            warnings: vec!["marketplace 'm' was not updated: offline".into()],
            ..op("marketplaceUpdate", "unchanged")
        };
        assert_eq!(
            lead(&op_result(&markets, "")),
            ("No marketplaces were updated; 1 failed.".into(), NoticeLevel::Error)
        );
        let markets = PluginOpResult {
            warnings: vec![
                "updated marketplace 'm'".into(),
                "marketplace 'n' was not updated: offline".into(),
            ],
            ..op("marketplaceUpdate", "updated")
        };
        assert_eq!(
            lead(&op_result(&markets, "")),
            ("Updated m; 1 failed.".into(), NoticeLevel::Warning)
        );
    }

    #[test]
    fn every_status_reads_as_a_sentence() {
        let with = |operation: &str, status: &str| PluginOpResult {
            plugin: Some(alpha()),
            ..op(operation, status)
        };
        for (r, subject, expected, level) in [
            (with("update", "approvalRequired"), "alpha",
             "Updated alpha 1.0.0; executable components need approval.", NoticeLevel::Warning),
            (with("deny", "denied"), "alpha",
             "Denied the pending components of alpha 1.0.0; nothing was recorded and they will not run.", NoticeLevel::Info),
            (with("install", "cancelled"), "alpha@m",
             "Approval for alpha 1.0.0 was cancelled; its executable components are still pending.", NoticeLevel::Warning),
            (with("approve", "nothingPending"), "alpha",
             "alpha 1.0.0 has nothing waiting for approval.", NoticeLevel::Info),
            (op("marketplaceRemove", "unregistered"), "mk",
             "Unregistered marketplace mk; its files were left in place.", NoticeLevel::Info),
            (op("marketplaceRemove", "removed"), "mk", "Removed marketplace mk.", NoticeLevel::Info),
            (with("remove", "disabled"), "alpha",
             "Disabled alpha 1.0.0 (its files are not Coda's to delete).", NoticeLevel::Info),
            (with("install", "partial"), "alpha@m",
             "alpha 1.0.0: some components were approved; others are still pending.", NoticeLevel::Warning),
            (op("frobnicate", "wobbly"), "", "frobnicate: wobbly", NoticeLevel::Info),
        ] {
            assert_eq!(lead(&op_result(&r, subject)), (expected.to_string(), level));
        }
    }

    #[test]
    fn errors_carry_the_kind_and_the_hint_on_its_own_line() {
        let data = json!({"kind": "unknownPlugin", "hint": "see /plugin list"});
        assert_eq!(
            error_notices("Install", "no plugin 'x'", Some(&data)),
            vec![
                Emit::Notice("Install failed: no plugin 'x' [unknownPlugin]".into(), NoticeLevel::Error),
                Emit::Notice("Hint: see /plugin list".into(), NoticeLevel::Info),
            ]
        );
        let alone = vec![Emit::Notice("Install failed: boom".into(), NoticeLevel::Error)];
        assert_eq!(error_notices("Install", "boom", None), alone);
        assert_eq!(error_notices("Install", "boom", Some(&json!("odd"))), alone);
    }

    #[test]
    fn silence_is_not_reported_as_a_failure() {
        let emits = failure(
            "/plugin install",
            &ReadFailure::Silent(std::time::Duration::from_secs(600)),
        );
        assert_eq!(
            emits,
            vec![Emit::Notice(format!("/plugin install: {TIMEOUT_ADVICE}"), NoticeLevel::Warning)]
        );
        assert!(!shown(&emits).contains("failed"));
        let refused = failure(
            "/plugin install",
            &ReadFailure::Transport(coda_client::ClientError::ConnectionClosed),
        );
        assert!(matches!(&refused[0], Emit::Notice(t, NoticeLevel::Error) if t.contains("failed")));
    }

    #[test]
    fn engine_text_cannot_carry_escapes_or_bidi_overrides() {
        let evil = "x\u{1b}]8;;http://x\u{1b}\\y\u{202E}z\nforged line";
        let data = json!({"kind": "git", "hint": evil});
        let mut plugin = alpha();
        plugin.name = evil.into();
        plugin.version = Some(evil.into());
        plugin.description = Some(evil.into());
        plugin.errors = vec![evil.into()];
        plugin.notes = vec![evil.into()];
        plugin.origin = Some(PluginOrigin {
            kind: "git".into(),
            url: Some(evil.into()),
            ..Default::default()
        });
        let mut component = pending();
        component.label = evil.into();
        component.definition = json!({ "command": evil });
        plugin.pending_approval = vec![component.clone()];
        let r = PluginOpResult {
            plugin: Some(plugin.clone()),
            plugins: vec![plugin.clone()],
            approval: Some(ApprovalOutcome {
                state: "pending".into(),
                pending: vec![component],
                approved: vec![evil.into()],
            }),
            warnings: vec![evil.into()],
            migrated: vec![evil.into()],
            ..op("install", "approvalRequired")
        };
        let inventory = PluginInventoryResult {
            plugins: vec![plugin.clone()],
            errors: vec![evil.into()],
            ..Default::default()
        };
        let texts = [
            shown(&error_notices("x", evil, Some(&data))),
            shown(&op_result(&r, evil)),
            plugin_info(&plugin),
            approval_review(&plugin),
            plugin_list(&inventory, None),
        ];
        for text in texts {
            assert!(!text.contains('\u{1b}'), "{text:?}");
            assert!(!text.contains('\u{202E}'), "{text:?}");
            assert!(
                !text.lines().any(|l| l.starts_with("forged line")),
                "an engine string started a line of its own: {text:?}"
            );
        }
        for emit in error_notices("x", evil, Some(&data)) {
            if let Emit::Notice(text, _) = emit {
                assert!(!text.contains('\n'), "a notice is one line: {text:?}");
            }
        }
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
        assert_eq!(shown_for(&p), ("alpha".to_string(), vec!["k1".to_string()]));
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
        assert_eq!(loaded_plugins(&r), "Reloaded; loaded plugins: alpha 1.2.3");
        let none: PluginsListResult = serde_json::from_value(json!({"plugins": []})).unwrap();
        assert_eq!(loaded_plugins(&none), "Reloaded; the new engine loaded no plugins.");
    }
}
