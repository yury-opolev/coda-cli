//! Permission rules of `settings.json`: what they say, and which calls they match.
//!
//! - `web_fetch` is each call of that tool. `*` in the name stands for any text: `mcp__github_*`.
//! - `run_command(git push*)` is each command that the pattern covers; `*` stands for any text.
//! - `run_command(git:*)` is `git` alone or with arguments, but not `gitk`. `git *` is the same.
//! - `run_command(git)`, without a star, is each command that starts so, also `gitk`.
//!
//! A pattern is compared with each part of a command line, see [`super::command_text`]. Deny takes the
//! widest reading of it and allow the narrowest.

use std::cell::OnceCell;
use std::fmt;
use std::sync::{PoisonError, RwLock};

use serde_json::Value;

use super::command_text::{self, Shell};

/// The one tool whose rules can have a pattern.
pub const COMMAND_TOOL: &str = "run_command";

/// A single allow or deny rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionRule {
    pub tool_name: String,
    /// `None`: each call.
    pub arg_pattern: Option<String>,
}

/// Why a text is no rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleError {
    /// The tool that it names all the same.
    pub tool_name: Option<String>,
    pub reason: &'static str,
}

impl PermissionRule {
    pub fn parse(rule: &str) -> Result<Self, RuleError> {
        let rule = rule.trim();
        let (name, pattern) = match rule.split_once('(') {
            Some((name, rest)) => (name.trim(), Some(rest)),
            None => (rule, None),
        };
        if name.is_empty() || name.contains(|c: char| c.is_whitespace() || c.is_control() || c == ')') {
            return Err(RuleError { tool_name: None, reason: "it has no usable tool name" });
        }
        let wrong = |reason| RuleError { tool_name: Some(name.to_owned()), reason };
        let arg_pattern = match pattern {
            None => None,
            Some(_) if !name.eq_ignore_ascii_case(COMMAND_TOOL) => {
                return Err(wrong("only run_command can have a pattern in brackets"));
            }
            Some(rest) => {
                let pattern = rest.strip_suffix(')').ok_or_else(|| wrong("it does not end with \")\""))?;
                let pattern = command_text::collapse(pattern);
                if pattern.is_empty() {
                    return Err(wrong("the brackets are empty"));
                }
                Some(pattern)
            }
        };
        Ok(Self { tool_name: name.to_owned(), arg_pattern })
    }

    /// The canonical text.
    pub fn to_rule_string(&self) -> String {
        self.to_string()
    }

    /// Whether the rule is about this tool.
    pub fn names(&self, tool_name: &str) -> bool {
        covers(&self.tool_name.to_lowercase(), &tool_name.to_lowercase())
    }

    /// `None`: the rule holds for each command.
    fn pattern(&self) -> Option<&str> {
        self.arg_pattern.as_deref().filter(|pattern| !["*", ":*"].contains(pattern))
    }
}

impl fmt::Display for PermissionRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.arg_pattern {
            None => f.write_str(&self.tool_name),
            Some(pattern) => write!(f, "{}({pattern})", self.tool_name),
        }
    }
}

/// Is `text` what `glob` says? `*` stands for any text, also for none.
fn covers(glob: &str, text: &str) -> bool {
    let mut pieces = glob.split('*');
    let first = pieces.next().unwrap_or_default();
    let Some(mut rest) = text.strip_prefix(first) else { return false };
    let Some(last) = pieces.next_back() else { return rest.is_empty() };
    for piece in pieces {
        let Some(at) = rest.find(piece) else { return false };
        rest = &rest[at + piece.len()..];
    }
    rest.ends_with(last)
}

/// The globs for what a pattern says.
fn globs(pattern: &str) -> Vec<String> {
    let words = pattern.strip_suffix(":*").or_else(|| pattern.strip_suffix(" *"));
    match words {
        Some(words) => vec![words.to_owned(), format!("{words} *")],
        None if pattern.contains('*') => vec![pattern.to_owned()],
        None => vec![format!("{pattern}*")],
    }
}

/// A deny pattern, also without its quotes and with the bare name of its program. In lower case.
fn spellings(pattern: &str) -> Vec<String> {
    let pattern = pattern.to_lowercase();
    let bare = pattern.replace(['"', '\''], "");
    let end = [" ", "*", ":*"].iter().filter_map(|end| bare.find(end)).min().unwrap_or(bare.len());
    let (first, rest) = bare.split_at(end);
    vec![command_text::program(first) + rest, pattern, bare]
}

