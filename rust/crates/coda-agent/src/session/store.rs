//! Persists conversation transcripts to `<working_dir>/.coda/sessions/<id>.json`.
//!
//! Mirrors C# `Coda.Sdk.SessionTranscriptStore` exactly in:
//! - on-disk location
//! - JSON format (`{id, createdUtc, messages, systemPromptOverride?}`), plus an
//!   optional `usage` accounting record ([`StoredUsage`]) that older readers
//!   ignore and whose absence means "historical usage unknown", and an
//!   optional `presentation` member (the engine's presentation timeline),
//!   preserved by every save that does not pass one, and an optional `name`
//!   that the person gave the session, kept by every save
//! - atomic write (temp-then-rename; stray `.tmp` removed on failure)
//! - corrupt-tolerant load (returns `None`, never panics)
//! - `createdUtc` is preserved across incremental saves

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use coda_llm::Message;
use coda_proto::state::{CostEstimate, ModelUsage, UsagePair};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::ids;
use crate::system_context::SystemContext;
use super::message_json;

// ─────────────────────────────────────────────────────────────────────────────
// Public types
// ─────────────────────────────────────────────────────────────────────────────

/// When a transcript was written, and its size.
pub type FileStamp = (std::time::SystemTime, u64);

/// A loaded session: its messages plus any optional metadata.
#[derive(Debug)]
pub struct StoredSession {
    pub messages: Vec<Message>,
    /// Tells this conversation from another one. Equal for equal ones, and only within one process.
    pub conversation: u64,
    /// When present, overrides the default system prompt for the session.
    pub system_prompt_override: Option<String>,
    /// The session's usage accounting, when it was saved with one.
    ///
    /// `None` for a transcript written before accounting was persisted (or
    /// whose record is unreadable): its historical usage is **unknown**, which
    /// a reader must not present as a measured zero.
    pub usage: Option<StoredUsage>,
    /// The session's presentation timeline (task completion cards, passive
    /// notifications), exactly as stored: the engine owns its format and
    /// decides whether it is readable. `None` when the transcript has none.
    pub presentation: Option<Value>,
    /// Host-provided system context saved with the session. None when the
    /// transcript has none (or an unreadable one).
    pub system_context: Option<SystemContext>,
    /// The name that the person gave the session. A wrong one in the file counts as none.
    pub name: Option<String>,
}

/// Usage accounting persisted with a session (the transcript's `usage` key),
/// so a resumed session continues its totals instead of restarting at zero.
///
/// Assigned, never added, on restore: loading the same record twice cannot
/// inflate anything.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredUsage {
    /// Cumulative totals of every measured request, by category.
    #[serde(default)]
    pub session: UsagePair,
    /// `false` when the totals do not cover the whole conversation — the
    /// session began before accounting was persisted. A missing flag reads
    /// as partial, the conservative answer.
    #[serde(default)]
    pub complete: bool,
    /// The last measured request: the last known context occupancy. A
    /// restored value is a past measurement, not the current context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_response: Option<UsagePair>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_response_model: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub by_model: Vec<ModelUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<CostEstimate>,
}

/// Lightweight description of one persisted session, returned by
/// [`SessionTranscriptStore::list`].
#[derive(Debug, Clone)]
pub struct SessionSummary {
    pub id: String,
    pub created_utc: DateTime<Utc>,
    pub message_count: usize,
    pub preview: String,
    pub name: Option<String>,
}

// ─────────────────────────────────────────────────────────────────────────────
// Store
// ─────────────────────────────────────────────────────────────────────────────

/// Pre-compaction checkpoints kept per session.
pub const COMPACTION_CHECKPOINTS_KEPT: usize = 5;

/// Persists and loads conversation transcripts.
pub struct SessionTranscriptStore {
    working_dir: PathBuf,
}

impl SessionTranscriptStore {
    pub fn new(working_dir: impl Into<PathBuf>) -> Self {
        Self { working_dir: working_dir.into() }
    }

    /// `<working_dir>/.coda/sessions`.
    pub fn sessions_dir(&self) -> PathBuf {
        self.working_dir.join(".coda").join("sessions")
    }

    /// The planned-restart file for `session_id`: `<id>.restart.json`.
    pub fn restart_file_path(&self, session_id: &str) -> PathBuf {
        self.sessions_dir()
            .join(format!("{session_id}.restart.json"))
    }

    /// The directory holding suspended-subagent files for `session_id`:
    /// `<id>.tasks`.
    pub fn tasks_dir(&self, session_id: &str) -> PathBuf {
        self.sessions_dir().join(format!("{session_id}.tasks"))
    }

    /// The directory holding pre-compaction checkpoints for `session_id`:
    /// `<id>.compactions`.
    pub fn compactions_dir(&self, session_id: &str) -> PathBuf {
        self.sessions_dir().join(format!("{session_id}.compactions"))
    }

    pub fn has_session(&self, session_id: &str) -> bool {
        ids::is_valid(session_id) && self.file_path(session_id).exists()
    }

    fn file_path(&self, session_id: &str) -> PathBuf {
        self.sessions_dir().join(format!("{session_id}.json"))
    }

