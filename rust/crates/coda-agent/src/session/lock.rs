//! At most one engine has a session active: it holds the operating system's lock on
//! `<working_dir>/.coda/sessions/<id>.lock`. The system lets go of it when the process ends, however it ends.
//!
//! The file stays. Without a holder it means nothing, whatever is in it: only the lock counts. Its text names
//! the holder for the person.
//!
//! An engine that is being replaced shares its lock with its successor ([`SessionLock::offer`]), so there is
//! no moment in which a third one can take the session.

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Local, Utc};
use serde::{Deserialize, Serialize};

use super::ids;

/// An engine that is closing, or was killed a moment ago, needs a moment until the lock is free.
pub const LOCK_WAIT: Duration = Duration::from_secs(3);
const LOCK_LOOK: Duration = Duration::from_millis(50);

/// Who has the session. For the person only: nothing is decided by it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Holder {
    pub process_id: Option<u32>,
    pub since: Option<DateTime<Utc>>,
}

impl Holder {
    /// What the person reads when the session cannot be opened.
    pub fn refusal(&self, session_id: &str) -> String {
        let since = self.since.map(|since| {
            let since = since.with_timezone(&Local);
            let is_today = since.date_naive() == Local::now().date_naive();
            since.format(if is_today { "since %H:%M" } else { "since %Y-%m-%d %H:%M" }).to_string()
        });
        let known: Vec<_> = self.process_id.map(|id| format!("process {id}")).into_iter().chain(since).collect();
        let known = if known.is_empty() { String::new() } else { format!(" ({})", known.join(", ")) };
        let is_plain = session_id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
        let id = if is_plain { session_id.to_owned() } else { format!("\"{session_id}\"") };
        format!(
            "This session is already open in another window{known}. To work on a separate copy, run coda --fork {id}."
        )
    }
}

/// Why there is no lock.
#[derive(Debug)]
pub enum NotLocked {
    /// Another engine has the session.
    InUse(Holder),
    /// It cannot be found out here, for example because the file system has no locks.
    Unavailable(std::io::Error),
}

/// What the file says of its holder.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Note {
    process_id: Option<u32>,
    since: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    successor: Option<String>,
}

/// The lock of one session. Dropping it lets go of the session.
#[derive(Debug)]
pub struct SessionLock {
    file: File,
    since: DateTime<Utc>,
}

impl SessionLock {
    pub fn path(working_dir: &Path, session_id: &str) -> PathBuf {
        working_dir.join(".coda").join("sessions").join(format!("{session_id}.lock"))
    }

