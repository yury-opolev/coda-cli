//! The name of the session. Only the person gives it: with `coda --name`, `/remote-control --name` and
//! `/remote-rename`.
//!
//! A new chat gets it from the greeting of the connection. A chat that was there keeps its own name
//! until it is told once: told again at each connection, it would lose the name that the person gave it
//! in push-messenger.

use coda_proto::messages::InitializeResult;
use coda_proto::requests::SetSessionNameParams;

use super::*;

const RENAME: &str = "Usage: /remote-rename \"New name\"";
const NOT_CONNECTED: &str = "This session is not connected. Run /remote-control --name \"New name\".";
const RENAME_THERE: &str = "The chat keeps its name. Rename it in push-messenger.";

/// The chat of `session` may not have the name of the session yet.
pub(super) struct Untold {
    session: String,
    /// The chat has another name for sure. Else only one that was there before the greeting has.
    is_renamed: bool,
}

/// The session that the engine resumed, and its name. It is checked here too: another engine can answer.
pub(in crate::app) fn named_by(initialized: &InitializeResult) -> Option<(String, String)> {
    let name = coda_proto::session_name(initialized.session_name.as_deref()?).ok()?;
    Some((initialized.session_id.clone(), name))
}

/// The first word, and what comes after it.
pub(super) fn take_word(text: &str) -> (&str, &str) {
    let text = text.trim_start();
    text.split_at(text.find(char::is_whitespace).unwrap_or(text.len()))
}

/// The text in quotes at the start, and what comes after it. `None`: the quotes do not end, or
/// something follows them at once.
fn take_quoted(text: &str) -> Option<(&str, &str)> {
    let (name, rest) = text.strip_prefix('"')?.split_once('"')?;
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then_some((name, rest))
}

/// A name in quotes, or the text up to the next option.
pub(super) fn take_name(text: &str) -> Option<(&str, &str)> {
    let text = text.trim_start();
    if text.starts_with('"') {
        return take_quoted(text);
    }
    let mut rest = text;
    loop {
        let (word, after) = take_word(rest);
        let is_option = word.strip_prefix("--").is_some_and(|name| name.starts_with(char::is_alphabetic));
        if word.is_empty() || is_option {
            return Some(text.split_at(text.len() - rest.trim_start().len()));
        }
        rest = after;
    }
}

/// The name in the words of `/remote-rename`: in quotes, or all of them.
fn whole_name(args: &str) -> Option<&str> {
    let args = args.trim();
    if args.starts_with('"') {
        return take_quoted(args).filter(|(_, rest)| rest.is_empty()).map(|(name, _)| name);
    }
    (!args.is_empty()).then_some(args)
}

impl App {
    /// `coda --name`. A wrong name is refused with one line, and the session goes on.
    pub async fn apply_cli_name(&mut self, text: &str) {
        match coda_proto::session_name(text) {
            Ok(name) => {
                self.name_session(name, false).await;
            }
            Err(why) => self.notice(why, NoticeLevel::Warning),
        }
    }

    pub(in crate::app) async fn cmd_remote_rename(&mut self, args: &str) {
        if self.remote.active.is_none() {
            return self.notice(NOT_CONNECTED, NoticeLevel::Warning);
        }
        let name = match whole_name(args).ok_or(RENAME).and_then(coda_proto::session_name) {
            Ok(name) => name,
            Err(why) => return self.notice(why, NoticeLevel::Warning),
        };
        if self.require_engine("/remote-rename") && self.name_session(name.clone(), true).await {
            self.notice(format!("This session is now \"{name}\"."), NoticeLevel::Info);
            self.remote_tells_name();
        }
    }

    /// Gives this session the name that the person chose. `false`: the engine did not take it.
    pub(in crate::app) async fn name_session(&mut self, name: String, is_renamed: bool) -> bool {
        let session = self.state.session_id.clone().unwrap_or_default();
        let params = SetSessionNameParams { session_id: session.clone(), name: name.clone() };
        let answer = self.ask::<Value>(method::SET_NAME, serde_json::to_value(params).ok()).await;
        if let Err(error) = answer {
            let text = format!("The new name was not saved, so nothing was changed: {}", untrusted_line(&error.to_string()));
            self.notice(text, NoticeLevel::Warning);
            return false;
        }
        self.state.named = Some((session.clone(), name));
        self.remote.untold = Some(Untold { session, is_renamed });
        self.dirty = true;
        true
    }

    /// The computer has no chats any more.
    pub(super) fn remote_was_cleaned(&mut self) {
        self.remote.chats.clear();
    }

    /// The greeting of a new connection has the name of now. So only a chat that was there has another.
    pub(super) fn remote_greets_with_the_name(&mut self) {
        if let Some(untold) = &mut self.remote.untold {
            untold.is_renamed = false;
        }
    }

    /// Tells the chat its new name, once. An offline bridge would keep it in memory only, so it waits
    /// here until the chat is online and has the history. The next bridge gets it when this one ends.
    pub(super) fn remote_tells_name(&mut self) {
        let (Some(active), Some(untold)) = (&self.remote.active, &self.remote.untold) else { return };
        let is_ready = active.state == State::Online && matches!(active.phase, Phase::Live { .. });
        if untold.session != active.session || !is_ready {
            return;
        }
        let was_there = if untold.is_renamed { Some(true) } else { active.is_known };
        let (Some(was_there), Some(is_offered)) = (was_there, active.link.offers("title")) else { return };
        self.remote.untold = None;
        match self.state.session_name() {
            Some(name) if was_there && is_offered => active.link.title(name),
            Some(_) if was_there => self.notice(RENAME_THERE, NoticeLevel::Info),
            _ => {}
        }
    }
}