    /// Saves the history a compaction is about to replace, owner-only and
    /// atomically, as `<compactions_dir>/<UTC yyyyMMddTHHmmssfffZ>.json`
    /// (`-<n>` appended on a name clash), then prunes the directory to the
    /// newest [`COMPACTION_CHECKPOINTS_KEPT`]. Returns the file name.
    ///
    /// The messages use the transcript's own serialisation, so nothing is
    /// persisted that the transcript would not persist.
    pub async fn save_compaction_checkpoint(
        &self,
        session_id: &str,
        messages: &[Message],
        trigger: &str,
        messages_before: usize,
        estimated_tokens_before: usize,
    ) -> std::io::Result<String> {
        if !ids::is_valid(session_id) {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid session id"));
        }
        if messages.is_empty() {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "no messages to checkpoint"));
        }
        let dir = self.compactions_dir(session_id);
        super::private_file::own_folder(&dir)?;

        let now = Utc::now();
        let stem = now.format("%Y%m%dT%H%M%S%3fZ").to_string();
        let mut name = format!("{stem}.json");
        let mut n = 1;
        while tokio::fs::try_exists(dir.join(&name)).await? {
            name = format!("{stem}-{n}.json");
            n += 1;
        }

        let root = json!({
            "version": 1,
            "sessionId": session_id,
            "createdUtc": now.to_rfc3339(),
            "trigger": trigger,
            "messagesBefore": messages_before,
            "estimatedTokensBefore": estimated_tokens_before,
            "messages": message_json::serialize_messages(messages),
        });
        let text = serde_json::to_string(&root)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        super::private_file::write_private_atomic(&dir.join(&name), text.as_bytes()).await?;

        prune_checkpoints(&dir, COMPACTION_CHECKPOINTS_KEPT);
        Ok(name)
    }

    // ── Write ─────────────────────────────────────────────────────────────────

    /// Persist `messages` for `session_id`.
    ///
    /// Skips writing when the message list is empty or the id is invalid.
    /// Preserves the original `createdUtc` so incremental saves do not reset
    /// the session's timestamp.  Uses an atomic temp-then-rename write so a
    /// crash mid-write cannot corrupt an existing transcript.
    pub async fn save(
        &self,
        session_id: &str,
        messages: &[Message],
        system_prompt_override: Option<&str>,
    ) -> std::io::Result<()> {
        self.save_with_usage(session_id, messages, system_prompt_override, None).await
    }

    /// [`Self::save`], also recording the session's usage accounting.
    ///
    /// `usage: None` keeps whatever accounting the file already holds, so a
    /// save that only rewrites the conversation (rewind, import) never
    /// erases the totals.
    pub async fn save_with_usage(
        &self,
        session_id: &str,
        messages: &[Message],
        system_prompt_override: Option<&str>,
        usage: Option<&StoredUsage>,
    ) -> std::io::Result<()> {
        self.save_with_presentation(session_id, messages, system_prompt_override, usage, None).await
    }

    /// [`Self::save_with_usage`], also recording the presentation timeline in
    /// the same atomic write, so the messages and the records that are
    /// anchored to them always come from one commit.
    ///
    /// `presentation: None` keeps whatever member the file already holds.
    pub async fn save_with_presentation(
        &self,
        session_id: &str,
        messages: &[Message],
        system_prompt_override: Option<&str>,
        usage: Option<&StoredUsage>,
        presentation: Option<&Value>,
    ) -> std::io::Result<()> {
        self.save_full(session_id, messages, system_prompt_override, usage, presentation, None).await.map(drop)
    }

    /// [Self::save_with_presentation], also recording the host system
    /// context in the same atomic write. Some replaces the stored context
    /// (an empty one removes it); None keeps whatever the file holds.
    /// Returns the number of the conversation, as [`StoredSession::conversation`]; `None`: nothing was written.
    pub async fn save_full(
        &self,
        session_id: &str,
        messages: &[Message],
        system_prompt_override: Option<&str>,
        usage: Option<&StoredUsage>,
        presentation: Option<&Value>,
        system_context: Option<&SystemContext>,
    ) -> std::io::Result<Option<u64>> {
        if messages.is_empty() || !ids::is_valid(session_id) {
            return Ok(None);
        }

        let path = self.file_path(session_id);
        let existing = read_root(&path).await;
        let created_utc = existing
            .as_ref()
            .and_then(|v| v.get("createdUtc"))
            .and_then(Value::as_str)
            .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or_else(Utc::now);

        let mut root = json!({
            "id": session_id,
            "createdUtc": created_utc.to_rfc3339(),
            "messages": message_json::serialize_messages(messages),
        });

        let conversation = digest(&root["messages"]);

        if let Some(override_prompt) = system_prompt_override {
            root["systemPromptOverride"] = json!(override_prompt);
        }

        let usage = match usage {
            Some(usage) => serde_json::to_value(usage).ok(),
            None => existing.as_ref().and_then(|v| v.get("usage")).cloned(),
        };
        if let Some(usage) = usage {
            root["usage"] = usage;
        }

        let presentation = match presentation {
            Some(presentation) => Some(presentation.clone()),
            None => existing.as_ref().and_then(|v| v.get("presentation")).cloned(),
        };
        if let Some(presentation) = presentation {
            root["presentation"] = presentation;
        }

        let system_context = match system_context {
            Some(context) => context_to_json(context),
            None => existing.as_ref().and_then(|v| v.get("systemContext")).cloned(),
        };
        if let Some(system_context) = system_context {
            root["systemContext"] = system_context;
        }

        if let Some(name) = existing.as_ref().and_then(name_of) {
            root["name"] = json!(name);
        }

        let text = serde_json::to_string(&root)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

        write_atomic(&path, &text).await?;
        Ok(Some(conversation))
    }

    /// Records usage accounting on an **existing** transcript, leaving the
    /// conversation and every other field as they are. Does nothing when the
    /// session has no transcript (or an unreadable one): accounting alone is
    /// not a session.
    pub async fn save_usage(&self, session_id: &str, usage: &StoredUsage) -> std::io::Result<()> {
        if !ids::is_valid(session_id) {
            return Ok(());
        }
        let path = self.file_path(session_id);
        let Some(mut root) = read_root(&path).await else {
            return Ok(());
        };
        if !root.is_object() || root.get("messages").is_none() {
            return Ok(());
        }
        root["usage"] = serde_json::to_value(usage)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let text = serde_json::to_string(&root)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        write_atomic(&path, &text).await
    }

    /// Records the presentation timeline on an **existing** transcript,
    /// leaving the conversation and every other field as they are. Returns
    /// whether anything was written: a session without a (readable)
    /// transcript is left alone, as with [`Self::save_usage`].
    pub async fn save_presentation(&self, session_id: &str, presentation: &Value) -> std::io::Result<bool> {
        if !ids::is_valid(session_id) {
            return Ok(false);
        }
        let path = self.file_path(session_id);
        let Some(mut root) = read_root(&path).await else {
            return Ok(false);
        };
        if !root.is_object() || root.get("messages").is_none() {
            return Ok(false);
        }
        root["presentation"] = presentation.clone();
        let text = serde_json::to_string(&root)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        write_atomic(&path, &text).await?;
        Ok(true)
    }

    /// Records the host system context on an **existing** transcript,
    /// leaving everything else as it is (an empty context removes the
    /// member). Returns whether anything was written: a session without a
    /// (readable) transcript is left alone, and its first save carries the
    /// context instead.
    pub async fn save_system_context(
        &self,
        session_id: &str,
        context: &SystemContext,
    ) -> std::io::Result<bool> {
        if !ids::is_valid(session_id) {
            return Ok(false);
        }
        let path = self.file_path(session_id);
        let Some(mut root) = read_root(&path).await else {
            return Ok(false);
        };
        let Some(object) = root.as_object_mut() else {
            return Ok(false);
        };
        if !object.contains_key("messages") {
            return Ok(false);
        }
        match context_to_json(context) {
            Some(value) => {
                object.insert("systemContext".into(), value);
            }
            None => {
                object.remove("systemContext");
            }
        }
        let text = serde_json::to_string(&root)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        write_atomic(&path, &text).await?;
        Ok(true)
    }

    /// Names an **existing** transcript, leaving everything else as it is. `false`: the session has
    /// no transcript yet. One that cannot be read or written is an error.
    pub async fn save_name(&self, session_id: &str, name: &str) -> std::io::Result<bool> {
        if !ids::is_valid(session_id) {
            return Ok(false);
        }
        let path = self.file_path(session_id);
        let text = match tokio::fs::read_to_string(&path).await {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        let mut root: Value = serde_json::from_str(&text)?;
        if root.get("messages").is_none() {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "not a transcript"));
        }
        root["name"] = json!(name);
        let text = serde_json::to_string(&root)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        write_atomic(&path, &text).await?;
        Ok(true)
    }

    // ── Read ──────────────────────────────────────────────────────────────────

    /// Load the messages for `session_id`, or `None` if not found / corrupt.
    pub async fn load(&self, session_id: &str) -> Option<Vec<Message>> {
        self.load_session(session_id).await.map(|s| s.messages)
    }

    /// Load the full stored session (messages + metadata), or `None` if not
    /// found, invalid id, or corrupt file.  Never panics.
    pub async fn load_session(&self, session_id: &str) -> Option<StoredSession> {
        if !ids::is_valid(session_id) {
            return None;
        }
        let path = self.file_path(session_id);
        if !path.exists() {
            return None;
        }
        load_session_from_path(&path).await
    }

    /// The number of the conversation in the file now, and when the file was written and its size. `None`:
    /// there is no file, or it is as in `known`. It reads on this thread.
    pub fn saved_conversation(
        &self,
        session_id: &str,
        known: Option<FileStamp>,
    ) -> std::io::Result<Option<(u64, FileStamp)>> {
        if !ids::is_valid(session_id) {
            return Ok(None);
        }
        let path = self.file_path(session_id);
        let read = || -> std::io::Result<_> {
            // Before the text: a file that is replaced in between is read again the next time.
            let file = std::fs::metadata(&path)?;
            let stamp = (file.modified()?, file.len());
            if known == Some(stamp) {
                return Ok(None);
            }
            let root: Value = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
            let messages = root.get("messages");
            let messages = messages.ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "not a transcript"))?;
            Ok(Some((digest(messages), stamp)))
        };
        match read() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            result => result,
        }
    }

    // ── List ──────────────────────────────────────────────────────────────────

    /// Return summaries of all persisted sessions, newest first.
    /// Corrupt or unreadable files are silently skipped.
    pub fn list(&self) -> Vec<SessionSummary> {
        let dir = self.sessions_dir();
        if !dir.is_dir() {
            return Vec::new();
        }

        let mut summaries = Vec::new();
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => return Vec::new(),
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let is_restart_file = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".restart.json"));
            if is_restart_file {
                continue;
            }
            if let Some(s) = read_summary_from_path(&path) {
                summaries.push(s);
            }
        }
        summaries.sort_by(|a, b| b.created_utc.cmp(&a.created_utc));
        summaries
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Private helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Orders checkpoint names oldest first: by timestamp, then clash suffix.
fn checkpoint_order(name: &str) -> (&str, u64) {
    let stem = name.strip_suffix(".json").unwrap_or(name);
    match stem.rsplit_once('-') {
        Some((base, n)) => match n.parse() {
            Ok(n) => (base, n),
            Err(_) => (stem, 0),
        },
        None => (stem, 0),
    }
}

