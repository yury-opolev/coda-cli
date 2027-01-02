//! At most one engine has a session active: it holds the operating system's lock on
//! `<working_dir>/.coda/sessions/<id>.coda-lock`. The system lets go of it when the process ends, however it ends.
//!
//! The file stays. Without a holder it means nothing, whatever is in it: only the lock counts. Its text names
//! the holder for the person.
//!
//! A project can bring anything under this name. Coda writes only in a regular file that has no other name, and
//! looks at the open file for that. Anything else is replaced, and what it points to is left alone. The folders
//! above may be links: a person can have moved the sessions, and then the lock is where they are. No other program
//! uses names like this one, so nothing of somebody else is overwritten there.
//!
//! An engine that is being replaced shares its lock with its successor ([`SessionLock::offer`]), so there is
//! no moment in which a third one can take the session.

use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Local, Utc};
use serde::{Deserialize, Serialize};

use super::ids;

/// An engine that is closing, or was killed a moment ago, needs a moment until the lock is free.
pub const LOCK_WAIT: Duration = Duration::from_secs(3);
const LOCK_LOOK: Duration = Duration::from_millis(50);
const REPLACE_TRIES: usize = 10;
/// Who cannot wait as long as [`LOCK_WAIT`] still gives a passing error this time.
const TRY_WAIT: Duration = Duration::from_secs(1);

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
        // A project can bring a session with any name, and the person copies the command.
        let is_plain = session_id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
        let copy = if is_plain && !session_id.starts_with('-') {
            format!(" To work on a separate copy, run coda --fork {session_id}.")
        } else {
            String::new()
        };
        format!("This session is already open in another window{known}.{copy}")
    }

    /// Without what is surely not true: the person may end the process that the text names.
    pub fn checked(self) -> Self {
        let is_coda = self.process_id.and_then(os::program_of).is_some_and(|program| {
            let own = std::env::current_exe().ok();
            program.to_ascii_lowercase().starts_with("coda")
                || own.as_deref().and_then(Path::file_name).is_some_and(|own| *own == *program)
        });
        if is_coda { self } else { Self::default() }
    }
}

/// Why there is no lock.
#[derive(Debug)]
pub enum NotLocked {
    /// Another engine has the session.
    InUse(Holder),
    /// It cannot be found out, so another engine can have it.
    Unclear { path: PathBuf, error: std::io::Error },
    /// There are no locks here: the system says so, or no file in this folder can be locked.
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
    folder: PathBuf,
    since: DateTime<Utc>,
}

/// The successor cannot have the lock.
#[derive(Debug)]
pub struct OfferFailed {
    pub error: std::io::Error,
    /// This engine does not have it any more either.
    pub is_lost: bool,
}

impl SessionLock {
    pub fn path(working_dir: &Path, session_id: &str) -> PathBuf {
        working_dir.join(".coda").join("sessions").join(format!("{session_id}.coda-lock"))
    }

    /// Takes the lock, or says why not, at once when another one has it. `successor`: the key that the holder gave
    /// to the engine that replaces it.
    pub fn try_take(
        working_dir: &Path,
        session_id: &str,
        since: DateTime<Utc>,
        successor: Option<&str>,
    ) -> Result<Self, NotLocked> {
        if !ids::is_valid(session_id) {
            return Err(NotLocked::Unavailable(ErrorKind::InvalidInput.into()));
        }
        let end = std::time::Instant::now() + TRY_WAIT;
        loop {
            match Self::attempt(working_dir, session_id, since, successor) {
                Err(NotLocked::Unclear { .. }) if std::time::Instant::now() < end => std::thread::sleep(LOCK_LOOK),
                result => return result.map_err(NotLocked::settled),
            }
        }
    }

