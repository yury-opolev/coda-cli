//! The person's permission rules: `permissions.allow` and `permissions.deny` of `settings.json`.
//!
//! They are read once, when the engine starts, as the hooks are. No text and no question changes them
//! while it runs.
//!
//! - `~/.coda/settings.json` is the person's own: both lists count.
//! - `<project>/.coda/settings.json` came with a folder: only its deny rules count. There is no trust that
//!   the person gives to such a file as a whole. Of hooks each one is trusted by its content, and an MCP
//!   tool is asked for all the same.
//!
//! A rule that cannot be read is told of. A deny rule does not go away with its mistake: as long as its
//! tool can be read, each call of that tool is refused.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use coda_agent::events::{AgentEvent, AgentSink};
use coda_agent::permission::rules::COMMAND_TOOL;
use coda_agent::permission::{
    AllowRules, AllowRulesPrompt, DenyRulesPrompt, ModePermissionPrompt, OwnWork, PermissionModeState,
    PermissionPrompt, PermissionRule, PermissionRuleStore, Refusal, RuleError,
};
use serde_json::Value;

use crate::sink::ServeSink;

/// More of them say nothing new.
const MAX_WARNINGS: usize = 8;

/// What was read, and what the person is told of it.
pub(crate) struct Read {
    pub(crate) rules: Arc<PermissionRuleStore>,
    pub(crate) warnings: Vec<String>,
}

pub(crate) fn user_file() -> PathBuf {
    coda_auth::coda_dir().join("settings.json")
}

/// The rules of the person in `user` and of the folder `project`. `tools` are the names of the engine's tools.
pub(crate) fn read(user: &Path, project: &Path, tools: &[String]) -> Read {
    let mut reader = Reader { allow: Vec::new(), deny: Vec::new(), warnings: Vec::new(), tools };
    reader.file(user, None);
    let of_project = project.join(".coda").join("settings.json");
    let is_same = || Some(user.canonicalize().ok()? == of_project.canonicalize().ok()?);
    if is_same() != Some(true) {
        reader.file(&of_project, Some(user));
    }
    let Reader { allow, deny, mut warnings, .. } = reader;
    if let Some(more) = warnings.len().checked_sub(MAX_WARNINGS).filter(|&more| more > 0) {
        warnings.truncate(MAX_WARNINGS);
        warnings.push(format!("And {more} more warnings about permission rules."));
    }
    Read { rules: Arc::new(PermissionRuleStore::new(allow, deny)), warnings }
}

struct Reader<'a> {
    allow: Vec<PermissionRule>,
    deny: Vec<PermissionRule>,
    warnings: Vec<String>,
    tools: &'a [String],
}

impl Reader<'_> {
    /// `own` is the person's file, when this is another one.
    fn file(&mut self, path: &Path, own: Option<&Path>) {
        let file = shown(&path.display().to_string());
        let permissions = match permissions(path) {
            Ok(permissions) => permissions,
            Err(reason) => {
                return self.warnings.push(format!("{file} {reason}, so no permission rule of it counts."));
            }
        };
        for rule in rules_of(&permissions, "deny") {
            self.deny_rule(&file, rule);
        }
        let allow = rules_of(&permissions, "allow");
        if let Some(own) = own {
            if !allow.is_empty() {
                let own = shown(&own.display().to_string());
                self.warnings.push(format!(
                    "The permissions.allow of {file} do not count: the file came with the project. Put what you want \
                     to allow into {own}."
                ));
            }
            return;
        }
        for rule in allow {
            match parsed(rule) {
                Ok(rule) => self.allow.push(rule),
                Err((text, error)) => self.warnings.push(format!(
                    "{file}: permissions.allow: {text} is no rule: {}. It does not count.",
                    error.reason
                )),
            }
        }
    }

    fn deny_rule(&mut self, file: &str, rule: &Value) {
        let (rule, mistake) = match parsed(rule) {
            Ok(rule) => (rule, None),
            Err((text, error)) => {
                let Some(tool_name) = error.tool_name else {
                    return self.warnings.push(format!(
                        "{file}: permissions.deny: {text} is no rule: {}. It refuses nothing.",
                        error.reason
                    ));
                };
                (PermissionRule { tool_name, arg_pattern: None }, Some((text, error.reason)))
            }
        };
        // The tools of an MCP server come later.
        let is_known = rule.tool_name.to_lowercase().starts_with("mcp__") || self.tools.iter().any(|tool| rule.names(tool));
        let name = shown(&rule.tool_name);
        if !is_known {
            self.warnings.push(format!(
                "{file}: permissions.deny: there is no tool {name} here, so its rule refuses nothing. The tool for \
                 commands is {COMMAND_TOOL}."
            ));
        } else if let Some((text, reason)) = mistake {
            self.warnings.push(format!(
                "{file}: permissions.deny: {text} is no rule: {reason}. Until you correct it, each call of {name} is \
                 refused."
            ));
        }
        self.deny.push(rule);
    }
}

