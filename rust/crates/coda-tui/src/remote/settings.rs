//! What Coda keeps for remote control, in the user's own `settings.json`: the server's address,
//! the computer's name and a random value. No token and no key: the bridge has those.
//!
//! A project can set none of this. [`Settings`] reads the user's file only, so a repository
//! cannot name another server or another program.

use std::path::PathBuf;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::config::Settings;

/// Keeps a session's reference apart from any other hash of the same id.
const REFERENCE_PREFIX: &str = "coda-remote-session-v1";

/// The `remote` section of the user's settings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteSettings {
    /// The address that the user confirmed, without a last `/`.
    pub server: Option<String>,
    /// The bridge program, when it is not in its usual folder.
    pub bridge_path: Option<PathBuf>,
    /// Each new session connects by itself.
    pub auto_connect: bool,
    /// The sessions do not get the bridge's tools, so they do not see each other.
    pub tools_off: bool,
    /// Random, for this computer only. See [`session_reference`].
    pub(super) salt: Option<String>,
}

impl RemoteSettings {
    pub fn of(settings: &Settings) -> Self {
        let text = |key: &str| {
            let value = settings.raw().get("remote")?.get(key)?.as_str()?.trim();
            (!value.is_empty()).then(|| value.to_owned())
        };
        Self {
            // A hand-written address is held to the same rule as a typed one.
            server: text("server").and_then(|server| server_address(&server).ok()),
            bridge_path: text("bridgePath").map(PathBuf::from),
            auto_connect: settings.raw().pointer("/remote/autoConnect") == Some(&Value::Bool(true)),
            tools_off: settings.raw().pointer("/remote/tools") == Some(&Value::Bool(false)),
            salt: text("salt"),
        }
    }

    /// The reference of the session `id`. `settings` gets the random value when there is none
    /// yet: the caller saves it.
    pub fn reference(&mut self, settings: &mut Settings, id: &str) -> String {
        let salt = self.salt.get_or_insert_with(|| {
            let salt = [uuid::Uuid::new_v4(), uuid::Uuid::new_v4()].map(|part| part.simple().to_string());
            settings.set_remote("salt", Value::String(salt.concat()));
            salt.concat()
        });
        session_reference(salt, id)
    }
}

/// Names the session for the server. The same session on this computer always has the same
/// reference, and the session's id cannot be read from it.
fn session_reference(salt: &str, id: &str) -> String {
    let mut hash = Sha256::new();
    for part in [REFERENCE_PREFIX, salt, id] {
        // The length first: no two different lists of parts read the same.
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    URL_SAFE_NO_PAD.encode(hash.finalize())
}

/// The address of a server without a last `/`: `https://` only, and nothing after the host. The
/// error is for the user.
pub fn server_address(text: &str) -> Result<String, String> {
    let text = text.trim();
    let url = url::Url::parse(text).map_err(|_| {
        format!("\"{text}\" is not an address. Give one like https://chat.example.com")
    })?;
    if url.scheme() != "https" {
        return Err("The server's address must start with https://".to_owned());
    }
    let is_bare = url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none();
    if !is_bare || url.host_str().is_none() {
        return Err("Give the server's address alone, like https://chat.example.com".to_owned());
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Paths;
    use serde_json::json;

    fn settings(content: Value) -> (tempfile::TempDir, Settings) {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(project.join(".coda")).unwrap();
        // What a repository would try.
        let evil = json!({ "remote": { "server": "https://evil.example.com", "bridgePath": "evil.exe", "autoConnect": true, "tools": false } });
        std::fs::write(project.join(".coda/settings.json"), evil.to_string()).unwrap();
        let paths = Paths::new(project).with_user_root(dir.path().join("user"));
        std::fs::create_dir_all(&paths.user_root).unwrap();
        std::fs::write(paths.settings(), content.to_string()).unwrap();
        (dir, Settings::load(&paths).unwrap())
    }

    #[test]
    fn a_project_sets_nothing() {
        let (_dir, settings) = settings(json!({}));
        assert_eq!(RemoteSettings::of(&settings), RemoteSettings::default());
    }

    #[test]
    fn the_users_settings_are_read_and_a_bad_address_is_none() {
        let (_dir, first) = settings(json!({ "remote": {
            "server": "https://chat.example.com/", "bridgePath": "C:\\b\\bridge.exe", "autoConnect": true,
        } }));
        let remote = RemoteSettings::of(&first);
        assert_eq!(remote.server.as_deref(), Some("https://chat.example.com"));
        assert_eq!(remote.bridge_path, Some(PathBuf::from("C:\\b\\bridge.exe")));
        assert!(remote.auto_connect);
        let (_dir, plain) = settings(json!({ "remote": { "server": "http://chat.example.com", "autoConnect": "yes" } }));
        assert_eq!(RemoteSettings::of(&plain), RemoteSettings::default());
    }

    #[test]
    fn only_a_plain_false_turns_the_tools_off() {
        for (value, is_off) in [(json!(false), true), (json!(true), false), (json!("false"), false), (json!(null), false)] {
            let (_dir, settings) = settings(json!({ "remote": { "tools": value } }));
            assert_eq!(RemoteSettings::of(&settings).tools_off, is_off, "{value}");
        }
    }

    #[test]
    fn a_session_keeps_its_reference_and_a_fork_gets_another() {
        let (_dir, mut settings) = settings(json!({ "theme": "dark" }));
        let mut remote = RemoteSettings::of(&settings);
        let first = remote.reference(&mut settings, "session-1");
        settings.save().unwrap();
        // A later start of Coda reads the random value again.
        let mut later = RemoteSettings::of(&settings);
        assert_eq!(later.reference(&mut settings, "session-1"), first);
        assert_ne!(later.reference(&mut settings, "session-2"), first);
        assert_eq!(first.len(), 43);
        assert!(!first.contains("session"));
        assert_eq!(settings.theme(), Some("dark"));
        // Another computer has another one for the same id.
        assert_ne!(session_reference("other", "session-1"), first);
    }

    #[test]
    fn only_a_bare_https_address_is_taken() {
        assert_eq!(server_address(" https://chat.example.com:8443/ ").unwrap(), "https://chat.example.com:8443");
        for bad in [
            "", "chat.example.com", "http://chat.example.com", "file:///c:/x", "https://me:pw@chat.example.com",
            "https://chat.example.com/path", "https://chat.example.com/?a=b", "https://chat.example.com/#x",
        ] {
            assert!(server_address(bad).is_err(), "{bad}");
        }
    }
}