    /// Each error is unclear at first. On Windows a file that another Coda replaces at this moment gives
    /// "Access is denied", and to take that for "no locks here" would open the session twice.
    fn attempt(
        working_dir: &Path,
        session_id: &str,
        since: DateTime<Utc>,
        successor: Option<&str>,
    ) -> Result<Self, NotLocked> {
        let path = Self::path(working_dir, session_id);
        let unclear = |error| NotLocked::of(&path, error);
        let folder = path.parent().unwrap_or(working_dir);
        std::fs::create_dir_all(folder).map_err(unclear)?;
        let gate = os::gate(folder);
        for _ in 0..REPLACE_TRIES {
            let Some(mut file) = open(&path).map_err(unclear)? else {
                replace(&path, gate.is_some())?;
                continue;
            };
            match os::try_exclusive(&file) {
                Ok(()) => {
                    if !is_own(&file).map_err(unclear)? {
                        drop(file);
                        replace(&path, gate.is_some())?;
                        continue;
                    }
                    // Deleted by hand since it was opened.
                    if !os::is_at(&file, &path) {
                        continue;
                    }
                    os::keep_private(&file);
                    let mut lock = Self { file, folder: folder.to_owned(), since };
                    lock.write_note();
                    return Ok(lock);
                }
                Err(error) if os::is_held(&error) => {
                    let note = Note::read(&mut file).unwrap_or_default();
                    let in_use = NotLocked::InUse(Holder { process_id: note.process_id, since: note.since });
                    let Some(key) = successor else { return Err(in_use) };
                    return Self::succeed(file, folder, since, key).ok_or(in_use);
                }
                Err(error) => return Err(unclear(error)),
            }
        }
        Err(unclear(std::io::Error::other("the lock file does not stay")))
    }

