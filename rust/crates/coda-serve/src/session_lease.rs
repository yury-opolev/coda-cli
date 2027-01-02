//! The session that this engine has active, and its right to write it.
//!
//! The lock is taken before an opened session is read, and a new session gets it with its first write: until
//! then nobody else can know its id, and no file is made in a folder where nothing was said. What saves the
//! session asks [`SessionLease::may_write`] first, so an engine that gave the session away writes nothing.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use chrono::{DateTime, Utc};
use coda_agent::session::lock::LOCK_WAIT;
use coda_agent::session::{Holder, NotLocked, SessionLock};
use coda_agent::events::{AgentEvent, AgentSink};

use crate::sink::ServeSink;

const NOT_LOCKED: &str = "Coda cannot lock this session here, so it cannot notice when you open it in a second \
                          window. Use it in one window only: otherwise the older one overwrites the work of the \
                          newer one.";

const LOST: &str = "Another program took this session, so nothing more is saved here. Close this window, or load \
                    the session again with /resume.";

enum Hold {
    /// A new session that was not written yet.
    NotYet,
    /// `None`: there are no locks here.
    Held(Option<SessionLock>),
    /// The engine that replaces this one can have it.
    Offered(Option<SessionLock>),
    Gone,
}

struct Active {
    session: String,
    since: DateTime<Utc>,
    hold: Hold,
}

/// The right to a session that the engine does not use yet. Dropped, it is given back.
pub struct Claim(Option<Active>);

pub struct SessionLease {
    working_dir: PathBuf,
    active: Mutex<Active>,
    sink: Arc<ServeSink>,
    is_told: AtomicBool,
    taken_back: AtomicU64,
}

impl SessionLease {
    pub fn new(working_dir: impl Into<PathBuf>, session: impl Into<String>, sink: Arc<ServeSink>) -> Self {
        let active = Active { session: session.into(), since: Utc::now(), hold: Hold::NotYet };
        Self {
            working_dir: working_dir.into(),
            active: Mutex::new(active),
            sink,
            is_told: AtomicBool::new(false),
            taken_back: AtomicU64::new(0),
        }
    }

    /// Takes a session that this engine is about to open. `key`: from the engine that it replaces.
    pub async fn claim(&self, session: &str, key: Option<&str>) -> Result<Claim, Holder> {
        {
            let active = self.active();
            if active.session == session && matches!(active.hold, Hold::Held(_)) {
                return Ok(Claim(None));
            }
        }
        let since = Utc::now();
        let lock = match SessionLock::take(&self.working_dir, session, since, key, LOCK_WAIT).await {
            Ok(lock) => Some(lock),
            Err(NotLocked::InUse(holder)) => return Err(holder),
            Err(NotLocked::Unavailable(error)) => {
                tracing::warn!(%error, "cannot lock the session");
                None
            }
        };
        Ok(Claim(Some(Active { session: session.to_owned(), since, hold: Hold::Held(lock) })))
    }

    /// The engine uses the session now, and lets go of the one before.
    pub fn adopt(&self, claim: Claim) {
        let Claim(Some(next)) = claim else { return };
        let is_locked = matches!(next.hold, Hold::Held(Some(_)));
        *self.active() = next;
        if !is_locked {
            self.tell();
        }
    }

    /// Before each write of the session.
    pub fn may_write(&self, session: &str) -> std::io::Result<()> {
        let mut active = self.active();
        let is_this = active.session == session;
        match active.hold {
            Hold::Held(_) if is_this => return Ok(()),
            Hold::NotYet if is_this => {}
            _ => return Err(std::io::Error::other("this engine does not have the session any more")),
        }
        let lock = match SessionLock::try_take(&self.working_dir, session, active.since, None) {
            Ok(lock) => Some(lock),
            Err(NotLocked::InUse(holder)) => return Err(std::io::Error::other(holder.checked().refusal(session))),
            Err(NotLocked::Unavailable(error)) => {
                tracing::warn!(%error, "cannot lock the session");
                None
            }
        };
        let is_locked = lock.is_some();
        active.hold = Hold::Held(lock);
        drop(active);
        if !is_locked {
            self.tell();
        }
        Ok(())
    }

    /// Lets the engine with the returned key have the session, and writes nothing from now on. Without a key
    /// there is no lock that it would need.
    pub fn offer(&self) -> std::io::Result<Option<String>> {
        let mut active = self.active();
        let (Hold::Held(lock) | Hold::Offered(lock)) = &mut active.hold else { return Ok(None) };
        let mut lock = lock.take();
        match lock.as_mut().map(SessionLock::offer).transpose() {
            Ok(key) => {
                active.hold = Hold::Offered(lock);
                Ok(key)
            }
            Err(failed) => {
                active.hold = if failed.is_lost { Hold::Gone } else { Hold::Held(lock) };
                drop(active);
                if failed.is_lost {
                    self.sink.emit(AgentEvent::Notice { kind: "sessionLost".into(), message: LOST.into() });
                }
                Err(failed.error)
            }
        }
    }

    pub fn is_offered(&self) -> bool {
        matches!(self.active().hold, Hold::Offered(_))
    }

    /// The other engine did not come.
    pub fn take_back(&self) {
        self.taken_back.fetch_add(1, Ordering::SeqCst);
        let mut active = self.active();
        if let Hold::Offered(lock) = &mut active.hold {
            let mut lock = lock.take();
            if let Some(lock) = &mut lock {
                lock.withdraw_offer();
            }
            active.hold = Hold::Held(lock);
        }
    }

    /// How often: an offer that waited meanwhile is void.
    pub fn taken_back(&self) -> u64 {
        self.taken_back.load(Ordering::SeqCst)
    }

    /// The engine is done with the session, also when its process goes on.
    pub fn let_go(&self) {
        self.active().hold = Hold::Gone;
    }

    fn tell(&self) {
        if !self.is_told.swap(true, Ordering::SeqCst) {
            self.sink.emit(AgentEvent::Notice { kind: "sessionNotLocked".into(), message: NOT_LOCKED.into() });
        }
    }

    fn active(&self) -> MutexGuard<'_, Active> {
        self.active.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