/// The `permissions` of a settings file. An error says what is wrong with the file.
fn permissions(path: &Path) -> Result<Value, &'static str> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Value::Null),
        Err(_) => return Err("cannot be read"),
    };
    let settings: Value =
        serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|_| "is no valid JSON")?;
    let settings = settings.as_object().ok_or("is no JSON object")?;
    match settings.get("permissions") {
        Some(permissions @ (Value::Object(_) | Value::Null)) => Ok(permissions.clone()),
        Some(_) => Err("has \"permissions\" that are no JSON object"),
        None => Ok(Value::Null),
    }
}

/// One rule without the brackets of a list is a list too.
fn rules_of<'a>(permissions: &'a Value, list: &str) -> Vec<&'a Value> {
    match &permissions[list] {
        Value::Null => Vec::new(),
        Value::Array(rules) => rules.iter().collect(),
        rule => vec![rule],
    }
}

/// An error has the rule as the person reads it.
fn parsed(rule: &Value) -> Result<PermissionRule, (String, RuleError)> {
    let Some(text) = rule.as_str() else {
        return Err((shown(&rule.to_string()), RuleError { tool_name: None, reason: "it is no text" }));
    };
    PermissionRule::parse(text).map_err(|error| (format!("\"{}\"", shown(text)), error))
}

/// `text` in one line, without anything that could repaint a terminal.
fn shown(text: &str) -> String {
    // An excerpt of a command has up to 100 and its dots.
    const MAX: usize = 110;
    let is_hidden = |c: char| {
        c.is_control() || matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{e0000}'..='\u{e007f}')
    };
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ").replace(is_hidden, "\u{fffd}");
    match text.char_indices().nth(MAX) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}

/// The line for the person about a call that a rule refused. `who` is empty for the main agent.
pub(crate) fn refusal_line(refusal: &Refusal<'_>, who: &str) -> String {
    let input: Value = serde_json::from_str(refusal.input_json).unwrap_or_default();
    let what = refusal.part.or(input["command"].as_str()).unwrap_or(refusal.tool_name);
    let who = if who.is_empty() { String::new() } else { format!(" to {who}") };
    format!("Refused{who} by the rule {}: {}", shown(refusal.rule), shown(what))
}

/// Everything that decides about a call, apart from a goal and from the waiver for the bridge.
#[derive(Clone)]
pub(crate) struct Approvals {
    pub(crate) rules: Arc<PermissionRuleStore>,
    pub(crate) mode: Arc<PermissionModeState>,
    /// Asks the person.
    pub(crate) asks: Arc<dyn PermissionPrompt>,
    pub(crate) sink: Arc<ServeSink>,
}

impl Approvals {
    pub(crate) fn allow_rules(&self, work: &OwnWork) -> AllowRules {
        AllowRules::new(Arc::clone(&self.rules), work.clone())
    }

    /// The mode, and where it asks, the allow rules and then the person.
    pub(crate) fn inner(&self, work: &OwnWork) -> Arc<dyn PermissionPrompt> {
        let asks = Arc::new(AllowRulesPrompt::new(self.allow_rules(work), Arc::clone(&self.asks)));
        Arc::new(ModePermissionPrompt::new_with_state(Arc::clone(&self.mode), Some(asks)))
    }

