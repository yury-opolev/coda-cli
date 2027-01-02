//! The bridge program: where it is, and its commands that end by themselves.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::Command;

use super::RemoteSettings;

#[cfg(windows)]
const PROGRAM: &str = "push-agent-bridge.exe";
#[cfg(not(windows))]
const PROGRAM: &str = "push-agent-bridge";

/// The browser part of `connect` waits for the user, for up to five minutes.
const CONNECT_WAIT: Duration = Duration::from_secs(330);
/// After a typed code the user has ten minutes to approve the computer, and the bridge waits a little
/// longer.
const APPROVAL_WAIT: Duration = Duration::from_secs(690);
const COMMAND_WAIT: Duration = Duration::from_secs(60);

/// A SHA-256 in base64url.
const THUMBPRINT_CHARS: usize = 43;

/// Where the bridge is when the settings do not say: folders of this user only. The current
/// folder and `PATH` are never looked at, because a repository can put a program there.
fn usual_places() -> Vec<PathBuf> {
    let data = directories::BaseDirs::new().map(|dirs| dirs.data_local_dir().to_owned());
    data.map(|data| {
        ["Programs/push-messenger", "push-messenger"]
            .map(|folder| data.join(folder).join(PROGRAM))
            .to_vec()
    })
    .unwrap_or_default()
}

/// The bridge program, or what the user can do about its absence.
pub fn find(settings: &RemoteSettings) -> Result<PathBuf, String> {
    // A test never starts the bridge of the person who runs it: the system names that folder, and no
    // variable can move it.
    find_in(settings, if cfg!(test) { Vec::new() } else { usual_places() })
}

fn find_in(settings: &RemoteSettings, places: Vec<PathBuf>) -> Result<PathBuf, String> {
    if let Some(path) = &settings.bridge_path {
        return if !path.is_absolute() {
            Err(format!("remote.bridgePath must be a full path; it is \"{}\".", path.display()))
        } else if path.is_file() {
            Ok(path.clone())
        } else {
            Err(format!("There is no program at {} (remote.bridgePath).", path.display()))
        };
    }
    places.iter().find(|place| place.is_file()).cloned().ok_or_else(|| {
        let place = places.first().map(|place| place.display().to_string());
        format!(
            "Remote control needs push-messenger's bridge. Put {PROGRAM} at {}, or set remote.bridgePath in your settings to where it is.",
            place.unwrap_or_else(|| PROGRAM.to_owned()),
        )
    })
}

/// A command about this computer's connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComputerCommand {
    /// Opens the browser.
    Connect,
    /// Connects with a code that the user typed.
    ConnectWithCode(String),
    Status,
    /// Ends the connection for good: the key is deleted too.
    Clean,
}

/// What the bridge said about the computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Computer {
    pub connected: bool,
    pub name: Option<String>,
    pub thumbprint: Option<String>,
}

/// Why a command did not work: the bridge's stable code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal(pub String);

/// Runs `command` for `server`. The code goes over standard input, because other programs can
/// read arguments. `approve` gets the key's thumbprint while the computer waits for its approval.
pub async fn computer(
    bridge: &Path,
    server: &str,
    command: ComputerCommand,
    approve: impl Fn(String) + Send + 'static,
) -> Result<Computer, Refusal> {
    let (arguments, input, wait): (&[&str], _, _) = match command {
        ComputerCommand::Connect => (&["connect"], None, CONNECT_WAIT),
        ComputerCommand::ConnectWithCode(code) => (&["connect", "--code", "-"], Some(code), APPROVAL_WAIT),
        ComputerCommand::Status => (&["status"], None, COMMAND_WAIT),
        ComputerCommand::Clean => (&["disconnect", "--delete-key"], None, COMMAND_WAIT),
    };
    let mut process = Command::new(bridge);
    process
        .arg("computer")
        .args(arguments)
        .args(["--server", server])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    without_window(&mut process);
    let mut child = process.spawn().map_err(|_| Refusal("cannot_start".to_owned()))?;
    if let (Some(mut stdin), Some(code)) = (child.stdin.take(), input) {
        let _ = stdin.write_all(format!("{}\n", code.trim()).as_bytes()).await;
    }
    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(tell_thumbprint(stderr, approve));
    }
    match tokio::time::timeout(wait, child.wait_with_output()).await {
        Ok(Ok(output)) => read_answer(&output.stdout),
        _ => Err(Refusal("no_answer".to_owned())),
    }
}

/// Reads all that the bridge says, so that it never waits for a reader. The thumbprint is on a line
/// of its own.
async fn tell_thumbprint(said: impl AsyncRead + Unpin, approve: impl Fn(String)) {
    let mut lines = BufReader::new(said).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let line = line.trim();
        if line.len() == THUMBPRINT_CHARS && line.chars().all(|c| c.is_ascii_alphanumeric() || "-_".contains(c)) {
            approve(line.to_owned());
        }
    }
}

/// No console window flashes up.
pub(super) fn without_window(process: &mut Command) {
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        process.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = process;
}

/// Reads the one JSON object that a command prints. An older bridge does not know the command and
/// prints none.
fn read_answer(output: &[u8]) -> Result<Computer, Refusal> {
    let answer: Value = serde_json::from_slice(output).map_err(|_| Refusal("too_old".to_owned()))?;
    let text = |key: &str| answer.get(key).and_then(Value::as_str).map(str::to_owned);
    if answer.get("ok") != Some(&Value::Bool(true)) {
        return Err(Refusal(text("code").unwrap_or_else(|| "failed".to_owned())));
    }
    Ok(Computer {
        connected: answer.get("connected") == Some(&Value::Bool(true)),
        name: text("name"),
        thumbprint: text("thumbprint"),
    })
}

