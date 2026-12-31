//! Tests only. A test never uses the files, the logins or the providers of the person who runs it.
//!
//! Each test program has this line, also a new one: in `lib.rs` and `main.rs` with `#[cfg(test)]`
//! above it, and in each file of `tests/` without that.
//!
//! ```text
//! coda_test_home::guard!();
//! ```
//!
//! `tests/every_program.rs` of this crate fails when one is missing.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub use ctor;

extern crate self as coda_test_home;

/// Set in a guarded program, and so in the programs that it starts.
const MARK: &str = "CODA_TEST_HOME";
/// Names the profile for a test that needs a real one. Such a test is ignored by default.
pub const REAL_HOME: &str = "CODA_TEST_REAL_HOME";
const ALONE: &str = "CODA_TEST_ALONE";
const PROXIES: [&str; 3] = ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"];
const KEPT: Duration = Duration::from_secs(24 * 60 * 60);
/// Nothing listens there, so a request to another computer fails at once.
const NO_NETWORK: &str = "http://127.0.0.1:9";

/// Runs [`isolate`] before the first test of the program.
#[macro_export]
macro_rules! guard {
    () => {
        #[$crate::ctor::ctor(unsafe, crate_path = $crate::ctor)]
        fn coda_test_home_guard() {
            $crate::isolate();
        }
    };
}

/// Gives this process an empty home, no login and no way to another computer. The programs that it
/// starts get the same. Call it while the process has one thread.
pub fn isolate() {
    // A guarded program started this one, and what it set is meant so.
    let has_home = |mark: OsString| !mark.is_empty() && std::env::var_os("CODA_HOME").is_some();
    if std::env::var_os(MARK).is_some_and(has_home) {
        return;
    }
    let all = std::env::temp_dir().join("coda-test-homes");
    remove_old(&all);
    let home = all.join(std::process::id().to_string());
    // The number can be that of an earlier process.
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).expect("a home folder for the tests");

    for (name, _) in std::env::vars_os() {
        if is_personal(&name.to_string_lossy()) {
            std::env::remove_var(name);
        }
    }
    keep_the_tools_of_cargo();
    std::env::set_var("CODA_HOME", &home);
    // An older engine, git and shells look here.
    for name in ["USERPROFILE", "HOME"] {
        std::env::set_var(name, &home);
    }
    for (name, folder) in [
        ("APPDATA", "AppData/Roaming"),
        ("LOCALAPPDATA", "AppData/Local"),
        ("XDG_CONFIG_HOME", ".config"),
        ("XDG_DATA_HOME", ".local/share"),
        ("XDG_STATE_HOME", ".local/state"),
        ("XDG_CACHE_HOME", ".cache"),
    ] {
        std::env::set_var(name, home.join(folder));
    }
    for name in PROXIES {
        std::env::set_var(name, NO_NETWORK);
        #[cfg(not(windows))]
        std::env::set_var(name.to_lowercase(), NO_NETWORK);
    }
    // The servers of the tests are on this computer. No name below `.invalid` exists anywhere.
    let own = "127.0.0.1,localhost,::1,.invalid";
    std::env::set_var("NO_PROXY", own);
    #[cfg(not(windows))]
    std::env::set_var("no_proxy", own);
    std::env::set_var(MARK, &home);
}

/// For an ignored test that needs a real login. The first call runs `test` again in a program of its
/// own and gives `false`: then the test returns. Only there `CODA_HOME` is the folder that the person
/// named, and the way to other computers is open. The tests beside it keep their empty home.
pub fn runs_with_real_home(test: &str) -> bool {
    runs_alone(test, || {
        let home = std::env::var_os(REAL_HOME).filter(|home| !home.is_empty());
        Some(home.unwrap_or_else(|| {
            panic!("This test uses a real login. Name the folder that has its .coda in {REAL_HOME}.")
        }))
    })
}

/// The same for an ignored test that needs other computers and no login.
pub fn runs_with_network(test: &str) -> bool {
    runs_alone(test, || None)
}

fn runs_alone(test: &str, home: impl FnOnce() -> Option<OsString>) -> bool {
    if std::env::var_os(ALONE).is_some_and(|alone| alone == test) {
        return true;
    }
    let mut alone = std::process::Command::new(std::env::current_exe().expect("this program"));
    alone.args([test, "--exact", "--include-ignored", "--nocapture"]).env(ALONE, test);
    for name in PROXIES {
        alone.env_remove(name).env_remove(name.to_lowercase());
    }
    if let Some(home) = home() {
        alone.env("CODA_HOME", home);
    }
    assert!(alone.status().expect("this program starts").success(), "{test} failed in its own program");
    false
}

/// Logins, and settings of Coda that name one or another folder.
fn is_personal(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    let of_someone = ["ANTHROPIC_", "CLAUDE_", "OPENAI_", "GH_", "GITHUB_", "COPILOT_", "CODA_SERVE_", "CODA_DIAG_", "XDG_"];
    let secret = ["_API_KEY", "_TOKEN", "_SECRET", "_PASSWORD"];
    let of_coda = [
        "CODA_SETTINGS_DIR", "CODA_USER_MCP_DIR", "CODA_CREDENTIAL_BACKEND", "CODA_MODELS_PATH", "CODA_LOG",
        // The way to the secret store of a Linux desktop.
        "DBUS_SESSION_BUS_ADDRESS",
    ];
    of_someone.iter().any(|start| name.starts_with(start))
        || secret.iter().any(|end| name.ends_with(end))
        || of_coda.contains(&name.as_str())
}

/// Some tests run cargo. It finds its tools in the home folder when nothing names them.
fn keep_the_tools_of_cargo() {
    let home = ["USERPROFILE", "HOME"].iter().find_map(std::env::var_os).map(PathBuf::from);
    for (name, folder) in [("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")] {
        let usual = home.as_ref().map(|home| home.join(folder)).filter(|usual| usual.is_dir());
        if let (None, Some(usual)) = (std::env::var_os(name), usual) {
            std::env::set_var(name, usual);
        }
    }
}

/// Nothing runs at the end of a test program, so a later one cleans up.
fn remove_old(all: &Path) {
    let own = std::process::id().to_string();
    for entry in std::fs::read_dir(all).into_iter().flatten().flatten() {
        let age = entry.metadata().and_then(|data| data.modified()).ok().and_then(|at| at.elapsed().ok());
        if age.is_some_and(|age| age > KEPT) && entry.file_name() != OsStr::new(&own) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_login_is_known_by_its_name_and_the_words_of_a_test_are_left() {
        for name in [
            "ANTHROPIC_API_KEY", "gh_token", "GITHUB_TOKEN", "GH_COPILOT_API_BASE_URL", "MISTRAL_API_KEY", "CODA_SERVE_API_KEY",
            "CLAUDE_CONFIG_DIR", "CODA_USER_MCP_DIR",
        ] {
            assert!(is_personal(name), "{name}");
        }
        for name in ["PATH", "TEMP", "CARGO", "CODA_TEST_CHILD_PROFILE", "CODA_ENGINE", REAL_HOME] {
            assert!(!is_personal(name), "{name}");
        }
    }
}

#[cfg(test)]
coda_test_home::guard!();