/// Deletes all but the newest `keep` checkpoint files in `dir`. Best effort:
/// a file that cannot be removed is left for the next pruning.
fn prune_checkpoints(dir: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.ends_with(".json") && !n.starts_with('.'))
        .collect();
    if names.len() <= keep {
        return;
    }
    names.sort_by(|a, b| checkpoint_order(a).cmp(&checkpoint_order(b)));
    for name in &names[..names.len() - keep] {
        let _ = std::fs::remove_file(dir.join(name));
    }
}

/// The transcript currently on disk, parsed, or `None` when it is missing or
/// corrupt (a corrupt file is overwritten by the next save, as before).
async fn read_root(path: &Path) -> Option<Value> {
    let text = tokio::fs::read_to_string(path).await.ok()?;
    serde_json::from_str::<Value>(&text).ok()
}

fn digest(messages: &Value) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    messages.hash(&mut hasher);
    hasher.finish()
}

/// The name in a transcript or a bundle, checked as one that the person types. A wrong one counts as
/// none.
pub(super) fn name_of(root: &Value) -> Option<String> {
    coda_proto::session_name(root.get("name")?.as_str()?).ok()
}

/// Load a stored session from an arbitrary path (used by load_session and bundle import).
pub(super) async fn load_session_from_path(path: &Path) -> Option<StoredSession> {
    let text = tokio::fs::read_to_string(path).await.ok()?;
    let root: Value = serde_json::from_str(&text).ok()?;
    let messages_raw = root.get("messages")?;
    let messages = message_json::deserialize_messages(messages_raw);
    let system_prompt_override = root
        .get("systemPromptOverride")
        .and_then(|v| v.as_str())
        .map(|s| s.to_owned());
    let usage = root
        .get("usage")
        .and_then(|v| serde_json::from_value::<StoredUsage>(v.clone()).ok());
    let presentation = root.get("presentation").cloned();
    let system_context = root.get("systemContext").and_then(context_from_json);
    Some(StoredSession { messages, conversation: digest(messages_raw), system_prompt_override, usage, presentation, system_context, name: name_of(&root) })
}