/// What the user reads for a code of the bridge. The code itself is shown only when this version
/// does not know it.
pub fn explain(code: &str) -> String {
    let text = match code {
        "not_connected" | "computer_disconnected" | "computer_expired" => {
            "This computer isn't connected. Run /remote-setup."
        }
        "owner_sign_in_needed" => "Sign in to push-messenger in your browser once, then try again.",
        "session_in_use" => {
            "This session is still in use on push-messenger: it is open elsewhere, or its last run is not released yet."
        }
        "session_limit" => "You have too many open sessions. Close or delete one in push-messenger.",
        "session_deleted" => {
            "This session's chat was deleted in push-messenger. Run /remote-control for a new one."
        }
        "not_offered" => "This server has no remote control, or it is switched off there.",
        "no_web_app" => "This server names no web page to connect with. Use /remote-setup --code.",
        "no_typed_codes" => "This server takes no codes. Run /remote-setup without --code.",
        "timed_out" => "Nobody agreed in time. Run /remote-setup again.",
        "not_approved" => "The computer was not approved in push-messenger. Make a new code to try again.",
        "approval_needed" => {
            "The server waits for an approval that this push-agent-bridge does not know. Update push-agent-bridge."
        }
        "code_refused" => "The code is wrong, already used or too old. Make a new one.",
        "key_in_use" => "This computer is connected to another person's account.",
        "too_many_computers" => "You have too many connected computers. Disconnect one in push-messenger.",
        "bad_server" => "The bridge does not accept this server's address.",
        "rate_limited" => "Too many tries. Wait a while, then try again.",
        "unreachable" => "The server cannot be reached. Check the address and your connection.",
        "clock_or_address" => {
            "The server did not accept this computer's signature. Check the clock and the address."
        }
        "key_failed" => "Windows could not use this computer's key.",
        "too_old" | "protocol_not_supported" => {
            "This version of push-agent-bridge does not fit this Coda. Update push-agent-bridge."
        }
        "cannot_start" => "push-agent-bridge could not be started.",
        "no_answer" => "push-agent-bridge did not answer.",
        other => return format!("Remote control does not work ({other})."),
    };
    text.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_path(path: PathBuf) -> RemoteSettings {
        RemoteSettings { bridge_path: Some(path), ..RemoteSettings::default() }
    }

    #[test]
    fn the_bridge_is_in_the_settings_or_a_usual_place_and_nowhere_else() {
        let dir = tempfile::tempdir().unwrap();
        let there = dir.path().join(PROGRAM);
        let missing = dir.path().join("missing").join(PROGRAM);
        let nowhere = find_in(&RemoteSettings::default(), vec![missing.clone()]).unwrap_err();
        assert!(nowhere.contains("remote.bridgePath"), "{nowhere}");
        std::fs::write(&there, "").unwrap();
        let places = vec![missing.clone(), there.clone()];
        assert_eq!(find_in(&RemoteSettings::default(), places.clone()), Ok(there.clone()));
        assert_eq!(find_in(&with_path(there.clone()), Vec::new()), Ok(there));
        // A setting that is wrong is said, not worked around.
        assert!(find_in(&with_path(missing), places.clone()).is_err());
        let relative = find_in(&with_path(PROGRAM.into()), places).unwrap_err();
        assert!(relative.contains("full path"), "{relative}");
        assert!(usual_places().iter().all(|place| place.is_absolute()));
    }

    #[test]
    fn an_answer_is_read_and_an_old_bridge_is_told_apart() {
        let connected = br#"{"ok":true,"connected":true,"name":"Desk","thumbprint":"abc","server":"s"}"#;
        let expected = Computer { connected: true, name: Some("Desk".into()), thumbprint: Some("abc".into()) };
        assert_eq!(read_answer(connected), Ok(expected));
        let refused = |output: &[u8]| read_answer(output).unwrap_err().0;
        assert_eq!(refused(br#"{"ok":false,"code":"timed_out"}"#), "timed_out");
        assert_eq!(refused(br#"{"connected":true}"#), "failed");
        assert_eq!(refused(b""), "too_old");
    }

    #[test]
    fn each_code_reads_as_a_sentence() {
        assert_eq!(explain("computer_expired"), "This computer isn't connected. Run /remote-setup.");
        assert!(explain("session_in_use").starts_with("This session is still in use on push-messenger"));
        assert!(explain("something_new").contains("something_new"));
    }

    #[tokio::test]
    async fn the_thumbprint_is_told_and_nothing_else_that_the_bridge_says() {
        let thumbprint = "xx0BcA-wMohw8atYDJOe6peGModklG2wRHBlXHMvl0M";
        let said = format!(
            "Open https://chat.example.com/connect\r\nIt must show this thumbprint:\r\nWaiting\r\n{thumbprint}\r\n{}\n",
            "a b".repeat(15),
        );
        let told = std::sync::Mutex::new(Vec::new());
        tell_thumbprint(said.as_bytes(), |line| told.lock().unwrap().push(line)).await;
        assert_eq!(told.into_inner().unwrap(), [thumbprint]);
    }

    #[tokio::test]
    async fn a_program_that_is_no_bridge_is_a_refusal() {
        let missing = computer(Path::new("no-such-bridge"), "https://a", ComputerCommand::Status, |_| {}).await;
        assert_eq!(missing, Err(Refusal("cannot_start".into())));
        let other = std::env::current_exe().unwrap();
        let other = computer(&other, "https://a", ComputerCommand::Status, |_| {}).await;
        assert_eq!(other, Err(Refusal("too_old".into())));
    }
}