    /// Takes the lock beside the holder that gave the key. Looking at the key and making it void is one step:
    /// nobody else gets in with it.
    fn succeed(mut file: File, folder: &Path, since: DateTime<Utc>, key: &str) -> Option<Self> {
        let turn = os::take_turn(&file)?;
        // Only an offered lock can be shared.
        os::try_shared(&file).ok()?;
        let is_offered = Note::read(&mut file).and_then(|note| note.successor).as_deref() == Some(key);
        if !is_offered || (Note { successor: None, ..Note::of(since) }).write(&mut file).is_err() {
            os::unlock(&file);
            return None;
        }
        drop(turn);
        Some(Self { file, folder: folder.to_owned(), since })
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
            match Self::attempt(working_dir, session_id, since, successor) {
                Err(NotLocked::InUse(_) | NotLocked::Unclear { .. }) if tokio::time::Instant::now() < end => {
                    tokio::time::sleep(LOCK_LOOK).await;
                }
                Err(NotLocked::InUse(holder)) => return Err(NotLocked::InUse(holder.checked())),
                result => return result.map_err(NotLocked::settled),
            }
        }
    }

    /// From now on the engine that has this key can take the lock too. Everybody else is still refused.
    pub fn offer(&mut self) -> Result<String, OfferFailed> {
        let key = uuid::Uuid::new_v4().simple().to_string();
        let note = Note { successor: Some(key.clone()), ..Note::of(self.since) };
        let _gate = os::gate(&self.folder);
        let shared = note.write(&mut self.file).map_err(|error| OfferFailed { error, is_lost: false });
        match shared.and_then(|()| os::share(&self.file)) {
            Ok(()) => Ok(key),
            Err(failed) => {
                if !failed.is_lost {
                    self.write_note();
                }
                Err(failed)
            }
        }
    }

    /// The successor did not come: its key is worth nothing any more.
    pub fn withdraw_offer(&mut self) {
        self.write_note();
    }

    /// A note that is not true is worse than none.
    fn write_note(&mut self) {
        if let Err(error) = Note::of(self.since).write(&mut self.file) {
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
    fn of(path: &Path, error: std::io::Error) -> Self {
        if os::has_no_locks(&error) { Self::Unavailable(error) } else { Self::Unclear { path: path.to_owned(), error } }
    }

    /// What holds when it does not pass: where a new file cannot be locked either, there are no locks.
    fn settled(self) -> Self {
        match self {
            Self::Unclear { path, error } if !can_lock_beside(&path) => Self::Unavailable(error),
            settled => settled,
        }
    }

    /// What the person reads when the session cannot be opened.
    pub fn refusal(&self, session_id: &str) -> String {
        match self {
            Self::InUse(holder) => holder.refusal(session_id),
            Self::Unclear { path, error } => format!(
                "Coda cannot find out whether this session is open in another window, because {} cannot be locked: \
                 {error}. Close the program that uses this file. If no window has the session, delete the file.",
                path.display()
            ),
            Self::Unavailable(error) => format!("This session cannot be locked: {error}."),
        }
    }
}

impl Note {
    fn of(since: DateTime<Utc>) -> Self {
        Self { process_id: Some(std::process::id()), since: Some(since), successor: None }
    }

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

fn can_lock_beside(path: &Path) -> bool {
    let path = path.with_file_name(format!(".{}.probe", uuid::Uuid::new_v4().simple()));
    let Ok(file) = os::open(&path, true) else { return false };
    let is_locked = os::try_exclusive(&file).is_ok();
    drop(file);
    let _ = std::fs::remove_file(&path);
    is_locked
}

/// The file of the lock. `None`: something else is there. A pipe or a device is not even opened.
fn open(path: &Path) -> std::io::Result<Option<File>> {
    match std::fs::symlink_metadata(path) {
        Ok(entry) if !entry.is_file() => return Ok(None),
        Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    match os::open(path, true) {
        Err(error) if error.kind() == ErrorKind::PermissionDenied => os::open(path, false).map_err(|_| error).map(Some),
        Err(error) if os::is_link(&error) => Ok(None),
        file => file.map(Some),
    }
}

/// Opens another file of Coda beside a session to write in it, by the same rules: see the top of this module. One
/// that is read-only is an error, because what it holds is worth something.
pub(super) fn open_own(path: &Path) -> std::io::Result<File> {
    let gate = os::gate(path.parent().unwrap_or(Path::new(".")));
    for _ in 0..REPLACE_TRIES {
        if let Some(file) = open(path)? {
            let about = file.metadata()?;
            if about.is_file() && os::names(&file)? == 1 {
                return if about.permissions().readonly() { Err(ErrorKind::PermissionDenied.into()) } else { Ok(file) };
            }
        }
        replace(path, gate.is_some()).map_err(|error| match error {
            NotLocked::InUse(_) => std::io::Error::other("the file is in use"),
            NotLocked::Unclear { error, .. } | NotLocked::Unavailable(error) => error,
        })?;
    }
    Err(std::io::Error::other("the file does not stay"))
}

/// Removes a link, and nothing of what it points to.
pub(super) fn remove_link(path: &Path) -> std::io::Result<()> {
    let entry = std::fs::symlink_metadata(path)?;
    if entry.is_symlink() { os::remove(path, &entry) } else { Ok(()) }
}

/// Whether Coda may write in it: it can be written, it is a regular file, and it has no second name, under which
/// it would be a file of the person.
fn is_own(file: &File) -> std::io::Result<bool> {
    let about = file.metadata()?;
    Ok(about.is_file() && !about.permissions().readonly() && os::names(file)? == 1)
}

/// Makes the place free for a file of Coda. Only the entry itself goes, and never what it points to. What is
/// more than a name is kept beside it.
fn replace(path: &Path, is_alone: bool) -> Result<(), NotLocked> {
    // Another Coda could have replaced it already, and that file must not go.
    let unclear = |error| NotLocked::of(path, error);
    if !is_alone {
        return Err(unclear(std::io::Error::other("another program keeps the folder")));
    }
    let entry = match std::fs::symlink_metadata(path) {
        Ok(entry) => entry,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(unclear(error)),
    };
    if entry.is_file() {
        // It can be held all the same, for example when a backup gave it a second name.
        let mut file = os::open(path, false).map_err(unclear)?;
        match os::try_exclusive(&file) {
            Ok(()) => {}
            Err(error) if os::is_held(&error) => {
                let note = Note::read(&mut file).unwrap_or_default();
                return Err(NotLocked::InUse(Holder { process_id: note.process_id, since: note.since }));
            }
            Err(error) => return Err(unclear(error)),
        }
        if os::open(path, true).is_ok_and(|file| is_own(&file).unwrap_or(false)) {
            return Ok(());
        }
    }
    let removed = os::remove(path, &entry).or_else(|_| {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        std::fs::rename(path, path.with_file_name(format!("{name}.{}.old", uuid::Uuid::new_v4().simple())))
    });
    match removed {
        Err(error) if std::fs::symlink_metadata(path).is_ok_and(|now| now.file_type() == entry.file_type()) => {
            Err(unclear(error))
        }
        // Another Coda was faster.
        _ => Ok(()),
    }
}

#[cfg(windows)]
mod os {
    //! A lock of Windows also keeps other processes from reading what it covers. So it covers one byte far
    //! behind the text, and the text stays readable. A file that is open here cannot be deleted or renamed, by
    //! nobody, so replacing an entry needs no gate.

    use std::fs::{File, Metadata, OpenOptions};
    use std::io;
    use std::os::windows::fs::{FileTypeExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;

    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_INVALID_FUNCTION, ERROR_LOCK_VIOLATION, ERROR_NOT_SUPPORTED};
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, LockFileEx, UnlockFileEx, BY_HANDLE_FILE_INFORMATION,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE, LOCKFILE_EXCLUSIVE_LOCK,
        LOCKFILE_FAIL_IMMEDIATELY,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;

    use super::OfferFailed;

    const HOLDER: u32 = 0;
    const TURN: u32 = 1;

    fn place(byte: u32) -> OVERLAPPED {
        let mut place = OVERLAPPED::default();
        place.Anonymous.Anonymous.Offset = byte;
        place.Anonymous.Anonymous.OffsetHigh = 0x4000_0000;
        place
    }

    fn lock(file: &File, byte: u32, flags: u32) -> io::Result<()> {
        let mut place = place(byte);
        // SAFETY: the handle is open as long as `file`. It is a synchronous one, so `place` is not used after
        // the call.
        let ok = unsafe {
            LockFileEx(file.as_raw_handle(), flags | LOCKFILE_FAIL_IMMEDIATELY, 0, 1, 0, &mut place)
        };
        if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    fn unlock_byte(file: &File, byte: u32) {
        let mut place = place(byte);
        // SAFETY: as in `lock`.
        unsafe { UnlockFileEx(file.as_raw_handle(), 0, 1, 0, &mut place) };
    }

    pub fn try_exclusive(file: &File) -> io::Result<()> {
        lock(file, HOLDER, LOCKFILE_EXCLUSIVE_LOCK)
    }

    pub fn try_shared(file: &File) -> io::Result<()> {
        lock(file, HOLDER, 0)
    }

    /// The shared lock comes before the exclusive one goes, which is the one that the system removes first.
    /// So the place is never free.
    pub fn share(file: &File) -> Result<(), OfferFailed> {
        try_shared(file).map_err(|error| OfferFailed { error, is_lost: false })?;
        unlock(file);
        Ok(())
    }

    pub fn unlock(file: &File) {
        unlock_byte(file, HOLDER);
    }

    pub fn gate(_: &Path) -> Option<()> {
        Some(())
    }

    pub struct Turn(File);

    /// One successor after the other.
    pub fn take_turn(file: &File) -> Option<Turn> {
        let turn = file.try_clone().ok()?;
        lock(&turn, TURN, LOCKFILE_EXCLUSIVE_LOCK).ok()?;
        Some(Turn(turn))
    }

    impl Drop for Turn {
        fn drop(&mut self) {
            unlock_byte(&self.0, TURN);
        }
    }

    pub fn is_held(error: &io::Error) -> bool {
        error.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32)
    }

    pub fn has_no_locks(error: &io::Error) -> bool {
        [ERROR_NOT_SUPPORTED, ERROR_INVALID_FUNCTION].iter().any(|code| error.raw_os_error() == Some(*code as i32))
    }

    /// A link is opened itself, and [`super::is_own`] finds out.
    pub fn open(path: &Path, writes: bool) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .write(writes)
            .create(writes)
            .truncate(false)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
    }

    pub fn is_link(_: &io::Error) -> bool {
        false
    }

    pub fn names(file: &File) -> io::Result<u32> {
        let mut about = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the handle is open as long as `file`, and `about` is a valid place for the answer.
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut about) };
        if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(about.nNumberOfLinks) }
    }

    /// It has the rights of its folder.
    pub fn keep_private(_: &File) {}

    /// It cannot be deleted while it is open.
    pub fn is_at(_: &File, _: &Path) -> bool {
        true
    }

    /// A link to a folder, and also a junction, goes as a folder does.
    pub fn remove(path: &Path, entry: &Metadata) -> io::Result<()> {
        if entry.is_dir() || entry.file_type().is_symlink_dir() {
            std::fs::remove_dir(path)
        } else {
            std::fs::remove_file(path)
        }
    }

    /// The file name of the program that runs as this process.
    pub fn program_of(process: u32) -> Option<String> {
        let mut name = [0u16; 1024];
        let mut length = name.len() as u32;
        // SAFETY: the handle is checked and closed here, and `length` is the size of `name`.
        let ok = unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, process);
            if handle.is_null() {
                return None;
            }
            let ok = QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, name.as_mut_ptr(), &mut length);
            CloseHandle(handle);
            ok
        };
        let path = String::from_utf16_lossy(&name[..(ok != 0).then_some(length as usize)?]);
        Some(Path::new(&path).file_name()?.to_string_lossy().into_owned())
    }
}

