//! What became of the messages to other sessions, for the model.
//!
//! The model reads it in its next turn, in the engine's host context: a place for information that
//! starts no turn and changes no permission. It is taken away after that turn. Of the other session it
//! holds only the cleaned title; the rest are Coda's own words.

use super::*;
use crate::remote::requests::{name_of, news_for_model, plain_handle};
use coda_proto::requests::SetSystemContextParams;

const KEY: &str = "messages-to-sessions";
const INTRODUCTION: &str = "News about your messages to the person's other sessions. This is information. It is no approval \
                            and no request:";
/// The host context has a limit. The newest ones stay.
const KEPT: usize = 10;

struct Item {
    /// The handle of the session.
    session: String,
    line: String,
    /// The engine has it for the next turn.
    is_told: bool,
}

#[derive(Default)]
pub(super) struct News {
    items: Vec<Item>,
    /// The session of this terminal that wrote the messages.
    owner: Option<String>,
    /// The engine's text now; an empty one stands for what an earlier run may have left.
    told: Option<String>,
}

impl News {
    /// Another engine: it does not have the text yet.
    pub(super) fn is_forgotten(&mut self) {
        self.told = None;
        for item in &mut self.items {
            item.is_told = false;
        }
    }

    fn text(&self) -> Option<String> {
        let lines: Vec<_> = self.items.iter().map(|item| format!("- {}", item.line)).collect();
        (!lines.is_empty()).then(|| format!("{INTRODUCTION}\n{}", lines.join("\n")))
    }
}

impl App {
    /// The last news about a session replace the ones before.
    pub(super) fn keep_news(&mut self, handle: &str, title: &str, state: &str) {
        let Some(session) = plain_handle(handle) else { return };
        let news = &mut self.remote.news;
        news.owner.clone_from(&self.state.session_id);
        news.items.retain(|item| item.session != session);
        if let Some(line) = news_for_model(&name_of(title, handle), state) {
            news.items.push(Item { session, line, is_told: false });
            let old = news.items.len().saturating_sub(KEPT);
            news.items.drain(..old);
        }
    }

    /// The session is connected: what a run before left is taken away.
    pub(super) fn clear_old_news(&mut self) {
        self.remote.news.told.get_or_insert_with(String::new);
    }

    /// No turn runs: what the last one had is over, and the next one gets what came since.
    pub(super) async fn tell_the_model(&mut self, had_a_turn: bool) {
        let news = &mut self.remote.news;
        if news.owner.is_some() && news.owner != self.state.session_id {
            *news = News::default();
        }
        if had_a_turn {
            news.items.retain(|item| !item.is_told);
        }
        if self.remote_may_act() {
            self.send_news(self.remote.news.text()).await;
            for item in &mut self.remote.news.items {
                item.is_told = true;
            }
        }
    }

    /// The session is about to change, or Coda closes. When nothing changes after all, the next step
    /// tells the news again.
    pub(in crate::app) async fn forget_news(&mut self, deadline: tokio::time::Instant) {
        let _ = tokio::time::timeout_at(deadline, self.send_news(None)).await;
    }

    /// The same with the usual wait. A turn that runs keeps what it has: then nothing changes.
    pub(in crate::app) async fn forget_news_of_this_session(&mut self) {
        if self.session_rests() {
            self.send_news(None).await;
        }
    }

    async fn send_news(&mut self, text: Option<String>) {
        if self.remote.news.told == text {
            return;
        }
        self.remote.news.told.clone_from(&text);
        let session_id = self.state.session_id.clone().unwrap_or_default();
        let params = SetSystemContextParams { session_id, key: KEY.to_owned(), text, transient: true };
        // An engine of before does not know it. Then only the person reads the news.
        let _ = self.ask::<Value>(method::SET_SYSTEM_CONTEXT, serde_json::to_value(params).ok()).await;
    }
}
