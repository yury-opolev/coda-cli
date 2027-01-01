//! A session that was connected connects again when the user resumes it. All that can take time happens beside
//! the event loop.

use std::future::Future;

use coda_boot::SessionIntent;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::commands::{ready, Ready, WARNING};
use super::*;
use crate::config::{Paths, Settings};
use crate::remote::{kept, RemoteSettings};

const NOT_AGAIN: &str = "This session did not connect to push-messenger again.";
const AWAY: &str = "push-messenger cannot be reached now, so this session is not connected again yet. Coda goes on trying.";
const HELD: &str = "push-messenger still has this session in use: it is open in another terminal, or its last run is not \
                    released yet. Coda goes on trying for up to two minutes.";
/// Each start of the bridge is a new device, and the server needs about a second until it knows one. Until then
/// the bridge says "offline", as it does of a server that is away. It tries again after at most 0.5, 1, 2 and 4
/// seconds, so a server that is there has let it in before this.
const AWAY_WAIT: Duration = Duration::from_secs(8);
/// The bridge of a Coda that closed a moment ago gives the session's place back within about nine seconds.
const PLACE_SOON: Duration = Duration::from_secs(12);
const PLACE_SOON_WAIT: Duration = Duration::from_secs(4);
/// The place of a bridge that did not end in order is free after 90 seconds. Ten more, so that the last try is
/// surely later.
const PLACE_HELD: Duration = Duration::from_secs(100);
const PLACE_WAIT: Duration = Duration::from_secs(10);

/// A session of before on its way back. It is there until the session is online or cannot connect, or until
/// the user decides something else.
pub(super) struct ComesBack {
    session: String,
    /// The bridge is offline since then.
    pub(super) away_since: Option<Instant>,
    is_away_told: bool,
    /// Since then the server says that another program has the session's place.
    pub(super) refused_since: Option<Instant>,
    is_held_told: bool,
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

/// How long the user waits for a change of the list that must be there.
const SAVE_WAIT: Duration = Duration::from_secs(5);

/// Writes the list of the sessions that connect again, one change after the other.
pub(super) struct Saves {
    changes: mpsc::UnboundedSender<Save>,
    ends: JoinHandle<()>,
}

struct Save {
    paths: Paths,
    change: Change,
    /// For who waits. Without it the event loop hears how it went.
    done: Option<oneshot::Sender<Result<(), String>>>,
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
        self.remote_tries_no_more();
        self.remote.comes_back = Some(ComesBack {
            session: session.clone(),
            away_since: None,
            is_away_told: false,
            refused_since: None,
            is_held_told: false,
        });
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
        let Some(back) = self.remote.comes_back.as_mut().filter(|back| back.away_since.is_none()) else { return };
        back.away_since = Some(Instant::now());
        self.remote.look_after(AWAY_WAIT);
    }

    /// The session is still offline after a while: then the server is really away.
    pub(super) fn remote_tells_that_it_is_away(&mut self) {
        let Some(back) = self.remote.comes_back.as_mut().filter(|back| !back.is_away_told) else { return };
        if back.away_since.is_some_and(|since| since.elapsed() >= AWAY_WAIT) {
            back.is_away_told = true;
            self.notice(AWAY, NoticeLevel::Warning);
        }
    }

    /// Another program has the session's place. Of a session that comes back this can be its own last run, so it
    /// tries again until the server must have let that one go. The server never takes the place from a program
    /// that is connected.
    pub(super) fn remote_waits_for_its_place(&mut self, code: Option<&str>) -> bool {
        let Some(back) = self.remote.comes_back.as_mut().filter(|_| code == Some("session_in_use")) else {
            return false;
        };
        // The server was there.
        back.away_since = None;
        let refused = back.refused_since.get_or_insert_with(Instant::now).elapsed();
        if refused >= PLACE_HELD {
            return false;
        }
        let is_soon = refused < PLACE_SOON;
        let wait = if is_soon { PLACE_SOON_WAIT } else { PLACE_WAIT };
        let is_news = !is_soon && !std::mem::replace(&mut back.is_held_told, true);
        self.remote.again = Some(back.session.clone());
        self.remote.again_at = Some(Instant::now() + wait);
        self.remote.look_after(wait);
        if is_news {
            self.notice(HELD, NoticeLevel::Warning);
        }
        true
    }

