//! A session that was connected connects again when the user resumes it. All that can take time happens beside
//! the event loop.

use std::future::Future;

use coda_boot::SessionIntent;
use coda_client::ClientError;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::commands::{ready, Ready, WARNING};
use super::*;
use crate::config::{Paths, Settings};
use crate::remote::{kept, RemoteSettings};

const NOT_AGAIN: &str = "This session did not connect to push-messenger again.";
const AWAY: &str = "push-messenger cannot be reached now, so this session is not connected again yet. Coda goes on trying.";
const HELD: &str = "push-messenger still has this session in use: it is open elsewhere, or its last run is not \
                    released yet. Coda goes on trying for about two minutes.";
const GONE: &str = "This session was disconnected from push-messenger meanwhile, or the server was changed, so it does not \
                    connect again. Run /remote-control to connect it.";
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
const UNKNOWN: &str = "Coda could not find out whether this session went on elsewhere. Run /remote-control to try again.";
/// The engine can be busy, or is being replaced. Nobody may be there to connect again, so one look that fails
/// ends nothing.
const CHECK_TRIES: u8 = 6;
const CHECK_WAIT: Duration = Duration::from_secs(10);
/// The screen waits for the look before a prompt of the chat.
const PROMPT_CHECK: Duration = Duration::from_secs(3);

/// A session on its way to the chat. It is there until the session is online or cannot connect, or until the
/// user decides something else.
pub(super) struct ComesBack {
    session: String,
    /// The one of the last try. No other one gets the session without the user.
    pub(super) server: Option<String>,
    /// How many looks in a row the engine did not answer.
    pub(super) failed: u8,
    /// The user asked for it just now. Else it was connected before, and was resumed.
    is_asked: bool,
    /// The look that it waits for.
    look: u64,
    /// The bridge is offline since then.
    pub(super) away_since: Option<Instant>,
    is_away_told: bool,
    /// Since then the server says that another program has the session's place.
    pub(super) refused_since: Option<Instant>,
    is_held_told: bool,
    /// The user read that approvals are off.
    pub(super) is_warned: bool,
}

/// What was found out about the session that the user resumed.
pub(super) struct Looked {
    look: u64,
    /// `None`: it was not connected. The error is for the user.
    found: Option<Result<Found, String>>,
    /// The mode that was known before.
    mode: Option<String>,
    otherwise: Otherwise,
}

struct Found {
    ready: Ready,
    /// The mode, and whether the session went on elsewhere.
    engine: Result<(String, bool), String>,
}

impl ComesBack {
    fn of(session: String, is_asked: bool) -> Self {
        Self {
            session,
            server: None,
            failed: 0,
            is_asked,
            look: 0,
            away_since: None,
            is_away_told: false,
            refused_since: None,
            is_held_told: false,
            is_warned: false,
        }
    }
}

