//! Which sessions connect to push-messenger again when they are resumed.
//!
//! The list is in the user's own folder only, `remote-sessions.json`. A session file or a project folder
//! can come from somebody else, so they have no say: an entry counts for the session, the server and the
//! folder in which the user connected it.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use coda_boot::settings_store::{read_document, update_within, SettingsError};
use serde_json::{json, Map, Value};

use crate::config::{Paths, Settings};
use crate::remote::RemoteSettings;

const FILE: &str = "remote-sessions.json";
/// The sessions that connected last stay.
const MOST: usize = 200;
/// The entry of a session that is gone goes this long after its last connection. Until then a drive that
/// is away loses nothing, and a session that was not saved yet keeps its entry.
const KEPT_SECONDS: i64 = 30 * 24 * 60 * 60;
/// How long another Coda may hold the list.
const LOCK_WAIT: Duration = Duration::from_secs(2);

/// One change of the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// The session is a chat on this server.
    Keep { server: String, session: String },
    /// A session that was a chat is one again. Only when nobody took it out meanwhile.
    Renew { server: String, session: String },
    /// The user ended it, or its chat was deleted.
    Drop { session: String },
    /// This computer was disconnected from the server. `session`: one that goes too, whatever server it is on.
    DropServer { server: String, session: Option<String> },
}

pub fn file(paths: &Paths) -> PathBuf {
    paths.user_root.join(FILE)
}

/// The same text for each way to write the folder.
fn folder(paths: &Paths) -> String {
    let folder = std::fs::canonicalize(&paths.project_root).unwrap_or_else(|_| paths.project_root.clone());
    folder.to_string_lossy().into_owned()
}

/// Whether the user's session was connected to this server. A list that cannot be read has nobody.
pub fn holds(paths: &Paths, server: &str, session: &str) -> bool {
    let list = read_document(&file(paths)).ok().flatten().unwrap_or_default();
    let entry = list.get(server).and_then(|sessions| sessions.get(session));
    entry.and_then(|entry| entry["folder"].as_str()) == Some(folder(paths).as_str())
}

/// Makes the change, and leaves what another Coda wrote meanwhile. `false`: a [`Change::Renew`] found nothing,
/// because the session was ended or the server was changed.
pub fn change(paths: &Paths, change: &Change) -> Result<bool, SettingsError> {
    if let Change::Renew { server, .. } = change {
        let settings = Settings::load(paths).ok().map(|settings| RemoteSettings::of(&settings));
        if settings.and_then(|settings| settings.server).as_ref() != Some(server) {
            return Ok(false);
        }
    }
    edit(paths, |list| match change {
        Change::Keep { server, session } => {
            let sessions = list.entry(server).or_insert_with(|| json!({}));
            if !sessions.is_object() {
                *sessions = json!({});
            }
            sessions[session] = json!({ "folder": folder(paths), "at": chrono::Utc::now().timestamp() });
            drop_the_oldest(list);
            true
        }
        Change::Renew { server, session } => {
            let entry = list.get_mut(server).and_then(|sessions| sessions.get_mut(session));
            let entry = entry.filter(|entry| entry["folder"].as_str() == Some(folder(paths).as_str()));
            entry.map(|entry| entry["at"] = json!(chrono::Utc::now().timestamp())).is_some()
        }
        Change::Drop { session } => {
            drop_session(list, session);
            true
        }
        Change::DropServer { server, session } => {
            list.remove(server);
            if let Some(session) = session {
                drop_session(list, session);
            }
            true
        }
    })
}

fn drop_session(list: &mut Map<String, Value>, session: &str) {
    for sessions in list.values_mut().filter_map(Value::as_object_mut) {
        sessions.remove(session);
    }
}

fn edit<T>(paths: &Paths, change: impl FnOnce(&mut Map<String, Value>) -> T) -> Result<T, SettingsError> {
    update_within(&file(paths), LOCK_WAIT, change)
}

/// When the session connected last, in seconds.
fn time(entry: &Value) -> i64 {
    entry["at"].as_i64().unwrap_or(0)
}

fn drop_the_oldest(list: &mut Map<String, Value>) {
    let of_server = |(server, sessions): (&String, &Value)| {
        let times = sessions.as_object().into_iter().flatten();
        times.map(|(session, entry)| (time(entry), server.clone(), session.clone())).collect::<Vec<_>>()
    };
    let mut entries: Vec<_> = list.iter().flat_map(of_server).collect();
    entries.sort();
    for (_, server, session) in &entries[..entries.len().saturating_sub(MOST)] {
        list[server].as_object_mut().map(|sessions| sessions.remove(session));
    }
}