    /// Takes the lock, or says at once why not. `successor`: the key that the holder gave to the engine that
    /// replaces it.
    pub fn try_take(
        working_dir: &Path,
        session_id: &str,
        since: DateTime<Utc>,
        successor: Option<&str>,
    ) -> Result<Self, NotLocked> {
        if !ids::is_valid(session_id) {
            return Err(NotLocked::Unavailable(ErrorKind::InvalidInput.into()));
        }
        let path = Self::path(working_dir, session_id);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(NotLocked::Unavailable)?;
        }
        let (mut file, can_write) = open(&path).map_err(NotLocked::Unavailable)?;
        let mut taken = os::try_exclusive(&file);
        if let (Err(_), Some(key)) = (&taken, successor) {
            // A key counts only while the holder shares the lock, and only once.
            if os::try_shared(&file).is_ok() {
                if Note::read(&mut file).and_then(|note| note.successor).as_deref() == Some(key) {
                    taken = Ok(());
                } else {
                    os::unlock(&file);
                }
            }
        }
        match taken {
            Ok(()) => {}
            Err(error) if os::is_held(&error) => {
                // Who cannot write in the file cannot know whether the holder could.
                let note = if can_write { Note::read(&mut file) } else { None }.unwrap_or_default();
                return Err(NotLocked::InUse(Holder { process_id: note.process_id, since: note.since }));
            }
            Err(error) => return Err(NotLocked::Unavailable(error)),
        }
        let mut lock = Self { file, since };
        lock.write_note();
        Ok(lock)
    }

    /// [`Self::try_take`], and for at most `wait` again while another one has the session.
    pub async fn take(
        working_dir: &Path,
        session_id: &str,
        since: DateTime<Utc>,
        successor: Option<&str>,
        wait: Duration,
    ) -> Result<Self, NotLocked> {
        let end = tokio::time::Instant::now() + wait;
        loop {
            match Self::try_take(working_dir, session_id, since, successor) {
                Err(error) if error.may_pass() && tokio::time::Instant::now() < end => {
                    tokio::time::sleep(LOCK_LOOK).await;
                }
                result => return result,
            }
        }
    }

    /// From now on the engine that has this key can take the lock too. Everybody else is still refused.
    pub fn offer(&mut self) -> std::io::Result<String> {
        let key = uuid::Uuid::new_v4().simple().to_string();
        Note { successor: Some(key.clone()), ..self.note() }.write(&mut self.file)?;
        os::share(&self.file)?;
        Ok(key)
    }

    /// The successor did not come: its key is worth nothing any more.
    pub fn withdraw_offer(&mut self) {
        self.write_note();
    }

    fn note(&self) -> Note {
        Note { process_id: Some(std::process::id()), since: Some(self.since), successor: None }
    }

    /// A note that is not true is worse than none.
    fn write_note(&mut self) {
        if let Err(error) = self.note().write(&mut self.file) {
            tracing::warn!(%error, "cannot note who has the session");
            let _ = self.file.set_len(0);
        }
    }
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        // After a handover the note is the one of the successor.
        let note = Note::read(&mut self.file).unwrap_or_default();
        if note.process_id == Some(std::process::id()) && note.since == Some(self.since) {
            let _ = self.file.set_len(0);
        }
        // Not only by closing the file: a child process that got it by accident would hold it on.
        os::unlock(&self.file);
    }
}

impl NotLocked {
    /// A holder can be closing, and a backup can have the file open for a moment without sharing it.
    fn may_pass(&self) -> bool {
        match self {
            Self::InUse(_) => true,
            Self::Unavailable(error) => os::is_open_elsewhere(error),
        }
    }
}

impl Note {
    fn read(file: &mut File) -> Option<Self> {
        let mut text = String::new();
        file.seek(SeekFrom::Start(0)).ok()?;
        file.take(4096).read_to_string(&mut text).ok()?;
        serde_json::from_str(&text).ok()
    }

    fn write(&self, file: &mut File) -> std::io::Result<()> {
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&serde_json::to_vec(self)?)
    }
}

/// The file, and whether it can be written. One that is read-only can be locked all the same.
fn open(path: &Path) -> std::io::Result<(File, bool)> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    os::forbid_deletion(&mut options);
    let refused = match options.open(path) {
        Ok(file) => return Ok((file, true)),
        Err(error) if error.kind() == ErrorKind::PermissionDenied => error,
        Err(error) => return Err(error),
    };
    if os::make_writable(path).is_ok() {
        if let Ok(file) = options.open(path) {
            return Ok((file, true));
        }
    }
    let mut options = OpenOptions::new();
    options.read(true);
    os::forbid_deletion(&mut options);
    options.open(path).map(|file| (file, false)).map_err(|_| refused)
}

#[cfg(windows)]
mod os {
    //! A lock of Windows also keeps other processes from reading what it covers. So it covers one byte far
    //! behind the text, and the text stays readable.

    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use std::path::Path;

