//! A session that was connected connects again when the user resumes it. All that can take time happens beside
//! the event loop.

use coda_boot::SessionIntent;

use super::commands::{ready, Ready, WARNING};
use super::*;
use crate::config::Settings;
use crate::remote::{kept, RemoteSettings};

const NOT_AGAIN: &str = "This session did not connect to push-messenger again.";
const AWAY: &str = "push-messenger cannot be reached now, so this session is not connected again yet. Coda goes on trying.";
/// The bridge of a Coda that closed a moment ago still holds the session's place for some seconds.
const PLACE_TRIES: u8 = 3;
const PLACE_WAIT: Duration = Duration::from_secs(4);

/// A session of before on its way back. It is there until the session is online or cannot connect, or until
/// the user decides something else.
pub(super) struct ComesBack {
    session: String,
    /// How often it may still wait for its place.
    tries: u8,
    is_away_told: bool,
}

/// What was found out about the session that the user resumed.
pub(super) struct Looked {
    session: String,
    /// `None`: it was not connected. The error is for the user.
    found: Option<Result<Found, String>>,
    /// The mode that was known before.
    mode: Option<String>,
    otherwise: Otherwise,
}

struct Found {
    ready: Ready,
    mode: String,
}

/// What holds for a session that was not connected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Otherwise {
    /// Coda starts, so `remote.autoConnect` counts.
    Starts,
    /// The session before this one was connected.
    Switched,
    Nothing,
}

/// Whether Coda opens a session of before, and no new one and no fork.
pub(in crate::app) fn resumes(intent: &SessionIntent) -> bool {
    matches!(intent, SessionIntent::Resume(_) | SessionIntent::Latest)
}

impl App {
    /// Finds out whether the session that the user resumed was connected. `false`: none was resumed.
    pub(super) fn remote_looks_back(&mut self, otherwise: Otherwise) -> bool {
        let session = self.state.session_id.clone().filter(|id| !id.is_empty());
        let Some(session) = session.filter(|_| std::mem::take(&mut self.remote.is_resumed)) else { return false };
        self.remote.comes_back = Some(ComesBack { session: session.clone(), tries: PLACE_TRIES, is_away_told: false });
        let looked_at = session.clone();
        let (paths, engine, tx) = (self.paths.clone(), self.connection.clone(), self.remote.tx.clone());
        let mode = self.remote.mode.clone();
        tokio::spawn(async move {
            let read = tokio::task::spawn_blocking(move || {
                let server = RemoteSettings::of(&Settings::load(&paths).ok()?).server?;
                kept::holds(&paths, &server, &session).then(|| ready(&paths, &session))
            });
            let found = match read.await.ok().flatten() {
                Some(Ok(ready)) => Some(mode_of(&engine).await.map(|mode| Found { ready, mode })),
                Some(Err(why)) => Some(Err(why)),
                None => None,
            };
            let looked = Looked { session: looked_at, found, mode, otherwise };
            let _ = tx.send(RemoteEvent { run: 0, what: Happened::Looked(looked) });
        });
        true
    }

    /// Does what the last look found.
    pub(super) async fn remote_comes_back(&mut self) {
        let Some(Looked { session, found, mode, otherwise }) = self.remote.looked.take() else { return };
        // Meanwhile the user connected or disconnected it, or went to another session.
        let is_due = self.remote.comes_back.as_ref().is_some_and(|back| back.session == session);
        if !is_due || !self.is_this_session(&session) || self.remote.active.is_some() {
            return;
        }
        match found {
            Some(Ok(found)) => {
                // One that came since is newer.
                if self.remote.mode == mode && self.remote.lent().is_none() {
                    self.remote.mode = Some(found.mode);
                }
                self.remote.restarts = 1;
                self.remote.gate = Gate::default();
                self.link(found.ready);
            }
            Some(Err(why)) => self.not_connected(why),
            None => {
                self.remote.comes_back = None;
                match otherwise {
                    Otherwise::Starts => self.remote_connects_by_itself().await,
                    Otherwise::Switched => self.remote_is_another_session().await,
                    Otherwise::Nothing => {}
                }
            }
        }
    }

    pub(super) fn is_this_session(&self, session: &str) -> bool {
        self.state.session_id.as_deref() == Some(session)
    }

