//! Persists the presentation timeline into the session transcript.
//!
//! There is exactly one writer of a session's transcript in a serve host:
//! every save that touches it goes through [`PresentationPersister`]'s
//! writer lock, and the timeline is snapshotted *inside* that lock, so a
//! write can never replace a newer timeline with an older one.
//!
//! Observers (the message bus, the task manager) never do I/O: a change made
//! while no turn runs calls [`PresentationPersister::notify`], which wakes a
//! single background task. Changes made during a turn are written by the
//! turn-end save, in the same atomic write as the messages.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock, Weak};

use coda_agent::system_context::SystemContextHandle;
use coda_agent::session::FileStamp;
use coda_agent::{SessionTranscriptStore, StoredUsage};
use coda_llm::Message;
use tokio::sync::{Mutex, Notify};

use crate::session_lease::SessionLease;
use crate::state::EngineState;

#[derive(Clone)]
struct Known {
    session: String,
    conversation: u64,
    /// The file when it was seen to have this conversation.
    file: Option<FileStamp>,
}

pub struct PresentationPersister {
    working_dir: PathBuf,
    state: Weak<EngineState>,
    system_context: SystemContextHandle,
    lease: Arc<SessionLease>,
    writer: Mutex<()>,
    /// A session and its name that is not in the transcript yet: there is none before the first
    /// prompt. The next save writes it.
    unsaved_name: std::sync::Mutex<Option<(String, String)>>,
    /// A session and its conversation as this engine read or saved it last.
    known: std::sync::Mutex<Option<Known>>,
    wake: Arc<Notify>,
    started: OnceLock<()>,
    self_ref: OnceLock<Weak<PresentationPersister>>,
}

impl PresentationPersister {
    /// Builds the persister and installs it as `state`'s presentation hook.
    pub fn install(
        working_dir: impl Into<PathBuf>,
        state: &Arc<EngineState>,
        system_context: SystemContextHandle,
        lease: Arc<SessionLease>,
    ) -> Arc<Self> {
        let persister = Arc::new(Self {
            working_dir: working_dir.into(),
            state: Arc::downgrade(state),
            system_context,
            lease,
            writer: Mutex::new(()),
            unsaved_name: Default::default(),
            known: Default::default(),
            wake: Arc::new(Notify::new()),
            started: OnceLock::new(),
            self_ref: OnceLock::new(),
        });
        let _ = persister.self_ref.set(Arc::downgrade(&persister));
        let hook = Arc::downgrade(&persister);
        state.set_presentation_hook(Arc::new(move || {
            if let Some(persister) = hook.upgrade() {
                persister.notify();
            }
        }));
        persister
    }

    /// Asks the background task to write the timeline. Never blocks, never
    /// does I/O; safe to call with any lock held.
    pub fn notify(&self) {
        self.ensure_started();
        self.wake.notify_one();
    }

    /// Lazy because the host is built synchronously, sometimes with no Tokio
    /// runtime at all. A wake before the task exists is kept by `Notify`.
    fn ensure_started(&self) {
        if self.started.get().is_some() {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
        let Some(me) = self.self_ref.get().cloned() else { return };
        if self.started.set(()).is_err() {
            return;
        }
        let wake = Arc::clone(&self.wake);
        runtime.spawn(async move {
            loop {
                wake.notified().await;
                // Holds the persister only while writing, never while parked.
                let Some(persister) = me.upgrade() else { return };
                persister.persist_now().await;
            }
        });
    }

    /// Writes the timeline into the existing transcript now, unless the
    /// newest change is already on disk. A session with no transcript yet
    /// is left alone; its first save carries the timeline.
    pub async fn persist_now(&self) {
        let _writer = self.writer.lock().await;
        let Some(state) = self.state.upgrade() else { return };
        let checkpoint = state.presentation_checkpoint();
        if checkpoint.persisted {
            return;
        }
        let store = SessionTranscriptStore::new(&self.working_dir);
        // Without a transcript nothing is written, so a new session needs no lock for it.
        if !store.has_session(&checkpoint.session_id) {
            return;
        }
        let saved = match self.lease.may_write(&checkpoint.session_id) {
            Ok(()) => store.save_presentation(&checkpoint.session_id, &checkpoint.value).await,
            Err(error) => Err(error),
        };
        match saved {
            Ok(true) => state.mark_presentation_durable(&checkpoint),
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(%error, "cannot persist the presentation timeline");
                state.mark_presentation_persist_failed(&checkpoint);
            }
        }
    }