    use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION};
    use windows_sys::Win32::Storage::FileSystem::{
        LockFileEx, UnlockFileEx, FILE_SHARE_READ, FILE_SHARE_WRITE, LOCKFILE_EXCLUSIVE_LOCK,
        LOCKFILE_FAIL_IMMEDIATELY,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;

    fn place() -> OVERLAPPED {
        let mut place = OVERLAPPED::default();
        place.Anonymous.Anonymous.OffsetHigh = 0x4000_0000;
        place
    }

    fn lock(file: &File, flags: u32) -> io::Result<()> {
        let mut place = place();
        // SAFETY: the handle is open as long as `file`. It is a synchronous one, so `place` is not used after
        // the call.
        let ok = unsafe {
            LockFileEx(file.as_raw_handle(), flags | LOCKFILE_FAIL_IMMEDIATELY, 0, 1, 0, &mut place)
        };
        if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    pub fn try_exclusive(file: &File) -> io::Result<()> {
        lock(file, LOCKFILE_EXCLUSIVE_LOCK)
    }

    pub fn try_shared(file: &File) -> io::Result<()> {
        lock(file, 0)
    }

    /// The shared lock comes before the exclusive one goes, which is the one that the system removes first.
    /// So the place is never free.
    pub fn share(file: &File) -> io::Result<()> {
        try_shared(file)?;
        unlock(file);
        Ok(())
    }

    pub fn unlock(file: &File) {
        let mut place = place();
        // SAFETY: as in `lock`.
        unsafe { UnlockFileEx(file.as_raw_handle(), 0, 1, 0, &mut place) };
    }

    pub fn is_held(error: &io::Error) -> bool {
        error.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32)
    }

    pub fn is_open_elsewhere(error: &io::Error) -> bool {
        error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32)
    }

    /// Nobody can delete the file while it is open.
    pub fn forbid_deletion(options: &mut OpenOptions) {
        options.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
    }

    pub fn make_writable(path: &Path) -> io::Result<()> {
        let mut permissions = std::fs::metadata(path)?.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        std::fs::set_permissions(path, permissions)
    }
}

#[cfg(unix)]
mod os {
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use fs2::FileExt;

    pub fn try_exclusive(file: &File) -> io::Result<()> {
        FileExt::try_lock_exclusive(file)
    }

    pub fn try_shared(file: &File) -> io::Result<()> {
        FileExt::try_lock_shared(file)
    }

    pub fn share(file: &File) -> io::Result<()> {
        try_shared(file)
    }

    pub fn unlock(file: &File) {
        let _ = FileExt::unlock(file);
    }

    pub fn is_held(error: &io::Error) -> bool {
        error.raw_os_error() == fs2::lock_contended_error().raw_os_error()
    }

    pub fn is_open_elsewhere(_: &io::Error) -> bool {
        false
    }

    /// Unix always allows it. The lock stays with the deleted file, and the next engine makes a new one.
    pub fn forbid_deletion(_: &mut OpenOptions) {}