#[cfg(unix)]
mod os {
    //! Entries can be deleted while they are open, and a lock is not changed from exclusive to shared in one step.
    //! So one Coda after the other does these things: the gate is a lock on the folder, for a moment.

    use std::fs::{File, Metadata, OpenOptions};
    use std::io;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::path::Path;
    use std::time::{Duration, Instant};

    use fs2::FileExt;

    use super::OfferFailed;

    const GATE_WAIT: Duration = Duration::from_secs(1);

    pub fn try_exclusive(file: &File) -> io::Result<()> {
        FileExt::try_lock_exclusive(file)
    }

    pub fn try_shared(file: &File) -> io::Result<()> {
        FileExt::try_lock_shared(file)
    }

    /// A program that does not know the gate can take the lock in between.
    pub fn share(file: &File) -> Result<(), OfferFailed> {
        try_shared(file).map_err(|error| OfferFailed { error, is_lost: try_exclusive(file).is_err() })
    }

    pub fn unlock(file: &File) {
        let _ = FileExt::unlock(file);
    }

    /// `None`: not to be had. The lock itself works without it.
    pub fn gate(folder: &Path) -> Option<File> {
        let gate = File::open(folder).ok()?;
        let end = Instant::now() + GATE_WAIT;
        loop {
            match FileExt::try_lock_exclusive(&gate) {
                Ok(()) => return Some(gate),
                Err(error) if is_held(&error) && Instant::now() < end => std::thread::sleep(Duration::from_millis(2)),
                Err(_) => return None,
            }
        }
    }