fn lower_first_word(text: &str) -> String {
    let (first, rest) = text.split_at(text.find(' ').unwrap_or(text.len()));
    first.to_lowercase() + rest
}

/// What the tool would run.
fn command_of(input_json: &str) -> Option<String> {
    let input: Value = serde_json::from_str(input_json).ok()?;
    Some(input.get("command")?.as_str()?.to_owned())
}

/// The rules that hold in a session. Rules can come, but none can go.
#[derive(Default)]
pub struct PermissionRuleStore(RwLock<Rules>);

#[derive(Default)]
struct Rules {
    allow: Vec<PermissionRule>,
    deny: Vec<PermissionRule>,
}

impl PermissionRuleStore {
    pub fn new(
        allow: impl IntoIterator<Item = PermissionRule>,
        deny: impl IntoIterator<Item = PermissionRule>,
    ) -> Self {
        Self(RwLock::new(Rules { allow: allow.into_iter().collect(), deny: deny.into_iter().collect() }))
    }

    pub fn add_allow(&self, rules: impl IntoIterator<Item = PermissionRule>) {
        self.0.write().unwrap_or_else(PoisonError::into_inner).allow.extend(rules);
    }

    pub fn add_deny(&self, rules: impl IntoIterator<Item = PermissionRule>) {
        self.0.write().unwrap_or_else(PoisonError::into_inner).deny.extend(rules);
    }

    /// The deny rule that refuses this call.
    pub fn refused_by(&self, tool_name: &str, input_json: &str) -> Option<String> {
        self.refused_in(Shell::of_the_tool(), tool_name, input_json)
    }

    /// Whether the allow rules cover all of this call. A deny rule still wins.
    pub fn allows(&self, tool_name: &str, input_json: &str) -> bool {
        self.allows_in(Shell::of_the_tool(), tool_name, input_json)
    }

    fn refused_in(&self, shell: Shell, tool_name: &str, input_json: &str) -> Option<String> {
        let rules = self.0.read().unwrap_or_else(PoisonError::into_inner);
        // Read once, and only for a rule that needs it.
        let commands = OnceCell::new();
        rules.deny.iter().filter(|rule| rule.names(tool_name)).find_map(|rule| {
            let Some(pattern) = rule.pattern() else { return Some(rule.to_string()) };
            let read = || command_of(input_json).map(|command| command_text::every_command(&command, shell));
            let commands = commands.get_or_init(read).as_ref()?;
            let globs: Vec<_> = spellings(pattern).iter().flat_map(|pattern| globs(pattern)).collect();
            let is_covered = |text: &String| {
                let text = text.to_lowercase();
                globs.iter().any(|glob| covers(glob, &text))
            };
            // A star does not reach over the end of a command, unless the rule itself names two.
            let lines = if command_text::has_separator(pattern) { &commands.lines[..] } else { &[] };
            if commands.texts.iter().chain(lines).any(is_covered) {
                Some(rule.to_string())
            } else {
                (!commands.is_complete).then(|| format!("{rule}, because this command line cannot be checked"))
            }
        })
    }

    fn allows_in(&self, shell: Shell, tool_name: &str, input_json: &str) -> bool {
        let rules = self.0.read().unwrap_or_else(PoisonError::into_inner);
        let rules: Vec<_> = rules.allow.iter().filter(|rule| rule.names(tool_name)).collect();
        if rules.iter().any(|rule| rule.pattern().is_none()) {
            return true;
        }
        let globs: Vec<_> = rules.iter().filter_map(|rule| rule.pattern()).flat_map(globs).collect();
        let globs: Vec<_> = globs.iter().map(|glob| lower_first_word(glob)).collect();
        let is_covered = |command: &String| {
            let command = lower_first_word(command);
            globs.iter().any(|glob| covers(glob, &command))
        };
        !globs.is_empty()
            && command_of(input_json)
                .and_then(|command| command_text::plain_commands(&command, shell))
                .is_some_and(|commands| commands.iter().all(is_covered))
    }
}

#[cfg(test)]
mod tests;