    /// Saves the conversation of `session_id` together with the timeline,
    /// in one atomic write, under the single writer lock.
    pub async fn save_transcript(
        &self,
        session_id: &str,
        messages: &[Message],
        usage: Option<&StoredUsage>,
    ) -> std::io::Result<()> {
        let _writer = self.writer.lock().await;
        if !messages.is_empty() {
            self.lease.may_write(session_id)?;
        }
        let store = SessionTranscriptStore::new(&self.working_dir);
        let state = self.state.upgrade();
        let checkpoint = state
            .as_ref()
            .map(|s| s.presentation_checkpoint())
            .filter(|c| c.session_id == session_id);
        let result = store
            .save_full(
                session_id,
                messages,
                None,
                usage,
                checkpoint.as_ref().map(|c| &c.value),
                Some(&self.system_context.lasting()),
            )
            .await;
        if let (Some(state), Some(checkpoint)) = (state, checkpoint) {
            match &result {
                Ok(Some(_)) => state.mark_presentation_durable(&checkpoint),
                Ok(None) => {}
                Err(_) => state.mark_presentation_persist_failed(&checkpoint),
            }
        }
        if let Ok(Some(conversation)) = &result {
            self.knows(session_id, *conversation);
        }
        if result.is_ok() {
            self.write_name(&store, session_id).await;
        }
        result.map(drop)
    }

    /// The transcript of `session_id` has this conversation, and the engine has it too.
    pub fn knows(&self, session_id: &str, conversation: u64) {
        *self.known() = Some(Known { session: session_id.to_owned(), conversation, file: None });
    }

    /// Whether another engine saved another conversation in the transcript of `session_id` since then.
    pub async fn is_changed_elsewhere(&self, session_id: &str) -> std::io::Result<bool> {
        let _writer = self.writer.lock().await;
        let known = self.known().clone().filter(|known| known.session == session_id);
        let Some(mut known) = known else { return Ok(false) };
        let (store, session, file) = (SessionTranscriptStore::new(&self.working_dir), session_id.to_owned(), known.file);
        let reading = tokio::task::spawn_blocking(move || store.saved_conversation(&session, file));
        let Some((saved, file)) = reading.await.map_err(std::io::Error::other)?? else { return Ok(false) };
        if saved != known.conversation {
            return Ok(true);
        }
        known.file = Some(file);
        *self.known() = Some(known);
        Ok(false)
    }

    fn known(&self) -> std::sync::MutexGuard<'_, Option<Known>> {
        self.known.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Names the session `session_id`. Without a transcript the name waits for the first save. After
    /// an error the session has the name that it had.
    pub async fn set_name(&self, session_id: &str, name: &str) -> std::io::Result<()> {
        let _writer = self.writer.lock().await;
        let store = SessionTranscriptStore::new(&self.working_dir);
        if store.has_session(session_id) {
            self.lease.may_write(session_id)?;
        }
        let is_saved = store.save_name(session_id, name).await?;
        *self.unsaved() = (!is_saved).then(|| (session_id.to_owned(), name.to_owned()));
        Ok(())
    }

    /// The name of `session_id` that its transcript does not have yet.
    pub fn unsaved_name(&self, session_id: &str) -> Option<String> {
        self.unsaved().clone().filter(|(session, _)| session == session_id).map(|(_, name)| name)
    }

    /// Takes over the unsaved name of an engine that was restarted: the next save writes it.
    pub fn restore_name(&self, session_id: &str, name: &str) {
        *self.unsaved() = Some((session_id.to_owned(), name.to_owned()));
    }

    /// Under the writer lock.
    async fn write_name(&self, store: &SessionTranscriptStore, session_id: &str) {
        let Some(name) = self.unsaved_name(session_id) else { return };
        match store.save_name(session_id, &name).await {
            Ok(true) => *self.unsaved() = None,
            Ok(false) => {}
            Err(error) => tracing::warn!(%error, "cannot persist the name of the session"),
        }
    }

    fn unsaved(&self) -> std::sync::MutexGuard<'_, Option<(String, String)>> {
        self.unsaved_name.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Writes the current system context into the existing transcript of
    /// session_id. A session with no transcript yet is left alone: its
    /// first save carries the context.
    pub async fn persist_system_context(&self, session_id: &str) -> std::io::Result<()> {
        let _writer = self.writer.lock().await;
        let context = self.system_context.lasting();
        let store = SessionTranscriptStore::new(&self.working_dir);
        if !store.has_session(session_id) {
            return Ok(());
        }
        self.lease.may_write(session_id)?;
        store
            .save_system_context(session_id, &context)
            .await
            .map(|_| ())
    }

    /// Holds the single writer lock for a save that does not go through
    /// this type (for example, a fork writing a new transcript).
    pub async fn lock_writer(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.writer.lock().await
    }
}

impl Drop for PresentationPersister {
    fn drop(&mut self) {
        self.wake.notify_waiters();
    }
}