    pub(super) fn remote_tries_no_more(&mut self) {
        self.remote.again = None;
        self.remote.again_at = None;
    }

    /// From now on the session connects again when the user resumes it. Once for each connection.
    pub(super) fn remote_is_kept(&mut self) {
        let Some(active) = self.remote.active.as_mut().filter(|active| !active.is_kept) else { return };
        active.is_kept = true;
        let change = Change::Keep { server: active.server.clone(), session: active.session.clone() };
        self.remote_saves(change, None);
    }

    /// In the background: another Coda can hold the list.
    pub(super) fn remote_saves(&mut self, change: Change, done: Option<oneshot::Sender<Result<(), String>>>) {
        let tx = self.remote.tx.clone();
        let saves = self.remote.saves.get_or_insert_with(|| {
            let (changes, mut next) = mpsc::unbounded_channel::<Save>();
            let ends = tokio::spawn(async move {
                while let Some(Save { paths, change, done }) = next.recv().await {
                    let made = change.clone();
                    let saving = tokio::task::spawn_blocking(move || {
                        kept::change(&paths, &made).map_err(|error| error.safe_summary())
                    });
                    let result = saving.await.unwrap_or_else(|_| Err("it was not written".to_owned()));
                    match done {
                        Some(done) => drop(done.send(result)),
                        None => drop(tx.send(RemoteEvent { run: 0, what: Happened::Saved { change, result } })),
                    }
                }
            });
            Saves { changes, ends }
        });
        let _ = saves.changes.send(Save { paths: self.paths.clone(), change, done });
    }

    /// The user ended it: after this it is written, or the error says why not.
    pub(super) async fn remote_forgets(&mut self, change: Change) -> Result<(), String> {
        let (done, saved) = oneshot::channel();
        self.remote_saves(change, Some(done));
        match tokio::time::timeout(SAVE_WAIT, saved).await {
            Ok(Ok(result)) => result,
            _ => Err("it takes too long".to_owned()),
        }
    }

    pub(super) fn on_remote_saved(&mut self, change: &Change, result: Result<(), String>) {
        match (change, result) {
            (Change::Keep { .. }, Ok(())) => self.clean_remote_sessions(),
            (_, Ok(())) => {}
            (Change::Keep { .. }, Err(why)) => {
                if !std::mem::replace(&mut self.remote.is_loss_told, true) {
                    let file = kept::file(&self.paths);
                    let text = format!(
                        "Coda could not save that this session is connected, so it may not connect again when you \
                         resume it: {why}. The file is {}.",
                        file.display(),
                    );
                    self.notice(text, NoticeLevel::Warning);
                }
            }
            (Change::Drop { .. }, Err(why)) => self.tell_not_forgotten("This session is disconnected", &why),
            (Change::DropServer { .. }, Err(why)) => self.tell_sessions_not_forgotten(&why),
        }
    }

    /// `what` holds now, but only until the session is resumed.
    pub(super) fn tell_not_forgotten(&mut self, what: &str, why: &str) {
        let text = format!(
            "{what}, but Coda could not save that: {why}. This session may connect again when you resume it. To \
             prevent that, run /remote-control off once more, or delete {}.",
            kept::file(&self.paths).display(),
        );
        self.notice(text, NoticeLevel::Warning);
    }

    pub(super) fn tell_sessions_not_forgotten(&mut self, why: &str) {
        let text = format!(
            "Coda could not forget the connected sessions of this computer: {why}. They may connect again when you \
             resume them and this computer is connected. To prevent that, delete {}.",
            kept::file(&self.paths).display(),
        );
        self.notice(text, NoticeLevel::Warning);
    }

    /// Coda closes: what the server ended must be written too.
    pub(in crate::app) fn remote_saves_the_rest(
        &mut self,
        deadline: tokio::time::Instant,
    ) -> impl Future<Output = ()> + use<> {
        let saves = self.remote.saves.take();
        async move {
            if let Some(Saves { changes, ends }) = saves {
                drop(changes);
                let _ = tokio::time::timeout_at(deadline, ends).await;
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