/// [{key, text}, ...], or None for an empty context.
fn context_to_json(context: &SystemContext) -> Option<Value> {
    if context.is_empty() {
        return None;
    }
    Some(Value::Array(
        context.entries().map(|(key, text)| json!({ "key": key, "text": text })).collect(),
    ))
}

/// An unreadable or invalid member is dropped rather than half-applied.
fn context_from_json(value: &Value) -> Option<SystemContext> {
    let entries: Vec<(&str, &str)> = value
        .as_array()?
        .iter()
        .map(|e| Some((e.get("key")?.as_str()?, e.get("text")?.as_str()?)))
        .collect::<Option<_>>()?;
    SystemContext::from_entries(&entries).ok().filter(|c| !c.is_empty())
}

fn read_summary_from_path(path: &Path) -> Option<SessionSummary> {
    let text = std::fs::read_to_string(path).ok()?;
    let root: Value = serde_json::from_str(&text).ok()?;

    let id = root
        .get("id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_owned())
        .or_else(|| {
            path.file_stem()
                .and_then(|s| s.to_str())
                .map(|s| s.to_owned())
        })?;

    let created_utc = root
        .get("createdUtc")
        .and_then(|v| v.as_str())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|| {
            path.metadata()
                .and_then(|m| m.modified())
                .map(|t| DateTime::<Utc>::from(t))
                .unwrap_or_else(|_| Utc::now())
        });

    let messages_arr = root.get("messages").and_then(|v| v.as_array());
    let message_count = messages_arr.map(|a| a.len()).unwrap_or(0);
    let preview = extract_preview(messages_arr);

    Some(SessionSummary { id, created_utc, message_count, preview, name: name_of(&root) })
}

/// Byte budget for the one-line session preview shown in listings.
const PREVIEW_BYTES: usize = 80;

fn extract_preview(messages_arr: Option<&Vec<Value>>) -> String {    let arr = match messages_arr {
        Some(a) => a,
        None => return String::new(),
    };
    for msg in arr {
        let obj = match msg.as_object() {
            Some(o) => o,
            None => continue,
        };
        let role = obj.get("role").and_then(|v| v.as_str()).unwrap_or("");
        if !role.eq_ignore_ascii_case("user") {
            continue;
        }
        let blocks = match obj.get("blocks").and_then(|v| v.as_array()) {
            Some(b) => b,
            None => continue,
        };
        for block in blocks {
            let bobj = match block.as_object() {
                Some(o) => o,
                None => continue,
            };
            if bobj.get("type").and_then(|v| v.as_str()) == Some("text") {
                let text = bobj.get("text").and_then(|v| v.as_str()).unwrap_or("");
                // Boundary-safe: a raw `text[..80]` panics whenever byte 80
                // lands inside a multi-byte character, which a Japanese or
                // Cyrillic prompt does almost immediately. That took down
                // `session/listSessions` for *every* session, not just the
                // offending one.
                return coda_proto::history::truncate_text(text, PREVIEW_BYTES).0;
            }
        }
    }
    String::new()
}