    pub struct Turn;

    /// The gate is enough.
    pub fn take_turn(_: &File) -> Option<Turn> {
        Some(Turn)
    }

    pub fn is_held(error: &io::Error) -> bool {
        error.raw_os_error() == fs2::lock_contended_error().raw_os_error()
    }

    pub fn has_no_locks(error: &io::Error) -> bool {
        [libc::ENOLCK, libc::ENOSYS, libc::EOPNOTSUPP].iter().any(|code| error.raw_os_error() == Some(*code))
    }

    pub fn open(path: &Path, writes: bool) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .write(writes)
            .create(writes)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
    }

    pub fn is_link(error: &io::Error) -> bool {
        error.raw_os_error() == Some(libc::ELOOP)
    }

    pub fn names(file: &File) -> io::Result<u64> {
        Ok(file.metadata()?.nlink())
    }

    /// An older file, or one of a project, can be open to others.
    pub fn keep_private(file: &File) {
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
    }

    pub fn is_at(file: &File, path: &Path) -> bool {
        match (file.metadata(), std::fs::symlink_metadata(path)) {
            (Ok(open), Ok(there)) => (open.dev(), open.ino()) == (there.dev(), there.ino()),
            _ => false,
        }
    }

    pub fn remove(path: &Path, entry: &Metadata) -> io::Result<()> {
        if entry.is_dir() { std::fs::remove_dir(path) } else { std::fs::remove_file(path) }
    }

    /// The file name of the program that runs as this process.
    pub fn program_of(process: u32) -> Option<String> {
        let path = match std::fs::read_link(format!("/proc/{process}/exe")) {
            Ok(path) => path,
            Err(_) => {
                let listed = std::process::Command::new("ps").args(["-o", "comm=", "-p", &process.to_string()]).output();
                String::from_utf8_lossy(&listed.ok()?.stdout).trim().to_owned().into()
            }
        };
        Some(path.file_name()?.to_string_lossy().into_owned())
    }
}

