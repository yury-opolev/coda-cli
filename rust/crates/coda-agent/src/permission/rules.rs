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
    place(glob, text).is_some()
}

/// Where the first and the last fixed part of `glob` stand in `text`, and where the last one ends.
fn place(glob: &str, text: &str) -> Option<(usize, usize, usize)> {
    let pieces: Vec<&str> = glob.split('*').collect();
    let (first, last) = (pieces[0], pieces[pieces.len() - 1]);
    if pieces.len() == 1 {
        return (glob == text).then_some((0, 0, text.len()));
    }
    let mut at = text.starts_with(first).then_some(first.len())?;
    let mut found = vec![(0, first)];
    for piece in &pieces[1..pieces.len() - 1] {
        let start = at + text[at..].find(piece)?;
        at = start + piece.len();
        found.push((start, piece));
    }
    if !text[at..].ends_with(last) {
        return None;
    }
    found.push((text.len() - last.len(), last));
    let mut found = found.into_iter().filter(|(_, piece)| !piece.is_empty());
    let (start, piece) = found.next().unwrap_or_default();
    let (last_start, last) = found.next_back().unwrap_or((start, piece));
    Some((start, last_start, last_start + last.len()))
}

/// What of `text` the person is shown: the place that matched. `lower` is the same text in lower case.
fn excerpt(text: &str, lower: &str, place: (usize, usize, usize)) -> String {
    const WIDTH: usize = 100;
    const BEFORE: usize = 20;
    const HALF: usize = WIDTH / 2 - 2;
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= WIDTH {
        return text.to_owned();
    }
    let index = |at: usize| lower[..at].chars().count().min(chars.len());
    let (start, last_start, end) = (index(place.0), index(place.1), index(place.2));
    let cut = |from: usize, width: usize| -> String {
        let to = (from + width).min(chars.len());
        let shown: String = chars[from..to].iter().collect();
        shown + if to < chars.len() { "…" } else { "" }
    };
    let from = start.saturating_sub(BEFORE);
    let before = if from > 0 { "…" } else { "" };
    if end - from <= WIDTH {
        return format!("{before}{}", cut(from, WIDTH));
    }
    format!("{before}{}{}", cut(from, HALF), cut(last_start.saturating_sub(1), HALF))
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
    let mut all = vec![command_text::program(first) + rest, bare, pattern];
    all.dedup();
    all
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

/// What a deny rule says about a call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub rule: String,
    /// What of a command line the rule matched, when it has a pattern.
    pub part: Option<String>,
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
    pub fn refused_by(&self, tool_name: &str, input_json: &str) -> Option<Refused> {
        self.refused_in(Shell::of_the_tool(), tool_name, input_json)
    }

    /// Whether the allow rules cover all of this call. A deny rule still wins.
    pub fn allows(&self, tool_name: &str, input_json: &str) -> bool {
        self.allows_in(Shell::of_the_tool(), tool_name, input_json)
    }

    fn refused_in(&self, shell: Shell, tool_name: &str, input_json: &str) -> Option<Refused> {
        let rules = self.0.read().unwrap_or_else(PoisonError::into_inner);
        // Read once, and only for a rule that needs it.
        let commands = OnceCell::new();
        rules.deny.iter().filter(|rule| rule.names(tool_name)).find_map(|rule| {
            let Some(pattern) = rule.pattern() else { return Some(Refused { rule: rule.to_string(), part: None }) };
            let read = || {
                let commands = command_text::every_command(&command_of(input_json)?, shell);
                let with_lower = |texts: Vec<String>| -> Vec<(String, String)> {
                    texts.into_iter().map(|text| (text.to_lowercase(), text)).collect()
                };
                Some((with_lower(commands.texts), with_lower(commands.lines), commands.is_complete))
            };
            let (texts, lines, is_complete) = commands.get_or_init(read).as_ref()?;
            let globs: Vec<_> = spellings(pattern).iter().flat_map(|pattern| globs(pattern)).collect();
            let part = |(lower, text): &(String, String)| {
                globs.iter().find_map(|glob| Some(excerpt(text, lower, place(glob, lower)?)))
            };
            // A star does not reach over the end of a command, unless the rule itself names two.
            let lines = if command_text::has_separator(pattern) { &lines[..] } else { &[] };
            if let Some(part) = texts.iter().chain(lines).find_map(part) {
                Some(Refused { rule: rule.to_string(), part: Some(part) })
            } else {
                (!is_complete).then(|| Refused {
                    rule: format!("{rule}, because this command line cannot be checked"),
                    part: None,
                })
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