    pub(super) async fn remote_is_another_session(&mut self) {
        let text = "This is another session now, so remote control is off. Run /remote-control to connect it.";
        self.notice(text, NoticeLevel::Info);
        self.remote_connects_by_itself().await;
    }

    /// The session does not connect. Of one that comes back the user did not ask for it just now, so the line
    /// says what it is about.
    pub(super) fn not_connected(&mut self, why: impl std::fmt::Display) {
        let text = match self.remote.comes_back.take() {
            Some(_) => format!("{NOT_AGAIN} {why}"),
            None => why.to_string(),
        };
        self.notice(text, NoticeLevel::Warning);
    }

    pub(super) fn remote_is_back(&mut self) {
        if self.remote.comes_back.take().is_none() {
            return;
        }
        let value = self.remote.gate.value.name();
        let text = format!(
            "Connected to push-messenger again. Session requests: {value}. Run /remote-control off to disconnect."
        );
        if self.remote.approvals_are_off() {
            self.notice(format!("{text} {WARNING}"), NoticeLevel::Warning);
        } else {
            self.notice(text, NoticeLevel::Info);
        }
    }

    pub(super) fn remote_is_away(&mut self) {
        let Some(back) = &mut self.remote.comes_back else { return };
        if !std::mem::replace(&mut back.is_away_told, true) {
            self.notice(AWAY, NoticeLevel::Warning);
        }
    }

    /// Another program has the session's place. Of a session that comes back this can be the bridge of a Coda
    /// that just closed, so it tries again a little later. The server never takes the place from a program
    /// that is connected.
    pub(super) fn remote_waits_for_its_place(&mut self, code: Option<&str>) -> bool {
        let Some(back) = self.remote.comes_back.as_mut().filter(|back| back.tries > 0) else { return false };
        if code != Some("session_in_use") {
            return false;
        }
        back.tries -= 1;
        self.remote.again = Some(back.session.clone());
        self.remote.again_at = Some(Instant::now() + PLACE_WAIT);
        self.remote.look_after(PLACE_WAIT);
        true
    }

    /// From now on the session connects again when the user resumes it.
    pub(super) fn remote_is_kept(&mut self) {
        if let Some(active) = &self.remote.active {
            let (server, session) = (active.server.clone(), active.session.clone());
            self.remote.to_keep.push(Change::Keep { server, session });
        }
    }

    pub(super) fn remote_is_forgotten(&mut self) {
        if let Some(session) = self.state.session_id.clone() {
            self.remote.to_keep.push(Change::Drop { session });
        }
    }

    pub(super) async fn keep_remote_sessions(&mut self) {
        for change in std::mem::take(&mut self.remote.to_keep) {
            let (paths, is_new) = (self.paths.clone(), matches!(change, Change::Keep { .. }));
            match tokio::task::spawn_blocking(move || kept::change(&paths, &change)).await {
                Ok(Ok(())) if is_new => self.clean_remote_sessions(),
                Ok(Err(error)) => {
                    let why = error.safe_summary();
                    self.notice(format!("Coda could not keep which sessions connect again: {why}."), NoticeLevel::Warning);
                }
                _ => {}
            }
        }
    }

    fn clean_remote_sessions(&self) {
        let (paths, engine) = (self.paths.clone(), self.connection.clone());
        tokio::spawn(async move {
            let Ok(Ok(list)) = tokio::time::timeout(HISTORY_WAIT, crate::api::list_sessions(&engine, None)).await else {
                return;
            };
            if !list.truncated {
                let listed = list.sessions.into_iter().map(|session| session.session_id).collect();
                let _ = tokio::task::spawn_blocking(move || kept::clean(&paths, &listed)).await;
            }
        });
    }
}

async fn mode_of(engine: &Connection) -> Result<String, String> {
    let state = tokio::time::timeout(HISTORY_WAIT, engine.request(method::GET_STATE, Some(json!({})))).await;
    let state = state.ok().and_then(Result::ok).and_then(|state| serde_json::from_value::<StateSnapshot>(state).ok());
    let state = state.ok_or("The engine did not say how approvals are set.")?;
    Ok(state.config.next.permission_mode)
}