/// Takes out the sessions of this folder that are not in `listed` any more, and those whose folder is gone.
pub fn clean(paths: &Paths, listed: &HashSet<String>) -> Result<(), SettingsError> {
    let (here, oldest) = (folder(paths), chrono::Utc::now().timestamp() - KEPT_SECONDS);
    let is_gone = |session: &String, entry: &Value| {
        let folder = entry["folder"].as_str().unwrap_or_default();
        time(entry) < oldest
            && if folder == here { !listed.contains(session) } else { !Path::new(folder).is_dir() }
    };
    edit(paths, |list| {
        for sessions in list.values_mut().filter_map(Value::as_object_mut) {
            sessions.retain(|session, entry| !is_gone(session, entry));
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SERVER: &str = "https://chat.example.com";

    fn profile() -> (tempfile::TempDir, Paths) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().join("shop")).with_user_root(dir.path().join("user"));
        std::fs::create_dir_all(&paths.project_root).unwrap();
        (dir, paths)
    }

    fn keep(paths: &Paths, session: &str) {
        change(paths, &Change::Keep { server: SERVER.into(), session: session.into() }).unwrap();
    }

    fn read(paths: &Paths) -> Value {
        serde_json::from_str(&std::fs::read_to_string(file(paths)).unwrap()).unwrap()
    }

    /// All entries are `days` old.
    fn age(paths: &Paths, days: i64) {
        let mut list = read(paths);
        for entry in list[SERVER].as_object_mut().unwrap().values_mut() {
            entry["at"] = json!(chrono::Utc::now().timestamp() - days * 24 * 60 * 60);
        }
        std::fs::write(file(paths), list.to_string()).unwrap();
    }

    #[test]
    fn an_entry_counts_for_its_session_server_and_folder_only() {
        let (dir, paths) = profile();
        assert!(!holds(&paths, SERVER, "s1"));
        keep(&paths, "s1");
        assert!(holds(&paths, SERVER, "s1"));
        assert!(!holds(&paths, SERVER, "s2"));
        assert!(!holds(&paths, "https://other.example.com", "s1"));
        // A folder of somebody else with a session file of the same name.
        let other = Paths::new(dir.path().join("theirs")).with_user_root(&paths.user_root);
        std::fs::create_dir_all(&other.project_root).unwrap();
        assert!(!holds(&other, SERVER, "s1"));
        let same = Paths::new(paths.project_root.join("..").join("shop")).with_user_root(&paths.user_root);
        assert!(holds(&same, SERVER, "s1"));
    }

    #[test]
    fn a_session_and_a_server_are_taken_out() {
        let (_dir, paths) = profile();
        let drop = |session: &str| change(&paths, &Change::Drop { session: session.into() }).unwrap();
        drop("s1");
        assert!(!file(&paths).exists(), "nothing to write");
        for session in ["s1", "s2", "s3"] {
            keep(&paths, session);
        }
        drop("s1");
        assert!(!holds(&paths, SERVER, "s1") && holds(&paths, SERVER, "s2"));
        change(&paths, &Change::DropServer { server: "https://other.example.com".into(), session: None }).unwrap();
        assert!(holds(&paths, SERVER, "s2"));
        change(&paths, &Change::DropServer { server: SERVER.into(), session: None }).unwrap();
        assert!(!holds(&paths, SERVER, "s2") && !holds(&paths, SERVER, "s3"));
    }

    #[test]
    fn a_server_and_a_session_elsewhere_go_together_or_not_at_all() {
        use fs2::FileExt;
        let (_dir, paths) = profile();
        let other = "https://other.example.com";
        for session in ["s1", "s2"] {
            keep(&paths, session);
            change(&paths, &Change::Keep { server: other.into(), session: session.into() }).unwrap();
        }
        let both = Change::DropServer { server: other.into(), session: Some("s1".into()) };
        let lock = std::fs::File::create(paths.user_root.join(".remote-sessions.json.lock")).unwrap();
        lock.lock_exclusive().unwrap();
        assert!(change(&paths, &both).is_err());
        assert!(holds(&paths, SERVER, "s1") && holds(&paths, other, "s1") && holds(&paths, other, "s2"));
        drop(lock);
        change(&paths, &both).unwrap();
        assert!(!holds(&paths, SERVER, "s1") && holds(&paths, SERVER, "s2"));
        assert!(!holds(&paths, other, "s1") && !holds(&paths, other, "s2"));
    }

    #[test]
    fn a_session_is_renewed_only_when_nobody_ended_it() {
        let (dir, paths) = profile();
        std::fs::create_dir_all(&paths.user_root).unwrap();
        let has_server = |server: &str| {
            std::fs::write(paths.settings(), json!({ "remote": { "server": server } }).to_string()).unwrap();
        };
        let renew = |paths: &Paths| change(paths, &Change::Renew { server: SERVER.into(), session: "s1".into() }).unwrap();
        has_server(SERVER);
        assert!(!renew(&paths) && !file(&paths).exists());
        keep(&paths, "s1");
        age(&paths, 3);
        assert!(renew(&paths));
        assert!(read(&paths)[SERVER]["s1"]["at"].as_i64().unwrap() > chrono::Utc::now().timestamp() - 60);
        let other = Paths::new(dir.path().join("theirs")).with_user_root(&paths.user_root);
        std::fs::create_dir_all(&other.project_root).unwrap();
        assert!(!renew(&other));
        has_server("https://other.example.com");
        assert!(!renew(&paths));
        has_server(SERVER);
        change(&paths, &Change::Drop { session: "s1".into() }).unwrap();
        assert!(!renew(&paths) && !holds(&paths, SERVER, "s1"));
    }

    #[test]
    fn the_oldest_entries_go_when_there_are_too_many() {
        let (_dir, paths) = profile();
        let now = chrono::Utc::now().timestamp();
        let entries = (0..MOST).map(|at| (format!("old-{at}"), json!({ "folder": "x", "at": now - 1000 + at as i64 })));
        let list = json!({ SERVER: entries.collect::<Map<_, _>>() });
        std::fs::create_dir_all(&paths.user_root).unwrap();
        std::fs::write(file(&paths), list.to_string()).unwrap();
        keep(&paths, "new");
        let list = read(&paths);
        let kept = list[SERVER].as_object().unwrap();
        assert_eq!(kept.len(), MOST);
        assert!(kept.contains_key("new") && !kept.contains_key("old-0") && kept.contains_key("old-1"));
    }

    #[test]
    fn a_session_that_is_gone_goes_after_a_while() {
        let (_dir, paths) = profile();
        for session in ["there", "gone"] {
            keep(&paths, session);
        }
        let listed = HashSet::from(["there".to_owned()]);
        clean(&paths, &listed).unwrap();
        assert!(holds(&paths, SERVER, "gone"), "it may not be saved yet");
        age(&paths, 31);
        clean(&paths, &listed).unwrap();
        assert!(holds(&paths, SERVER, "there") && !holds(&paths, SERVER, "gone"));
        // Seen from another folder, only a folder that is not there any more counts.
        let (_other_dir, other) = profile();
        let other = other.with_user_root(&paths.user_root);
        clean(&other, &HashSet::new()).unwrap();
        assert!(holds(&paths, SERVER, "there"));
        std::fs::remove_dir_all(&paths.project_root).unwrap();
        clean(&other, &HashSet::new()).unwrap();
        assert_eq!(read(&paths)[SERVER], json!({}));
    }

    #[test]
    fn two_programs_at_once_lose_nothing() {
        let (_dir, paths) = profile();
        std::thread::scope(|scope| {
            for program in 0..4 {
                let paths = &paths;
                scope.spawn(move || {
                    for at in 0..10 {
                        keep(paths, &format!("s{program}-{at}"));
                    }
                });
            }
        });
        for program in 0..4 {
            for at in 0..10 {
                assert!(holds(&paths, SERVER, &format!("s{program}-{at}")), "{program} {at}");
            }
        }
    }

    #[test]
    fn a_list_that_cannot_be_read_connects_nobody_and_stays() {
        let (_dir, paths) = profile();
        std::fs::create_dir_all(&paths.user_root).unwrap();
        for broken in ["not json", "[]", r#"{"https://chat.example.com": true}"#, r#"{"https://chat.example.com": {"s1": "yes"}}"#] {
            std::fs::write(file(&paths), broken).unwrap();
            assert!(!holds(&paths, SERVER, "s1"), "{broken}");
            let _ = clean(&paths, &HashSet::new());
        }
        std::fs::write(file(&paths), "not json").unwrap();
        assert!(change(&paths, &Change::Keep { server: SERVER.into(), session: "s1".into() }).is_err());
        assert_eq!(std::fs::read_to_string(file(&paths)).unwrap(), "not json");
    }
}