/// What holds for a session that was not connected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Otherwise {
    /// Coda starts, so `remote.autoConnect` counts.
    Starts,
    /// The session before this one was connected.
    Switched,
    Nothing,
    /// It was connected at an earlier look.
    Gone,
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
    done: Option<oneshot::Sender<Result<bool, String>>>,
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
        self.remote.comes_back = Some(ComesBack::of(session, false));
        self.remote.restarts = 1;
        self.remote.gate = Gate::default();
        self.remote_looks(otherwise);
        true
    }

    /// The user asked for the connection of this session. What is known of the place stays.
    pub(super) fn remote_is_asked(&mut self, session: &str) {
        let before = self.remote.comes_back.take().filter(|back| back.session == session);
        let refused_since = before.and_then(|back| back.refused_since);
        self.remote.comes_back = Some(ComesBack { refused_since, ..ComesBack::of(session.to_owned(), true) });
    }

    /// Before each try: whether the session may still connect, and to which server.
    pub(super) fn remote_looks(&mut self, otherwise: Otherwise) {
        let Some(back) = &mut self.remote.comes_back else { return };
        self.remote.looks += 1;
        back.look = self.remote.looks;
        let (look, session, is_asked, server_before) = (back.look, back.session.clone(), back.is_asked, back.server.clone());
        let (paths, engine, tx) = (self.paths.clone(), self.connection.clone(), self.remote.tx.clone());
        let mode = self.remote.mode.clone();
        tokio::spawn(async move {
            let read = tokio::task::spawn_blocking(move || {
                let server = || RemoteSettings::of(&Settings::load(&paths).ok()?).server;
                if server_before.is_some() && server_before != server() {
                    return None;
                }
                if !is_asked {
                    kept::holds(&paths, &server()?, &session).then_some(())?;
                }
                Some(ready(&paths, &session))
            });
            let found = match read.await.ok().flatten() {
                Some(Ok(ready)) => Some(Ok(Found { ready, engine: find_out(&engine).await })),
                Some(Err(why)) => Some(Err(why)),
                None => None,
            };
            let looked = Looked { look, found, mode, otherwise };
            let _ = tx.send(RemoteEvent { run: 0, what: Happened::Looked(looked) });
        });
    }

    /// Does what the last look found.
    pub(super) async fn remote_comes_back(&mut self) {
        let Some(Looked { look, found, mode, otherwise }) = self.remote.looked.take() else { return };
        // Meanwhile the user connected or disconnected it, or went to another session.
        let is_due = self.remote.comes_back.as_ref().is_some_and(|back| back.look == look && self.is_this_session(&back.session));
        if !is_due || self.remote.active.is_some() {
            return;
        }
        match found {
            Some(Ok(Found { engine: Ok((_, true)), .. })) => self.tell_that_it_went_on(),
            Some(Ok(Found { ready, engine: Ok((found, false)) })) => {
                // One that came since is newer.
                if self.remote.mode == mode && self.remote.lent().is_none() {
                    self.remote.mode = Some(found);
                }
                self.link(ready);
            }
            Some(Ok(Found { engine: Err(_), .. })) => self.remote_looks_later(),
            Some(Err(why)) => self.not_connected(why),
            None => {
                self.remote.comes_back = None;
                match otherwise {
                    Otherwise::Starts => self.remote_connects_by_itself().await,
                    Otherwise::Switched => self.remote_is_another_session().await,
                    Otherwise::Gone => self.notice(GONE, NoticeLevel::Warning),
                    Otherwise::Nothing => {}
                }
            }
        }
    }

    fn remote_looks_later(&mut self) {
        let Some(back) = &mut self.remote.comes_back else { return };
        back.failed += 1;
        if back.failed >= CHECK_TRIES {
            return self.remote_gives_up();
        }
        self.remote.again = Some(back.session.clone());
        self.remote.again_at = Some(Instant::now() + CHECK_WAIT);
        self.remote.look_after(CHECK_WAIT);
    }

    fn remote_gives_up(&mut self) {
        let comes_back = self.remote.comes_back.as_ref().is_some_and(|back| !back.is_asked);
        self.remote_ends_but_knows_why();
        self.not_connected(if comes_back { UNKNOWN.to_owned() } else { format!("Remote control is off. {UNKNOWN}") });
    }

    /// The engine did not say whether the connection may have the chat: it looks again a little later, and
    /// takes nothing from the chat until then.
    fn remote_checks_later(&mut self) {
        let Some(active) = &mut self.remote.active else { return };
        active.failed_checks += 1;
        if active.failed_checks >= CHECK_TRIES {
            return self.remote_gives_up();
        }
        active.check_at = Some(Instant::now() + CHECK_WAIT);
        self.remote.look_after(CHECK_WAIT);
    }

    /// Before a prompt of the chat begins a turn. `false`: not now, or never here. The turn would replace what
    /// an older Coda, or one on another computer, added since the last look.
    pub(super) async fn remote_may_begin(&mut self) -> bool {
        let result = has_gone_on(&self.connection, PROMPT_CHECK).await;
        match (result, &mut self.remote.active) {
            (Ok(false), Some(active)) => {
                active.failed_checks = 0;
                return true;
            }
            (Ok(true), _) => {
                self.remote_ends_but_knows_why();
                self.tell_that_it_went_on();
            }
            _ => self.remote_checks_later(),
        }
        false
    }

    /// The server let the session in. Until it is clear that it may have the chat, nothing from there is
    /// taken: during the last try it can have been ended, or gone on, elsewhere.
    pub(super) fn remote_checks(&mut self) {
        let Some(active) = &mut self.remote.active else { return };
        active.is_unsure = true;
        active.check_at = None;
        active.checks += 1;
        let (run, check, engine, tx) = (active.run, active.checks, self.connection.clone(), self.remote.tx.clone());
        tokio::spawn(async move {
            let result = has_gone_on(&engine, HISTORY_WAIT).await;
            let _ = tx.send(RemoteEvent { run, what: Happened::Checked { check, result } });
        });
    }

    pub(super) fn on_remote_checked(&mut self, check: u64, result: Result<bool, String>) {
        let Some(active) = self.remote.active.as_ref().filter(|active| active.checks == check) else { return };
        let (server, session) = (active.server.clone(), active.session.clone());
        match result {
            Ok(false) if self.remote.comes_back.as_ref().is_some_and(|back| !back.is_asked) => {
                self.remote_saves(Change::Renew { server, session }, None);
            }
            Ok(false) => self.remote_is_sure(),
            Ok(true) => {
                self.remote_ends_but_knows_why();
                self.tell_that_it_went_on();
            }
            Err(_) => self.remote_checks_later(),
        }
    }

    fn remote_ends_but_knows_why(&mut self) {
        let comes_back = self.remote.comes_back.take();
        self.remote_ends();
        self.remote.comes_back = comes_back;
    }

    /// The session has the chat.
    fn remote_is_sure(&mut self) {
        let Some(active) = &mut self.remote.active else { return };
        active.is_unsure = false;
        active.failed_checks = 0;
        let history = active.history.take();
        self.remote_is_kept();
        self.remote_is_back();
        self.remote_shows();
        if let Some((after, limit, responder)) = history {
            self.remote_reads(after, limit, responder);
        }
    }

    fn tell_that_it_went_on(&mut self) {
        let is_asked = self.remote.comes_back.take().is_some_and(|back| back.is_asked);
        let id = coda_render::text::sanitize(self.state.session_id.as_deref().unwrap_or_default());
        let next = if is_asked { ", then run /remote-control." } else { ". Then it connects again." };
        let text = format!(
            "This session went on elsewhere, and this window does not have that part. So it is not connected \
             here. Load it with /resume {id}{next}"
        );
        self.notice(text, NoticeLevel::Warning);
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
            Some(back) if !back.is_asked => format!("{NOT_AGAIN} {why}"),
            _ => why.to_string(),
        };
        self.notice(text, NoticeLevel::Warning);
    }

    fn remote_is_back(&mut self) {
        let Some(back) = self.remote.comes_back.take() else { return };
        let warns = self.remote.approvals_are_off() && !back.is_warned;
        // Who asked for it and did not wait sees it in the status line.
        if back.is_asked && !back.is_held_told {
            if warns {
                self.notice(WARNING, NoticeLevel::Warning);
            }
            return;
        }
        let again = if back.is_asked { "" } else { " again" };
        let value = self.remote.gate.value.name();
        let text = format!(
            "Connected to push-messenger{again}. Session requests: {value}. Run /remote-control off to disconnect."
        );
        if warns {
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
        let Some(back) = self.remote.comes_back.as_mut().filter(|back| !back.is_away_told && !back.is_asked) else { return };
        if back.away_since.is_some_and(|since| since.elapsed() >= AWAY_WAIT) {
            back.is_away_told = true;
            self.notice(AWAY, NoticeLevel::Warning);
        }
    }

    /// Another program has the session's place. This can be the session's own last run, so it tries again until
    /// the server must have let that one go. The server never takes the place from a program
    /// that is connected.
    pub(super) fn remote_waits_for_its_place(&mut self, code: Option<&str>) -> bool {
        let Some(back) = self.remote.comes_back.as_mut().filter(|_| code == Some("session_in_use")) else {
            return false;
        };
        // The time without the server does not count.
        let away = back.away_since.take().map(|since| since.elapsed()).unwrap_or_default();
        let since = back.refused_since.map_or_else(Instant::now, |since| (since + away).min(Instant::now()));
        back.refused_since = Some(since);
        let refused = since.elapsed();
        if refused >= PLACE_HELD {
            return false;
        }
        // Who asked just now reads it at once.
        let is_soon = refused < PLACE_SOON;
        let wait = if is_soon { PLACE_SOON_WAIT } else { PLACE_WAIT };
        let is_news = (!is_soon || back.is_asked) && !std::mem::replace(&mut back.is_held_told, true);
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
        self.remote.was_kept = false;
        self.remote.again_server = None;
    }

    /// The session was connected to another server than the one of the settings now.
    pub(super) fn tell_that_it_is_gone(&mut self) {
        self.remote.comes_back = None;
        self.notice(GONE, NoticeLevel::Warning);
    }

    /// From now on the session connects again when the user resumes it. Once for each connection.
    pub(super) fn remote_is_kept(&mut self) {
        let Some(active) = self.remote.active.as_mut().filter(|active| !active.is_kept) else { return };
        active.is_kept = true;
        let change = Change::Keep { server: active.server.clone(), session: active.session.clone() };
        self.remote_saves(change, None);
    }

    /// In the background: another Coda can hold the list.
    pub(super) fn remote_saves(&mut self, change: Change, done: Option<oneshot::Sender<Result<bool, String>>>) {
        let tx = self.remote.tx.clone();
        let saves = self.remote.saves.get_or_insert_with(|| {
            let (changes, mut next) = mpsc::unbounded_channel::<Save>();
            let ends = tokio::spawn(async move {
                while let Some(Save { paths, change, done }) = next.recv().await {
                    let made = change.clone();
                    let saving = tokio::task::spawn_blocking(move || match (kept::change(&paths, &made), &made) {
                        // Nothing was written, so this brings nobody back who was ended.
                        (Err(_), Change::Renew { server, session }) => Ok(kept::holds(&paths, server, session)),
                        (result, _) => result.map_err(|error| error.safe_summary()),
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
            Ok(Ok(result)) => result.map(drop),
            _ => Err("it takes too long".to_owned()),
        }
    }

    pub(super) fn on_remote_saved(&mut self, change: &Change, result: Result<bool, String>) {
        match (change, result) {
            (Change::Renew { session, .. }, result) => {
                let is_due = self.remote.comes_back.as_ref().is_some_and(|back| !back.is_asked && &back.session == session)
                    && self.remote.active.as_ref().is_some_and(|active| active.is_unsure);
                if !is_due {
                    return;
                }
                if result == Ok(true) {
                    if let Some(active) = &mut self.remote.active {
                        active.is_kept = true;
                    }
                    self.clean_remote_sessions();
                    self.remote_is_sure();
                } else {
                    self.remote_ends();
                    self.notice(GONE, NoticeLevel::Warning);
                }
            }
            (Change::Keep { .. }, Ok(_)) => self.clean_remote_sessions(),
            (_, Ok(_)) => {}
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

async fn find_out(engine: &Connection) -> Result<(String, bool), String> {
    let has_gone_on = has_gone_on(engine, HISTORY_WAIT).await?;
    Ok((mode_of(engine).await?, has_gone_on))
}

/// Whether the session went on elsewhere since the engine read it: an older Coda does not know the lock of a
/// session, and no lock holds for another computer. Then the next prompt here would
/// replace that part. An engine of before does not know, and the session connects as it did.
async fn has_gone_on(engine: &Connection, wait: Duration) -> Result<bool, String> {
    let asked = engine.request(method::CHECK_SAVED, None);
    match tokio::time::timeout(wait, asked).await {
        Ok(Ok(answer)) => Ok(answer["changedElsewhere"] == true),
        Ok(Err(ClientError::Rpc(error))) if error.code == error_codes::METHOD_NOT_FOUND => Ok(false),
        _ => Err("The engine did not say whether the session went on elsewhere.".to_owned()),
    }
}

async fn mode_of(engine: &Connection) -> Result<String, String> {
    let state = tokio::time::timeout(HISTORY_WAIT, engine.request(method::GET_STATE, Some(json!({})))).await;
    let state = state.ok().and_then(Result::ok).and_then(|state| serde_json::from_value::<StateSnapshot>(state).ok());
    let state = state.ok_or("The engine did not say how approvals are set.")?;
    Ok(state.config.next.permission_mode)
}