/// Atomic write: serialize to a temp file then rename over the target.
/// Removes the temp file if the rename fails so no stray `.tmp` accumulates.
pub(super) async fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or(Path::new("."));
    tokio::fs::create_dir_all(parent).await?;

    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("session");
    let temp_name = format!(".{stem}.{}.tmp", uuid::Uuid::new_v4().simple());
    let temp = parent.join(&temp_name);

    let result: std::io::Result<()> = async {
        tokio::fs::write(&temp, text.as_bytes()).await?;
        tokio::fs::rename(&temp, path).await
    }
    .await;

    if result.is_err() {
        let _ = tokio::fs::remove_file(&temp).await;
    }
    result
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use coda_llm::{Content, Correlation, Message, Role};

    /// BUG 8 class: the preview was cut with a raw byte slice, so a saved
    /// session whose opening prompt has a multi-byte character straddling
    /// byte 80 panicked — taking down `session/listSessions` for *every*
    /// session, not just the offending one, and leaving the user unable to
    /// list or resume anything until the file was deleted by hand.
    #[test]
    fn a_session_preview_never_splits_a_character() {
        let ascii = "a".repeat(79);
        for ch in ['\u{00E9}', '\u{2500}', '\u{1F600}', '\u{65E5}'] {
            let text = format!("{ascii}{ch} and then some more text");
            let messages = vec![json!({
                "role": "user",
                "blocks": [{ "type": "text", "text": text }],
            })];

            let preview = extract_preview(Some(&messages));

            // Non-empty first: without this the test passes vacuously when the
            // message shape stops matching, which is exactly how it hid the
            // bug on its first run.
            assert!(!preview.is_empty(), "the preview must actually be extracted");
            assert!(
                text.starts_with(&preview),
                "the preview must be a prefix of the prompt",
            );
            assert!(preview.len() <= 80, "byte budget exceeded: {}", preview.len());
        }
    }

    /// Non-Latin prompts are the common case this broke on, not an exotic one.
    #[test]
    fn a_wholly_non_latin_session_preview_is_safe() {
        let text = "日本語のテキストです。".repeat(20);
        let messages = vec![json!({
            "role": "user",
            "blocks": [{ "type": "text", "text": text }],
        })];

        let preview = extract_preview(Some(&messages));

        assert!(!preview.is_empty(), "the preview must actually be extracted");
        assert!(text.starts_with(&preview));
        assert!(preview.len() <= 80);
    }

    fn make_store(dir: &tempfile::TempDir) -> SessionTranscriptStore {
        SessionTranscriptStore::new(dir.path())
    }

    #[tokio::test]
    async fn save_and_load_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = make_store(&dir);
        let msgs = vec![Message::user("hello"), Message::assistant("world")];
        store.save("abc123456789", &msgs, None).await.unwrap();
        let loaded = store.load("abc123456789").await.unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].text(), "hello");
        assert_eq!(loaded[1].text(), "world");
    }

    #[tokio::test]
    async fn empty_messages_do_not_create_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = make_store(&dir);
        store.save("abc123456789", &[], None).await.unwrap();
        assert!(store.load("abc123456789").await.is_none());
    }

    #[tokio::test]
    async fn invalid_id_does_not_create_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = make_store(&dir);
        let msgs = vec![Message::user("hi")];
        store.save("../evil", &msgs, None).await.unwrap();
        // nothing was written
        assert!(!dir.path().join(".coda").join("sessions").join("..").join("evil.json").exists());
    }

    #[tokio::test]
    async fn load_nonexistent_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let store = make_store(&dir);
        assert!(store.load("nothere123456").await.is_none());
    }

    #[tokio::test]
    async fn corrupt_file_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let store = make_store(&dir);
        let sessions_dir = dir.path().join(".coda").join("sessions");
        tokio::fs::create_dir_all(&sessions_dir).await.unwrap();
        tokio::fs::write(sessions_dir.join("abc123456789.json"), b"not json").await.unwrap();
        assert!(store.load("abc123456789").await.is_none());
    }

    #[tokio::test]
    async fn created_utc_preserved_across_saves() {
        let dir = tempfile::tempdir().unwrap();
        let store = make_store(&dir);
        let id = "abc123456789";
        let msgs = vec![Message::user("first")];
        store.save(id, &msgs, None).await.unwrap();

        let path = dir.path().join(".coda").join("sessions").join(format!("{id}.json"));
        let v: Value = serde_json::from_str(&tokio::fs::read_to_string(&path).await.unwrap()).unwrap();
        let ts1 = v["createdUtc"].as_str().unwrap().to_owned();

        // Second save should preserve createdUtc.
        let msgs2 = vec![Message::user("first"), Message::assistant("second")];
        store.save(id, &msgs2, None).await.unwrap();

        let v2: Value = serde_json::from_str(&tokio::fs::read_to_string(&path).await.unwrap()).unwrap();
        let ts2 = v2["createdUtc"].as_str().unwrap().to_owned();
        assert_eq!(ts1, ts2, "createdUtc must be preserved across incremental saves");
    }

    #[tokio::test]
    async fn system_prompt_override_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let store = make_store(&dir);
        let msgs = vec![Message::user("hello")];
        store.save("abc123456789", &msgs, Some("custom prompt")).await.unwrap();
        let stored = store.load_session("abc123456789").await.unwrap();
        assert_eq!(stored.system_prompt_override.as_deref(), Some("custom prompt"));
    }

    const ID: &str = "abc123456789";

    #[tokio::test]
    async fn a_name_is_kept_by_each_later_save() {
        let dir = tempfile::tempdir().unwrap();
        let store = make_store(&dir);
        assert!(!store.save_name(ID, "Early").await.unwrap(), "no transcript is invented");
        assert!(store.load_session(ID).await.is_none());
        store.save(ID, &[Message::user("hi")], None).await.unwrap();
        assert_eq!(store.load_session(ID).await.unwrap().name, None);
        assert_eq!(store.list()[0].name, None);
        assert!(store.save_name(ID, "Release notes").await.unwrap());
        store.save(ID, &[Message::user("hi"), Message::assistant("yo")], None).await.unwrap();
        store.save_usage(ID, &accounting()).await.unwrap();
        let stored = store.load_session(ID).await.unwrap();
        assert_eq!((stored.name.as_deref(), stored.messages.len()), (Some("Release notes"), 2));
        assert_eq!(store.list()[0].name.as_deref(), Some("Release notes"));
    }

    #[tokio::test]
    async fn a_wrong_name_in_a_file_is_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let store = make_store(&dir);
        store.save(ID, &[Message::user("hi")], None).await.unwrap();
        let path = store.file_path(ID);
        let mut root: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        for (written, read) in [
            (json!("  Shop   two "), Some("Shop two")), (json!("a\nb"), None), (json!("a\u{202e}b"), None),
            (json!("x".repeat(61)), None), (json!(""), None), (json!(7), None), (json!(null), None),
        ] {
            root["name"] = written.clone();
            std::fs::write(&path, root.to_string()).unwrap();
            assert_eq!(store.load_session(ID).await.unwrap().name.as_deref(), read, "{written}");
            assert_eq!(store.list()[0].name.as_deref(), read, "{written}");
            store.save(ID, &[Message::user("hi")], None).await.unwrap();
            let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(saved.get("name").and_then(Value::as_str), read, "{written}");
        }
    }

    fn accounting() -> StoredUsage {
        use coda_proto::state::UsagePair;
        StoredUsage {
            session: UsagePair::from_counts(10, 565_000, 20_000, 0, 624),
            complete: true,
            last_response: Some(UsagePair::from_counts(0, 200_000, 0, 0, 75)),
            last_response_model: Some("claude-opus-5.5".into()),
            ..StoredUsage::default()
        }
    }

    #[tokio::test]
    async fn usage_accounting_round_trips_with_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let store = make_store(&dir);
        let id = "abc123456789";
        store
            .save_with_usage(id, &[Message::user("hi")], None, Some(&accounting()))
            .await
            .unwrap();
        let stored = store.load_session(id).await.unwrap();
        assert_eq!(stored.usage, Some(accounting()));
    }

    #[tokio::test]
    async fn a_save_without_accounting_keeps_what_is_on_disk() {
        // Rewind and the other message-only saves must not erase the totals
        // the session has already accumulated.
        let dir = tempfile::tempdir().unwrap();
        let store = make_store(&dir);
        let id = "abc123456789";
        store
            .save_with_usage(id, &[Message::user("hi")], None, Some(&accounting()))
            .await
            .unwrap();
        store.save(id, &[Message::user("hi"), Message::assistant("yo")], None).await.unwrap();
        let stored = store.load_session(id).await.unwrap();
        assert_eq!(stored.messages.len(), 2);
        assert_eq!(stored.usage, Some(accounting()));
    }

    #[tokio::test]
    async fn accounting_can_be_attached_to_an_existing_session_only() {
        let dir = tempfile::tempdir().unwrap();
        let store = make_store(&dir);
        let id = "abc123456789";
        store.save_usage(id, &accounting()).await.unwrap();
        assert!(store.load_session(id).await.is_none(), "no transcript is invented");

        store.save(id, &[Message::user("hi")], Some("p")).await.unwrap();
        store.save_usage(id, &accounting()).await.unwrap();
        let stored = store.load_session(id).await.unwrap();
        assert_eq!(stored.usage, Some(accounting()));
        assert_eq!(stored.system_prompt_override.as_deref(), Some("p"));
        assert_eq!(stored.messages.len(), 1);
    }

    #[tokio::test]
    async fn a_transcript_from_before_accounting_loads_without_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = make_store(&dir);
        let id = "abc123456789";
        store.save(id, &[Message::user("hi")], None).await.unwrap();
        let stored = store.load_session(id).await.unwrap();
        assert_eq!(stored.usage, None, "unknown history, not a measured zero");

        // A malformed record is unknown too, and costs nothing else.
        let path = dir.path().join(".coda").join("sessions").join(format!("{id}.json"));
        let mut root: Value =
            serde_json::from_str(&tokio::fs::read_to_string(&path).await.unwrap()).unwrap();
        root["usage"] = json!("garbage");
        tokio::fs::write(&path, root.to_string()).await.unwrap();
        let stored = store.load_session(id).await.unwrap();
        assert_eq!(stored.usage, None);
        assert_eq!(stored.messages.len(), 1);
    }

    #[tokio::test]
    async fn the_presentation_member_round_trips_and_survives_saves_that_omit_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = make_store(&dir);
        let id = "abc123456789";
        let timeline = json!({ "format": 1, "timelineId": "tl", "records": [] });
        assert!(!store.save_presentation(id, &timeline).await.unwrap(), "no transcript is invented");
        assert!(store.load_session(id).await.is_none());

        store
            .save_with_presentation(id, &[Message::user("hi")], None, Some(&accounting()), Some(&timeline))
            .await
            .unwrap();
        assert_eq!(store.load_session(id).await.unwrap().presentation, Some(timeline.clone()));

        store
            .save_with_usage(id, &[Message::user("hi"), Message::assistant("yo")], None, Some(&accounting()))
            .await
            .unwrap();
        store.save_usage(id, &accounting()).await.unwrap();
        let stored = store.load_session(id).await.unwrap();
        assert_eq!(stored.messages.len(), 2);
        assert_eq!(stored.presentation, Some(timeline));

        let newer = json!({ "format": 1, "timelineId": "tl", "changeSeq": 4, "records": [] });
        assert!(store.save_presentation(id, &newer).await.unwrap());
        let stored = store.load_session(id).await.unwrap();
        assert_eq!(stored.presentation, Some(newer));
        assert_eq!(stored.messages.len(), 2, "only the member is rewritten");
        assert_eq!(stored.usage, Some(accounting()));
    }

    #[tokio::test]
    async fn the_system_context_round_trips_and_survives_saves_that_omit_it() {
        use crate::system_context::SystemContext;

        let dir = tempfile::tempdir().unwrap();
        let store = make_store(&dir);
        let id = "abc123456789";
        let context = SystemContext::from_entries(&[("audit", "recorded"), ("a", "b")]).unwrap();
        assert!(!store.save_system_context(id, &context).await.unwrap(), "no transcript is invented");

        store
            .save_full(id, &[Message::user("hi")], None, None, None, Some(&context))
            .await
            .unwrap();
        assert_eq!(store.load_session(id).await.unwrap().system_context, Some(context.clone()));

        store.save_with_usage(id, &[Message::user("hi"), Message::assistant("yo")], None, None).await.unwrap();
        assert_eq!(store.load_session(id).await.unwrap().system_context, Some(context.clone()));

        let changed = SystemContext::from_entries(&[("audit", "changed")]).unwrap();
        assert!(store.save_system_context(id, &changed).await.unwrap());
        assert_eq!(store.load_session(id).await.unwrap().system_context, Some(changed));

        assert!(store.save_system_context(id, &SystemContext::default()).await.unwrap());
        assert_eq!(store.load_session(id).await.unwrap().system_context, None);
        store.save_full(id, &[Message::user("x")], None, None, None, Some(&context)).await.unwrap();
        store.save_full(id, &[Message::user("x")], None, None, None, Some(&SystemContext::default())).await.unwrap();
        assert_eq!(store.load_session(id).await.unwrap().system_context, None);
    }

    #[tokio::test]
    async fn a_corrupt_presentation_member_is_reported_not_emptied() {
        let dir = tempfile::tempdir().unwrap();
        let store = make_store(&dir);
        let id = "abc123456789";
        store.save(id, &[Message::user("hi")], None).await.unwrap();
        assert_eq!(store.load_session(id).await.unwrap().presentation, None);

        let path = dir.path().join(".coda").join("sessions").join(format!("{id}.json"));
        let mut root: Value =
            serde_json::from_str(&tokio::fs::read_to_string(&path).await.unwrap()).unwrap();
        root["presentation"] = json!("garbage");
        tokio::fs::write(&path, root.to_string()).await.unwrap();
        let stored = store.load_session(id).await.unwrap();
        assert_eq!(stored.presentation, Some(json!("garbage")), "returned as stored; the engine judges it");
        assert_eq!(stored.messages.len(), 1);
    }

    #[tokio::test]
    async fn list_returns_sessions_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        let store = make_store(&dir);
        store.save("aaa111111111", &[Message::user("first")], None).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        store.save("bbb222222222", &[Message::user("second")], None).await.unwrap();

        let list = store.list();
        assert_eq!(list.len(), 2);
        // Newer session must appear first.
        assert_eq!(list[0].id, "bbb222222222");
        assert_eq!(list[1].id, "aaa111111111");
    }

    #[tokio::test]
    async fn list_empty_when_no_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let store = make_store(&dir);
        assert!(store.list().is_empty());
    }

    #[tokio::test]
    async fn list_skips_corrupt_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = make_store(&dir);
        let sdir = dir.path().join(".coda").join("sessions");
        tokio::fs::create_dir_all(&sdir).await.unwrap();
        tokio::fs::write(sdir.join("corrupt123456.json"), b"{bad}").await.unwrap();
        store.save("good1234567a", &[Message::user("hi")], None).await.unwrap();
        let list = store.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "good1234567a");
    }

    #[tokio::test]
    async fn list_skips_restart_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = make_store(&dir);
        store
            .save("abc123456789", &[Message::user("hi")], None)
            .await
            .unwrap();
        std::fs::write(store.restart_file_path("abc123456789"), b"{}").unwrap();

        let list = store.list();

        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "abc123456789");
    }

    #[test]
    fn restart_file_path_and_tasks_dir_layout() {
        let dir = tempfile::tempdir().unwrap();
        let store = make_store(&dir);
        let sessions = Path::new(".coda").join("sessions");

        assert_eq!(store.sessions_dir(), dir.path().join(&sessions));
        assert!(
            store
                .restart_file_path("abc")
                .ends_with(sessions.join("abc.restart.json"))
        );
        assert!(store.tasks_dir("abc").ends_with(sessions.join("abc.tasks")));
    }

    #[tokio::test]
    async fn preview_extracted_from_first_user_text_block() {
        let dir = tempfile::tempdir().unwrap();
        let store = make_store(&dir);
        let msgs = vec![
            Message::new(
                Role::User,
                vec![Content::ToolResult {
                    tool_use_id: "t".into(),
                    content: "not preview".into(),
                    is_error: false,
                    correlation: Correlation::default(),
                    status: None,
                }],
            ),
            Message::user("actual preview text"),
        ];
        store.save("abc123456789", &msgs, None).await.unwrap();
        let list = store.list();
        assert_eq!(list[0].preview, "actual preview text");
    }

    #[tokio::test]
    async fn invalid_id_load_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let store = make_store(&dir);
        // path traversal id
        assert!(store.load("../evil").await.is_none());
        assert!(store.load("../../etc/passwd").await.is_none());
    }

    #[tokio::test]
    async fn tool_use_and_result_round_trip_in_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let store = make_store(&dir);
        let id = "abc123456789";
        let msgs = vec![
            Message::user("do thing"),
            Message::new(
                Role::Assistant,
                vec![Content::ToolUse {
                    id: "tu1".into(),
                    name: "shell".into(),
                    input_json: r#"{"cmd":"ls"}"#.into(),
                    correlation: Correlation::default(),
                }],
            ),
            Message::new(
                Role::User,
                vec![Content::ToolResult {
                    tool_use_id: "tu1".into(),
                    content: "file1\nfile2".into(),
                    is_error: false,
                    correlation: Correlation::default(),
                    status: None,
                }],
            ),
        ];
        store.save(id, &msgs, None).await.unwrap();
        let loaded = store.load(id).await.unwrap();
        assert_eq!(loaded.len(), 3);
        assert!(matches!(&loaded[1].content[0], Content::ToolUse { name, .. } if name == "shell"));
        assert!(matches!(&loaded[2].content[0], Content::ToolResult { tool_use_id, .. } if tool_use_id == "tu1"));
    }

    #[tokio::test]
    async fn compaction_checkpoints_keep_the_newest_five() {
        let dir = tempfile::tempdir().unwrap();
        let store = make_store(&dir);
        let id = "abc123456789";
        let mut names = Vec::new();
        for i in 0..7 {
            let msgs = vec![Message::user(format!("prompt {i}")), Message::assistant("ok")];
            names.push(store.save_compaction_checkpoint(id, &msgs, "manual", 2, 10 + i).await.unwrap());
        }

        let mut kept: Vec<String> = std::fs::read_dir(store.compactions_dir(id))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        kept.sort();
        assert_eq!(kept.len(), COMPACTION_CHECKPOINTS_KEPT);
        let mut expected = names[2..].to_vec();
        expected.sort();
        assert_eq!(kept, expected, "the two oldest are pruned");

        let newest = store.compactions_dir(id).join(names.last().unwrap());
        let root: Value = serde_json::from_str(&std::fs::read_to_string(newest).unwrap()).unwrap();
        assert_eq!(root["version"], 1);
        assert_eq!(root["sessionId"], id);
        assert_eq!(root["trigger"], "manual");
        assert_eq!(root["messagesBefore"], 2);
        assert_eq!(root["estimatedTokensBefore"], 16);
        assert!(root["createdUtc"].as_str().is_some());
        let messages = message_json::deserialize_messages(&root["messages"]);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].text(), "prompt 6");
    }

    /// The cleaning would delete what is in a folder of the person.
    #[tokio::test]
    async fn a_linked_folder_of_checkpoints_is_replaced_and_its_files_stay() {
        let (dir, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mine: Vec<_> = (0..8).map(|n| home.path().join(format!("{n}.json"))).collect();
        for file in &mine {
            std::fs::write(file, "MINE").unwrap();
        }
        let store = make_store(&dir);
        std::fs::create_dir_all(store.sessions_dir()).unwrap();
        let folder = store.compactions_dir("abc");
        crate::session::lock::tests::link_folder(home.path(), &folder);
        let name = store.save_compaction_checkpoint("abc", &[Message::user("hi")], "auto", 1, 1).await.unwrap();
        assert!(mine.iter().all(|file| file.exists()));
        assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), mine.len(), "nothing is added");
        assert!(folder.join(name).exists());
    }

    #[tokio::test]
    async fn a_compaction_checkpoint_needs_a_valid_id_and_messages() {
        let dir = tempfile::tempdir().unwrap();
        let store = make_store(&dir);
        let msgs = [Message::user("hi")];

        let bad_id = store.save_compaction_checkpoint("../escape", &msgs, "auto", 1, 1).await;
        assert_eq!(bad_id.unwrap_err().kind(), std::io::ErrorKind::InvalidInput);
        let empty = store.save_compaction_checkpoint("abc123456789", &[], "auto", 0, 0).await;
        assert_eq!(empty.unwrap_err().kind(), std::io::ErrorKind::InvalidInput);
        assert!(!store.sessions_dir().exists());
    }

    #[tokio::test]
    async fn list_skips_the_compactions_directory() {
        let dir = tempfile::tempdir().unwrap();
        let store = make_store(&dir);
        let id = "abc123456789";
        store.save(id, &[Message::user("hi")], None).await.unwrap();
        store.save_compaction_checkpoint(id, &[Message::user("hi")], "auto", 1, 1).await.unwrap();

        let list = store.list();

        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, id);
    }
}