#[cfg(test)]
pub(crate) mod tests {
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
            today.refusal("my-session_1.a"),
            format!(
                "This session is already open in another window (process 4711, since {}). To work on a separate \
                 copy, run coda --fork my-session_1.a.",
                now.format("%H:%M")
            )
        );
        // A project can bring a session with any name, and the person copies the command.
        for name in ["$(calc)", "a b", "a;b", "`calc`", "-x", "a\u{202e}b", "%PATH%", "a&b", "a'b"] {
            assert_eq!(Holder::default().refusal(name), "This session is already open in another window.", "{name}");
        }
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
    fn of_many_with_the_same_key_at_once_one_gets_in() {
        for round in 0..60 {
            let dir = tempfile::tempdir().unwrap();
            let mut first = take(dir.path()).unwrap();
            let key = first.offer().unwrap();
            let start = std::sync::Barrier::new(6);
            let taken: Vec<_> = std::thread::scope(|scope| {
                let with_key = || {
                    start.wait();
                    SessionLock::try_take(dir.path(), ID, Utc::now(), Some(&key))
                };
                let all: Vec<_> = (0..6).map(|_| scope.spawn(with_key)).collect();
                all.into_iter().map(|one| one.join().unwrap()).collect()
            });
            assert_eq!(taken.iter().filter(|one| one.is_ok()).count(), 1, "round {round}: {taken:?}");
        }
    }

    /// The system can let go of the lock while it is changed to a shared one, and a program that does not know the
    /// gate can take it in that moment. Here it is let go before.
    #[cfg(unix)]
    #[test]
    fn an_offer_never_loses_the_lock_unnoticed() {
        let dir = tempfile::tempdir().unwrap();
        let mut lock = take(dir.path()).unwrap();
        let other = File::open(SessionLock::path(dir.path(), ID)).unwrap();
        os::unlock(&lock.file);
        os::try_exclusive(&other).unwrap();
        assert!(lock.offer().unwrap_err().is_lost);
        os::unlock(&other);
        lock.offer().unwrap();
        os::try_exclusive(&other).unwrap_err();
    }

    #[test]
    fn a_key_of_a_holder_that_is_gone_is_no_obstacle() {
        let dir = tempfile::tempdir().unwrap();
        let key = take(dir.path()).unwrap().offer().unwrap();
        SessionLock::try_take(dir.path(), ID, Utc::now(), Some(&key)).unwrap();
    }

    /// Nobody can make a file in the folder.
    pub(crate) fn forbid_new_files(folder: &Path) {
        #[cfg(windows)]
        {
            let deny = ["/deny", "*S-1-1-0:(WD,AD)"];
            let done = std::process::Command::new("icacls").arg(folder).args(deny).output().unwrap();
            assert!(done.status.success(), "{done:?}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o555)).unwrap();
        }
    }

    #[tokio::test]
    async fn where_nothing_can_be_locked_it_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let folder = place(dir.path()).parent().unwrap().to_owned();
        forbid_new_files(&folder);
        let taken = SessionLock::take(dir.path(), ID, Utc::now(), None, Duration::from_millis(200)).await;
        assert!(matches!(taken, Err(NotLocked::Unavailable(_))), "{taken:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    /// Another program keeps the file for itself (Windows), or nobody may open it. Somebody can have the session.
    #[tokio::test]
    async fn what_stays_unclear_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        drop(take(dir.path()).unwrap());
        let path = SessionLock::path(dir.path(), ID);
        #[cfg(windows)]
        let _open = {
            use std::os::windows::fs::OpenOptionsExt;
            std::fs::OpenOptions::new().read(true).share_mode(0).open(&path).unwrap()
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0)).unwrap();
        }
        let taken = SessionLock::take(dir.path(), ID, Utc::now(), None, Duration::from_millis(200)).await;
        let refused = taken.unwrap_err();
        assert!(matches!(refused, NotLocked::Unclear { .. }), "{refused:?}");
        let text = refused.refusal(ID);
        assert!(text.starts_with("Coda cannot find out whether this session is open in another window"), "{text}");
        assert!(text.contains(&path.display().to_string()), "{text}");
        assert_eq!(std::fs::read_dir(path.parent().unwrap()).unwrap().count(), 1, "the look leaves nothing behind");
    }

    /// A project can bring these: what is in the place of the lock file is not Coda's.
    fn is_a_real_lock(dir: &Path) {
        let since = Utc::now();
        let lock = SessionLock::try_take(dir, ID, since, None).unwrap();
        assert_eq!(holder(take(dir)), Holder { process_id: Some(std::process::id()), since: Some(since) });
        let file = std::fs::symlink_metadata(SessionLock::path(dir, ID)).unwrap();
        assert!(file.is_file());
        drop(lock);
        take(dir).unwrap();
    }

    fn place(dir: &Path) -> PathBuf {
        let path = SessionLock::path(dir, ID);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        path
    }

    /// Runs `link(target, place)` for a file of the person, one that is read-only, and with `missing` one that is
    /// not there. None of them changes.
    fn targets_stay(missing: bool, link: impl Fn(&Path, &Path)) {
        let states: &[Option<bool>] = if missing { &[Some(false), Some(true), None] } else { &[Some(false), Some(true)] };
        for state in states {
            let (dir, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let target = home.path().join("mine.txt");
            if let Some(is_read_only) = state {
                std::fs::write(&target, "MINE").unwrap();
                let mut permissions = std::fs::metadata(&target).unwrap().permissions();
                permissions.set_readonly(*is_read_only);
                std::fs::set_permissions(&target, permissions).unwrap();
            }
            link(&target, &place(dir.path()));
            is_a_real_lock(dir.path());
            match state {
                Some(is_read_only) => {
                    assert_eq!(std::fs::read_to_string(&target).unwrap(), "MINE");
                    assert_eq!(std::fs::metadata(&target).unwrap().permissions().readonly(), *is_read_only);
                }
                None => assert!(!target.exists(), "nothing is made there"),
            }
        }
    }

    #[test]
    fn a_hard_link_is_replaced_and_the_file_of_the_person_stays() {
        targets_stay(false, |target, place| std::fs::hard_link(target, place).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_replaced_and_the_file_of_the_person_stays() {
        targets_stay(true, |target, place| std::os::unix::fs::symlink(target, place).unwrap());
    }

    /// Needs the right to make links, which a person without the developer mode does not have.
    #[cfg(windows)]
    #[test]
    fn a_link_is_replaced_and_the_file_of_the_person_stays() {
        let probe = tempfile::tempdir().unwrap();
        if std::os::windows::fs::symlink_file("nothing", probe.path().join("link")).is_err() {
            eprintln!("not tested: this user cannot make links");
            return;
        }
        targets_stay(true, |target, place| std::os::windows::fs::symlink_file(target, place).unwrap());
    }

    pub(crate) fn link_folder(target: &Path, place: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, place).unwrap();
        #[cfg(windows)]
        {
            let made = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).args([place, target]).output().unwrap();
            assert!(made.status.success(), "{made:?}");
        }
    }

    #[test]
    fn a_folder_or_a_link_to_one_does_not_switch_the_lock_off() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(place(dir.path())).unwrap();
        is_a_real_lock(dir.path());

        // With something in it, as a project brings it: it is kept under another name.
        let dir = tempfile::tempdir().unwrap();
        let path = place(dir.path());
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("inside.txt"), "MINE").unwrap();
        is_a_real_lock(dir.path());
        let kept: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|entry| std::fs::read_to_string(entry.unwrap().path().join("inside.txt")).ok())
            .collect();
        assert_eq!(kept, ["MINE"]);

        let (dir, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::write(home.path().join("mine.txt"), "MINE").unwrap();
        link_folder(home.path(), &place(dir.path()));
        is_a_real_lock(dir.path());
        let left: Vec<_> = std::fs::read_dir(home.path()).unwrap().map(|entry| entry.unwrap().file_name()).collect();
        assert_eq!(left, ["mine.txt"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_pipe_does_not_switch_the_lock_off_or_block() {
        let dir = tempfile::tempdir().unwrap();
        let made = std::process::Command::new("mkfifo").arg(place(dir.path())).status().unwrap();
        assert!(made.success());
        is_a_real_lock(dir.path());
    }

    /// A person can have moved the sessions on purpose, so the folders are followed. The lock is with the files:
    /// both ways to them lead to the same one. Its name is no name of another program.
    #[test]
    fn a_linked_folder_of_sessions_has_one_lock_and_only_files_of_coda_change() {
        let (dir, moved) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let sessions = moved.path().join(".coda").join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        for name in ["composer.lock", "composer.json"] {
            std::fs::write(sessions.join(name), "MINE").unwrap();
        }
        link_folder(&moved.path().join(".coda"), &dir.path().join(".coda"));
        let lock = SessionLock::try_take(dir.path(), "composer", Utc::now(), None).unwrap();
        holder(SessionLock::try_take(moved.path(), "composer", Utc::now(), None));
        drop(lock);
        assert_eq!(std::fs::read_to_string(sessions.join("composer.lock")).unwrap(), "MINE");
    }

    #[test]
    fn a_second_name_for_a_held_lock_lets_nobody_in() {
        let dir = tempfile::tempdir().unwrap();
        let _lock = take(dir.path()).unwrap();
        // A backup that links instead of copying.
        std::fs::hard_link(SessionLock::path(dir.path(), ID), dir.path().join("backup")).unwrap();
        holder(take(dir.path()));
    }

    /// On Windows each of them can see "Access is denied" for a moment.
    #[test]
    fn of_many_that_replace_a_wrong_entry_at_once_one_gets_the_session() {
        let read_only = |path: &Path| {
            std::fs::write(path, "").unwrap();
            let mut permissions = std::fs::metadata(path).unwrap().permissions();
            permissions.set_readonly(true);
            std::fs::set_permissions(path, permissions).unwrap();
        };
        for round in 0..150 {
            let (dir, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let path = place(dir.path());
            match round % 5 {
                0 => link_folder(home.path(), &path),
                1 => read_only(&path),
                2 => {
                    std::fs::write(home.path().join("mine"), "MINE").unwrap();
                    std::fs::hard_link(home.path().join("mine"), &path).unwrap();
                }
                3 => std::fs::create_dir(&path).unwrap(),
                _ => {}
            }
            let start = std::sync::Barrier::new(6);
            let taken: Vec<_> = std::thread::scope(|scope| {
                let all: Vec<_> = (0..6).map(|_| scope.spawn(|| { start.wait(); take(dir.path()) })).collect();
                all.into_iter().map(|one| one.join().unwrap()).collect()
            });
            let (held, refused): (Vec<_>, Vec<_>) = taken.into_iter().partition(Result::is_ok);
            assert!(!refused.iter().any(|one| matches!(one, Err(NotLocked::Unavailable(_)))), "round {round}: {refused:?}");
            assert!(held.len() <= 1, "round {round}: {held:?}");
            drop(held);
            take(dir.path()).unwrap_or_else(|error| panic!("round {round}: {error:?}"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn only_the_person_can_read_the_file() {
        use std::os::unix::fs::PermissionsExt;
        for before in [None, Some(0o644), Some(0o666)] {
            let dir = tempfile::tempdir().unwrap();
            let path = place(dir.path());
            if let Some(mode) = before {
                std::fs::write(&path, "").unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            }
            let _lock = take(dir.path()).unwrap();
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{before:?}");
        }
    }

    /// The person may end the process that the text names.
    #[tokio::test]
    async fn a_process_that_is_gone_or_is_another_program_is_not_named() {
        let (program, args) = if cfg!(windows) { ("ping", ["-n", "60", "127.0.0.1"]) } else { ("tail", ["-f", "-n", "0"]) };
        let args = if cfg!(windows) { &args[..] } else { &args[..1] };
        let mut other = std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let _lock = take(dir.path()).unwrap();
        let wait = Duration::from_millis(1);
        for (id, is_named) in [(std::process::id(), true), (other.id(), false), (4_000_000_000, false)] {
            let note = format!(r#"{{"processId":{id},"since":"2026-01-01T00:00:00Z"}}"#);
            std::fs::write(SessionLock::path(dir.path(), ID), note).unwrap();
            let found = holder(SessionLock::take(dir.path(), ID, Utc::now(), None, wait).await);
            assert_eq!((found.process_id.is_some(), found.since.is_some()), (is_named, is_named), "{id}");
        }
        other.kill().unwrap();
        other.wait().unwrap();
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