    /// For a subagent or a scheduled run.
    pub(crate) fn of_helper(&self, work: &OwnWork) -> Arc<dyn PermissionPrompt> {
        let tell = self.tells("a subagent or a scheduled run");
        Arc::new(DenyRulesPrompt::new(Arc::clone(&self.rules), tell, self.inner(work)))
    }

    /// One line for the person about each call that a deny rule refuses. `who` is empty for the main agent.
    pub(crate) fn tells(&self, who: &'static str) -> impl Fn(&Refusal<'_>) + Send + Sync + 'static {
        let sink = Arc::clone(&self.sink);
        move |refusal| {
            let message = refusal_line(refusal, who);
            sink.emit(AgentEvent::Notice { kind: "permissionRuleRefused".into(), message });
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    struct Files {
        dir: tempfile::TempDir,
    }

    impl Files {
        fn new(user: &str, project: &str) -> Self {
            let files = Self { dir: tempfile::tempdir().unwrap() };
            for (path, text) in [(files.user(), user), (files.project().join(".coda/settings.json"), project)] {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                if !text.is_empty() {
                    std::fs::write(path, text).unwrap();
                }
            }
            files
        }

        fn user(&self) -> PathBuf {
            self.dir.path().join("home/.coda/settings.json")
        }

        fn project(&self) -> PathBuf {
            self.dir.path().join("project")
        }

        fn read(&self) -> Read {
            read(&self.user(), &self.project(), &["run_command", "write_file", "web_fetch"].map(str::to_owned))
        }
    }

    fn permissions(permissions: Value) -> String {
        json!({ "permissions": permissions }).to_string()
    }

    fn command(text: &str) -> String {
        json!({ "command": text }).to_string()
    }

    #[test]
    fn no_file_and_no_rules_are_nothing_to_tell() {
        for text in ["", "{}", r#"{"permissions":{}}"#, r#"{"permissions":null}"#, r#"{"permissions":{"deny":[]}}"#] {
            let read = Files::new(text, text).read();
            assert!(read.warnings.is_empty(), "{text}: {:?}", read.warnings);
            assert!(read.rules.refused_by("run_command", "{}").is_none());
        }
    }

    #[test]
    fn the_persons_file_has_both_lists_and_a_folder_only_deny() {
        let user = permissions(json!({ "allow": ["run_command(git status*)"], "deny": ["web_fetch"] }));
        let project = permissions(json!({ "allow": ["write_file", "run_command(npm*)"], "deny": ["run_command(git push*)"] }));
        let files = Files::new(&format!("\u{feff}{user}"), &project);
        let read = files.read();
        assert!(read.rules.allows("run_command", &command("git status")));
        assert!(!read.rules.allows("run_command", &command("npm test")));
        assert!(!read.rules.allows("write_file", "{}"));
        assert!(read.rules.refused_by("web_fetch", "{}").is_some());
        assert!(read.rules.refused_by("run_command", &command("git push")).is_some());
        let [warning] = &read.warnings[..] else { panic!("{:?}", read.warnings) };
        let own_file = files.user().display().to_string();
        for part in ["project", "allow", "do not count", &own_file] {
            assert!(warning.contains(part), "{warning}");
        }
    }

    #[test]
    fn the_same_file_is_the_persons() {
        let files = Files::new(&permissions(json!({ "allow": ["write_file"] })), "");
        let read = read(&files.user(), &files.dir.path().join("home"), &["write_file".to_owned()]);
        assert!(read.warnings.is_empty(), "{:?}", read.warnings);
        assert!(read.rules.allows("write_file", "{}"));
    }

    #[test]
    fn a_broken_deny_rule_refuses_its_whole_tool_and_says_so() {
        for rule in [json!("run_command(git push*"), json!("write_file(src/*)")] {
            let text = permissions(json!({ "deny": [rule] }));
            for (user, project) in [(text.as_str(), ""), ("", text.as_str())] {
                let read = Files::new(user, project).read();
                let [warning] = &read.warnings[..] else { panic!("{:?}", read.warnings) };
                let tool = rule.as_str().unwrap().split_once('(').unwrap().0;
                assert!(read.rules.refused_by(tool, &command("ls")).is_some(), "{rule}");
                for part in ["permissions.deny", rule.as_str().unwrap(), "each call of", tool] {
                    assert!(warning.contains(part), "{warning}");
                }
            }
        }
        for rule in [json!(7), json!(""), json!("(x)"), json!({ "tool": "x" })] {
            let read = Files::new(&permissions(json!({ "deny": [rule, "web_fetch"] })), "").read();
            let [warning] = &read.warnings[..] else { panic!("{:?}", read.warnings) };
            assert!(warning.contains("refuses nothing"), "{warning}");
            assert!(read.rules.refused_by("web_fetch", "{}").is_some(), "the others hold");
        }
    }

    #[test]
    fn a_broken_allow_rule_allows_nothing_and_says_so() {
        let read = Files::new(&permissions(json!({ "allow": ["run_command(ls", 3] })), "").read();
        assert!(!read.rules.allows("run_command", &command("ls")));
        assert_eq!(read.warnings.len(), 2);
        assert!(read.warnings.iter().all(|warning| warning.contains("does not count")), "{:?}", read.warnings);
    }

    #[test]
    fn a_rule_for_a_tool_that_is_not_there_is_told_of() {
        let deny = json!(["Bash(git push*)", "shell", "web_*", "Web_Fetch", "mcp__later__x", "mcp__*", "foo_*"]);
        let read = Files::new(&permissions(json!({ "deny": deny })), "").read();
        assert_eq!(read.warnings.len(), 3, "{:?}", read.warnings);
        for (warning, name) in read.warnings.iter().zip(["Bash", "shell", "foo_*"]) {
            assert!(warning.contains(name) && warning.contains("no tool"), "{warning}");
            assert!(warning.contains("run_command"), "{warning}");
        }
    }

    #[test]
    fn a_file_or_a_list_that_cannot_be_read_is_told_of() {
        let text = permissions(json!({ "deny": "web_fetch" }));
        let read = Files::new(&text, "").read();
        assert!(read.warnings.is_empty() && read.rules.refused_by("web_fetch", "{}").is_some(), "one rule is a list too");
        for broken in ["{ not json", "[]", r#"{"permissions":["deny"]}"#] {
            for (user, project) in [(broken, ""), ("", broken)] {
                let read = Files::new(user, project).read();
                let [warning] = &read.warnings[..] else { panic!("{broken}: {:?}", read.warnings) };
                assert!(warning.contains("settings.json") && warning.contains("no permission rule"), "{warning}");
            }
        }
        let files = Files::new("", "");
        std::fs::create_dir_all(files.user()).unwrap();
        assert_eq!(files.read().warnings.len(), 1);
    }

    #[test]
    fn a_folder_cannot_flood_or_repaint_the_terminal() {
        let rules: Vec<_> = (0..50).map(|n| format!("x{n}\u{1b}[2J\n{}(", "y".repeat(500))).collect();
        let read = Files::new("", &permissions(json!({ "deny": rules }))).read();
        assert_eq!(read.warnings.len(), MAX_WARNINGS + 1);
        for warning in &read.warnings {
            assert!(warning.chars().count() < 500 && !warning.contains(char::is_control), "{warning:?}");
        }
    }

    #[test]
    fn the_line_about_a_refusal_names_the_rule_and_the_command() {
        let input = command("git push\norigin \u{1b}[2J");
        let rule = "run_command(git push*)";
        let refusal = Refusal { tool_name: "run_command", input_json: &input, rule, part: None };
        let line = refusal_line(&refusal, "");
        assert!(line.contains("run_command(git push*)") && line.contains("git push origin"), "{line}");
        assert!(!line.contains(char::is_control), "{line:?}");
        let refusal = Refusal { tool_name: "run_command", input_json: &input, rule, part: Some("git push x\u{1b}") };
        assert_eq!(refusal_line(&refusal, ""), format!("Refused by the rule {rule}: git push x\u{fffd}"));
        let refusal = Refusal { tool_name: "web_fetch", input_json: "{}", rule: "web_*", part: None };
        let line = refusal_line(&refusal, "a subagent or a schedule");
        assert!(line.contains("web_fetch") && line.contains("web_*") && line.contains("a subagent"), "{line}");
    }
}
