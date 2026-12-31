//! Resolves the Coda profile root — the directory that contains `.coda`.
//!
//! Every serve-reachable reader of user state (settings, credentials, the model
//! catalog cache, skills, plugins, hooks) must agree on where that state lives,
//! and must be redirectable so a test — or the differential parity harness —
//! can force the engine into an isolated profile instead of the developer's
//! real `~/.coda`.
//!
//! # Why an explicit override is mandatory on Windows
//!
//! The obvious idea — "just set `USERPROFILE`/`HOME` for the child process" —
//! does **not** work on Windows. The `directories` crate resolves the home via
//! `SHGetKnownFolderPath(FOLDERID_Profile)`, which reads the user token, not the
//! environment; setting `USERPROFILE` leaves it returning the real profile. This
//! was verified empirically (`UserDirs::home_dir()` returned the real
//! `C:\Users\<name>` even with `USERPROFILE` pointed elsewhere). The C# engine
//! has the same property with `SpecialFolder.UserProfile`. So the only reliable
//! redirect is an explicit application-level override, which is what
//! [`coda_home`] provides via `CODA_HOME`.
//!
//! `CODA_HOME` names the profile root (the parent of `.coda`), matching the TUI
//! (`coda-tui`) and the C# `CODA_SETTINGS_DIR` seam, so a single value isolates
//! every reader consistently.

use std::ffi::OsString;
use std::path::PathBuf;

/// The environment variable that overrides the profile root.
pub const CODA_HOME_ENV: &str = "CODA_HOME";

/// There is no folder that can be the profile.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NoHome {
    #[error("{name} must be a full path, and \"{value}\" is none. A part of a path would make a folder of the project your profile.")]
    NotFull { name: &'static str, value: String },
    #[error("Coda found no home folder for your profile. Set CODA_HOME to a full path.")]
    Missing,
}

/// The profile root: `CODA_HOME` when set and non-empty, else the OS home directory. The current
/// directory is never the answer: a project could then bring settings, trust and MCP servers of the user.
///
/// Each program asks [`check_home`] first.
pub fn find_home() -> Result<PathBuf, NoHome> {
    let of_system = || {
        directories::BaseDirs::new()
            .map(|d| d.home_dir().to_path_buf())
            .or_else(|| directories::UserDirs::new().map(|d| d.home_dir().to_path_buf()))
    };
    home_from(std::env::var_os(CODA_HOME_ENV), of_system)
}

fn home_from(explicit: Option<OsString>, of_system: impl Fn() -> Option<PathBuf>) -> Result<PathBuf, NoHome> {
    if let Some(explicit) = full_path(CODA_HOME_ENV, explicit)? {
        return Ok(explicit);
    }
    of_system().filter(|home| home.is_absolute()).ok_or(NoHome::Missing)
}

/// The value of the variable `name`; an empty one counts as none.
fn full_path(name: &'static str, value: Option<OsString>) -> Result<Option<PathBuf>, NoHome> {
    let Some(path) = value.filter(|value| !value.is_empty()).map(PathBuf::from) else { return Ok(None) };
    if path.is_absolute() {
        return Ok(Some(path));
    }
    // On one line, whatever it holds.
    let value = path.to_string_lossy().chars().filter(|c| !c.is_control()).collect();
    Err(NoHome::NotFull { name, value })
}

/// Holds the trust in hooks in place of the profile.
pub const SETTINGS_DIR_ENV: &str = "CODA_SETTINGS_DIR";
/// Holds the user's `.mcp.json` in place of the profile.
pub const USER_MCP_DIR_ENV: &str = "CODA_USER_MCP_DIR";

/// For the start of each program: it ends with the error.
pub fn check_home() -> Result<(), NoHome> {
    find_home()?;
    for name in [SETTINGS_DIR_ENV, USER_MCP_DIR_ENV] {
        full_path(name, std::env::var_os(name))?;
    }
    Ok(())
}

/// The folder in the variable `name`, for code behind that check. In place of a part of a path it is a path
/// where nothing is.
pub fn folder_of(name: &'static str) -> Option<PathBuf> {
    full_path(name, std::env::var_os(name)).unwrap_or_else(|_| Some(PathBuf::from(NOWHERE)))
}

/// [`find_home`] for code behind that check. Without a home it is a path where nothing is.
pub fn coda_home() -> PathBuf {
    find_home().unwrap_or_else(|_| PathBuf::from(NOWHERE))
}

const NOWHERE: &str = if cfg!(windows) { r"\\?\coda-has-no-home" } else { "/nonexistent/coda-has-no-home" };

/// The `.coda` state directory under the resolved [`coda_home`].
pub fn coda_dir() -> PathBuf {
    coda_home().join(".coda")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    // `set_var`/`remove_var` mutate process-global state; serialise so the two
    // env-sensitive tests cannot interleave.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn only_a_full_path_is_a_home() {
        let system = std::env::temp_dir();
        let home = |explicit: Option<&str>| home_from(explicit.map(OsString::from), || Some(system.clone()));
        for relative in ["profile", ".", "../profile", "a\nb"] {
            let error = home(Some(relative)).unwrap_err();
            assert_eq!(error.to_string().lines().count(), 1, "{error}");
            assert!(error.to_string().contains("full path"));
        }
        assert_eq!(home(Some(system.to_str().unwrap())), Ok(system.clone()));
        assert_eq!(home(None), Ok(system.clone()));
        assert_eq!(home(Some("")), Ok(system.clone()));
        assert_eq!(home_from(None, || None), Err(NoHome::Missing));
        assert_eq!(home_from(None, || Some("home".into())), Err(NoHome::Missing));
        assert!(PathBuf::from(NOWHERE).is_absolute() && !PathBuf::from(NOWHERE).exists());
    }

    #[test]
    fn coda_home_prefers_the_explicit_override() {
        let _guard = ENV_LOCK.lock().unwrap();
        let saved = std::env::var_os(CODA_HOME_ENV);
        std::env::set_var(CODA_HOME_ENV, "C:\\isolated-home");
        assert_eq!(coda_home(), PathBuf::from("C:\\isolated-home"));
        assert_eq!(coda_dir(), PathBuf::from("C:\\isolated-home").join(".coda"));
        match saved {
            Some(v) => std::env::set_var(CODA_HOME_ENV, v),
            None => std::env::remove_var(CODA_HOME_ENV),
        }
    }

    #[test]
    fn coda_home_falls_back_to_the_os_home_when_unset() {
        let _guard = ENV_LOCK.lock().unwrap();
        let saved = std::env::var_os(CODA_HOME_ENV);
        std::env::remove_var(CODA_HOME_ENV);
        // Whatever the OS reports, it must not be empty and must not be the
        // override sentinel.
        let home = coda_home();
        assert!(!home.as_os_str().is_empty());
        assert_ne!(home, PathBuf::from("C:\\isolated-home"));
        if let Some(v) = saved {
            std::env::set_var(CODA_HOME_ENV, v);
        }
    }
}