    pub fn make_writable(path: &Path) -> io::Result<()> {
        let mut permissions = std::fs::metadata(path)?.permissions();
        permissions.set_mode(permissions.mode() | 0o600);
        std::fs::set_permissions(path, permissions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "abc123456789";

    fn take(dir: &Path) -> Result<SessionLock, NotLocked> {
        SessionLock::try_take(dir, ID, Utc::now(), None)
    }

    fn holder(result: Result<SessionLock, NotLocked>) -> Holder {
        match result {
            Err(NotLocked::InUse(holder)) => holder,
            other => panic!("not refused: {other:?}"),
        }
    }

    #[test]
    fn one_holder_for_each_session_of_a_folder() {
        let (dir, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let since = Utc::now();
        let first = SessionLock::try_take(dir.path(), ID, since, None).unwrap();
        let named = Holder { process_id: Some(std::process::id()), since: Some(since) };
        assert_eq!(holder(take(dir.path())), named);
        assert_eq!(holder(take(&dir.path().join("."))), named, "the same file by another path");
        SessionLock::try_take(dir.path(), "another", since, None).unwrap();
        take(other.path()).unwrap();
        drop(first);
        take(dir.path()).unwrap();
    }

    #[test]
    fn a_file_without_a_holder_never_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let path = SessionLock::path(dir.path(), ID);
        let old = format!(r#"{{"processId":{},"since":"2026-01-01T00:00:00Z"}}"#, std::process::id());
        for (text, is_read_only) in [("", false), ("{bro\0ken", false), (old.as_str(), false), (old.as_str(), true), ("", true)] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            let mut permissions = std::fs::metadata(&path).unwrap().permissions();
            permissions.set_readonly(is_read_only);
            std::fs::set_permissions(&path, permissions).unwrap();
            let since = Utc::now();
            let lock = SessionLock::try_take(dir.path(), ID, since, None).unwrap();
            assert_eq!(holder(take(dir.path())).since, Some(since), "{text} {is_read_only}");
            drop(lock);
            std::fs::remove_file(&path).unwrap();
        }
    }

    #[test]
    fn an_unreadable_note_changes_only_the_text() {
        let dir = tempfile::tempdir().unwrap();
        let _lock = take(dir.path()).unwrap();
        std::fs::write(SessionLock::path(dir.path(), ID), "broken").unwrap();
        let unknown = holder(take(dir.path()));
        assert_eq!(unknown, Holder::default());
        assert_eq!(
            unknown.refusal(ID),
            "This session is already open in another window. To work on a separate copy, run coda --fork abc123456789."
        );
    }

    #[test]
    fn the_refusal_names_the_process_and_the_time() {
        let now = Local::now();
        let today = Holder { process_id: Some(4711), since: Some(now.with_timezone(&Utc)) };
        assert_eq!(
            today.refusal("my session"),
            format!(
                "This session is already open in another window (process 4711, since {}). To work on a separate \
                 copy, run coda --fork \"my session\".",
                now.format("%H:%M")
            )
        );
        let before = now - chrono::Duration::days(2);
        let text = Holder { process_id: None, since: Some(before.with_timezone(&Utc)) }.refusal(ID);
        assert!(text.contains(&format!("window (since {}).", before.format("%Y-%m-%d %H:%M"))), "{text}");
    }

    #[test]
    fn only_the_successor_gets_an_offered_lock_and_then_it_is_the_holder() {
        let dir = tempfile::tempdir().unwrap();
        let with = |key: &str| SessionLock::try_take(dir.path(), ID, Utc::now(), Some(key));
        let mut first = take(dir.path()).unwrap();
        holder(with("guessed"));
        let key = first.offer().unwrap();
        holder(take(dir.path()));
        holder(with("guessed"));
        let since = Utc::now() + chrono::Duration::hours(1);
        let mut second = SessionLock::try_take(dir.path(), ID, since, Some(&key)).unwrap();
        holder(with(&key));
        drop(first);
        assert_eq!(holder(take(dir.path())).since, Some(since), "the text names the new holder");

        // It can be replaced too, and an offer that nobody took is void.
        let key = second.offer().unwrap();
        second.withdraw_offer();
        holder(with(&key));
        let key = second.offer().unwrap();
        let third = with(&key).unwrap();
        drop(second);
        holder(take(dir.path()));
        drop(third);
        take(dir.path()).unwrap();
    }

    #[test]
    fn a_key_of_a_holder_that_is_gone_is_no_obstacle() {
        let dir = tempfile::tempdir().unwrap();
        let key = take(dir.path()).unwrap().offer().unwrap();
        SessionLock::try_take(dir.path(), ID, Utc::now(), Some(&key)).unwrap();
    }

    #[test]
    fn where_nothing_can_be_locked_it_says_so() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(SessionLock::path(dir.path(), ID)).unwrap();
        assert!(matches!(take(dir.path()), Err(NotLocked::Unavailable(_))));
    }

    #[tokio::test]
    async fn it_waits_for_a_holder_that_is_closing_and_not_for_ever() {
        let dir = tempfile::tempdir().unwrap();
        let first = take(dir.path()).unwrap();
        let wait = Duration::from_millis(300);
        holder(SessionLock::take(dir.path(), ID, Utc::now(), None, wait).await);
        let closes = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop(first);
        };
        let (taken, ()) = tokio::join!(SessionLock::take(dir.path(), ID, Utc::now(), None, LOCK_WAIT), closes);
        taken.unwrap();
    }

    #[test]
    fn a_deletion_by_hand_is_harmless() {
        let dir = tempfile::tempdir().unwrap();
        let path = SessionLock::path(dir.path(), ID);
        let lock = take(dir.path()).unwrap();
        #[cfg(windows)]
        {
            std::fs::remove_file(&path).unwrap_err();
            holder(take(dir.path()));
        }
        drop(lock);
        std::fs::remove_file(&path).unwrap();
        take(dir.path()).unwrap();
    }
}