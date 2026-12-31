//! Launching `coda` shows an animated progress screen until the UI is ready.
//!
//! The real front-end runs under a real console host (ConPTY). The project
//! has a `.mcp.json` whose only server is a PowerShell script that never
//! answers MCP `initialize`, so the engine hangs while connecting it (the MCP
//! connect timeout is 30 s). The progress box must appear at once, name the
//! phase and the server it waits for, keep its elapsed time moving, and on
//! Ctrl+C stop the engine (and its MCP server) and restore the terminal
//! before printing why nothing started (exit code 130). A failed start — the
//! engine, or a startup option it rejects — prints a readable error on the
//! restored screen and leaves no engine behind; a launch whose output is
//! redirected starts nothing and says why, with no escape sequences.
#![cfg(windows)]

coda_test_home::guard!();

#[path = "support/conpty.rs"]
mod conpty;
mod support;

use std::path::Path;
use std::time::{Duration, Instant};

use conpty::{Pty, HELPER_ENV, SERIAL};

const COLS: i16 = 120;
const ROWS: i16 = 40;
const LEAVE_ALTERNATE_SCREEN: &str = "\x1b[?1049l";
const MISSING_ENGINE: &str = r"C:\definitely\missing\coda-engine.exe";

/// Not a test of its own: the console helper the screen reader runs.
#[test]
fn console_helper() {
    if let Ok(mode) = std::env::var(HELPER_ENV) {
        conpty::helper_main(&mode);
    }
}

/// A loopback provider that answers everything with 404: the engine never
/// gets far enough to talk to it, but it needs an endpoint to start.
async fn refusing_provider() -> String {
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else { return };
            tokio::spawn(async move {
                let _ = support::read_one_request(&mut socket).await;
                let response = "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    format!("http://127.0.0.1:{port}")
}

/// A project `.mcp.json` with one stdio server that records its own pid (the
/// test looks its parent, the engine, up while it runs), then reads (and
/// ignores) stdin until it closes — never answering `initialize`. No WMI
/// query: a cold `Get-CimInstance` can take seconds of the engine's 30 s MCP
/// connect timeout.
fn write_hanging_mcp_config(project: &Path, pid_file: &Path) {
    let staging = pid_file.with_extension("tmp");
    // No double quotes: the script travels as one command-line argument.
    let script = format!(
        "Set-Content -LiteralPath '{staging}' -Value ('' + $PID); \
         Move-Item -LiteralPath '{staging}' -Destination '{final}'; \
         while ($null -ne [Console]::In.ReadLine()) {{ }}",
        staging = staging.display(),
        final = pid_file.display(),
    );
    let config = serde_json::json!({
        "mcpServers": {
            "slow-fixture": {
                "command": "powershell.exe",
                "args": ["-NoProfile", "-NonInteractive", "-Command", script],
            }
        }
    });
    std::fs::write(project.join(".mcp.json"), serde_json::to_vec_pretty(&config).unwrap()).unwrap();
}

/// Whether process `pid` is still running.
fn alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE};
    // SAFETY: the handle is checked and closed here.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            return false;
        }
        let running = WaitForSingleObject(handle, 0) == WAIT_TIMEOUT;
        CloseHandle(handle);
        running
    }
}

fn wait_gone(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if !alive(pid) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn contains(screen: &[String], needle: &str) -> bool {
    screen.iter().any(|row| row.contains(needle))
}

/// The progress box's "elapsed 3.4s" label, if the box is drawn.
fn elapsed_label(screen: &[String]) -> Option<String> {
    screen.iter().find_map(|row| {
        let rest = &row[row.find("elapsed ")? + "elapsed ".len()..];
        Some(rest.split_whitespace().next().unwrap_or_default().trim_end_matches('│').to_owned())
    })
}

/// The sandboxed environment every launch here runs in: no user MCP config,
/// project MCP allowed, nothing sensitive inherited.
fn sandbox_env(sandbox: &support::Sandbox) -> Vec<(String, String)> {
    let mut env = vec![
        ("CODA_HOME".to_owned(), sandbox.home.path().display().to_string()),
        // The user-scope `.mcp.json` otherwise resolves to the real ~/.coda.
        ("CODA_USER_MCP_DIR".to_owned(), sandbox.home.path().display().to_string()),
        ("CODA_DISABLE_PROJECT_MCP".to_owned(), String::new()),
    ];
    for var in support::scrubbed_env_vars() {
        env.push((var, String::new()));
    }
    env
}

fn spawn(command_line: &str, sandbox: &support::Sandbox) -> Pty {
    let env = sandbox_env(sandbox);
    let env: Vec<(&str, String)> = env.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
    Pty::spawn(command_line, &env, Some(sandbox.cwd.path()), COLS, ROWS)
}

/// Panics with `what`, the screen (when readable) and the tail of the VT stream.
fn fail(pty: &Pty, what: &str, screen: &[String]) -> ! {
    let output = pty.output();
    let tail: String = output.chars().rev().take(4000).collect::<Vec<_>>().into_iter().rev().collect();
    panic!("{what}\n--- screen ---\n{}\n--- VT output tail ---\n{tail:?}", screen.join("\n"));
}

fn wait(pty: &Pty, what: &str, timeout: Duration, check: impl Fn(&[String]) -> bool) -> Vec<String> {
    match pty.wait_for_screen(timeout, check) {
        Ok(screen) => screen,
        Err(screen) => fail(pty, what, &screen),
    }
}

/// One Ctrl+C press and release in win32-input-mode.
fn ctrl_c(pty: &Pty) {
    const LEFT_CTRL_PRESSED: u16 = 0x0008;
    let (vk, scan, unit) = (0x43, 0x2E, 0x03);
    pty.send(
        format!(
            "\x1b[{vk};{scan};{unit};1;{LEFT_CTRL_PRESSED};1_\x1b[{vk};{scan};{unit};0;{LEFT_CTRL_PRESSED};1_"
        )
        .as_bytes(),
    );
}

#[test]
fn startup_shows_animated_progress_and_ctrl_c_cancels_cleanly() {
    if std::env::var(HELPER_ENV).is_ok() {
        return;
    }
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
    let endpoint = runtime.block_on(refusing_provider());
    let sandbox = support::Sandbox::new();
    let scratch = tempfile::tempdir().unwrap();
    let pid_file = scratch.path().join("slow-fixture.pids");
    write_hanging_mcp_config(sandbox.cwd.path(), &pid_file);

    let command_line = format!(
        "\"{}\" --engine-arg=--api-key --engine-arg=sk-fixture-not-a-real-key --engine-arg=--endpoint --engine-arg={endpoint}",
        support::coda_exe().display()
    );
    let launched = Instant::now();
    let pty = spawn(&command_line, &sandbox);

    // ── The box appears at once ──────────────────────────────────────────────
    let first = wait(&pty, "the startup progress box never appeared", Duration::from_secs(10), |screen| {
        contains(screen, "Starting engine") || elapsed_label(screen).is_some()
    });
    let appeared = launched.elapsed();
    eprintln!("startup progress appeared {appeared:?} after launch (screen-read latency included)");
    assert!(appeared < Duration::from_secs(2), "the progress box took {appeared:?}:\n{}", first.join("\n"));

    // ── The engine's own progress names the server it waits for ──────────────
    let named = wait(&pty, "the box never showed the hanging MCP server", Duration::from_secs(30), |screen| {
        contains(screen, "Loading plugins and MCP servers") && contains(screen, "slow-fixture")
    });
    assert!(contains(&named, "Ctrl+C: cancel"), "no cancel hint:\n{}", named.join("\n"));
    eprintln!(
        "startup progress rows: {:?}",
        named.iter().filter(|row| row.contains("MCP") || row.contains("elapsed")).map(|row| row.trim()).collect::<Vec<_>>()
    );

    // ── The elapsed time keeps moving ────────────────────────────────────────
    let before = elapsed_label(&pty.screen());
    std::thread::sleep(Duration::from_secs(1));
    let after = elapsed_label(&pty.screen());
    assert!(before.is_some() && after.is_some(), "the elapsed label vanished: {before:?} {after:?}");
    assert_ne!(before, after, "the elapsed time did not advance");

    let deadline = Instant::now() + Duration::from_secs(20);
    let pids = loop {
        if let Ok(text) = std::fs::read_to_string(&pid_file) {
            if let Ok(mcp_pid) = text.trim().parse::<u32>() {
                let engine_pid = conpty::parent_pid(mcp_pid).expect("the hanging MCP server is running");
                break [engine_pid, mcp_pid];
            }
        }
        if Instant::now() >= deadline {
            fail(&pty, "the hanging MCP server never started (no pid file)", &pty.screen());
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let (engine_pid, mcp_pid) = (pids[0], pids[1]);
    eprintln!("engine pid {engine_pid}, hanging MCP server pid {mcp_pid}");
    assert!(alive(engine_pid), "the engine is not running");

    // ── Ctrl+C cancels, restores the terminal and stops everything ───────────
    let pressed = Instant::now();
    ctrl_c(&pty);
    let Some(code) = pty.wait_exit(Duration::from_secs(10)) else {
        fail(&pty, "coda did not exit on Ctrl+C during startup", &pty.screen());
    };
    eprintln!("coda exited with {code:#x} {:?} after Ctrl+C", pressed.elapsed());
    assert_eq!(code, 130, "a cancelled startup exits as interrupted");
    assert!(
        pty.wait_for_output("Startup cancelled", Duration::from_secs(5)),
        "no cancellation message:\n{:?}",
        pty.output()
    );
    let output = pty.output();
    let left = output.rfind(LEAVE_ALTERNATE_SCREEN).unwrap_or_else(|| panic!("the alternate screen was never left:\n{output:?}"));
    let message = output.rfind("Startup cancelled").unwrap();
    assert!(left < message, "the message was printed before the terminal was restored:\n{output:?}");

    assert!(wait_gone(engine_pid, Duration::from_secs(5)), "the engine {engine_pid} outlived the cancel");
    assert!(wait_gone(mcp_pid, Duration::from_secs(5)), "the MCP server {mcp_pid} outlived the cancel");
    drop(runtime);
}

#[test]
fn a_startup_failure_prints_a_readable_error_on_the_restored_screen() {
    if std::env::var(HELPER_ENV).is_ok() {
        return;
    }
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let sandbox = support::Sandbox::new();
    let command_line = format!("\"{}\" --engine {MISSING_ENGINE}", support::coda_exe().display());
    let pty = spawn(&command_line, &sandbox);

    let Some(code) = pty.wait_exit(Duration::from_secs(30)) else {
        fail(&pty, "coda did not exit after its engine failed to start", &pty.screen());
    };
    assert_ne!(code, 0, "a failed startup must exit nonzero");
    assert!(
        pty.wait_for_output("failed to start the engine", Duration::from_secs(5)),
        "no readable error:\n{:?}",
        pty.output()
    );
    let output = pty.output();
    let left = output.rfind(LEAVE_ALTERNATE_SCREEN).unwrap_or_else(|| panic!("the alternate screen was never left:\n{output:?}"));
    let error = output.rfind("failed to start the engine").unwrap();
    assert!(left < error, "the error was printed before the terminal was restored:\n{output:?}");
    let after = &output[left..];
    assert!(!after.contains("elapsed"), "the progress box was left on the restored screen:\n{after:?}");
    eprintln!("restored screen output: {after:?}");
}

#[test]
fn input_typed_during_startup_reaches_the_composer() {
    if std::env::var(HELPER_ENV).is_ok() {
        return;
    }
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
    let endpoint = runtime.block_on(refusing_provider());
    let sandbox = support::Sandbox::new();
    // An MCP server that never answers and gives up after a few seconds: the
    // engine waits for it, then carries on without it.
    let config = serde_json::json!({
        "mcpServers": {
            "sleepy-fixture": {
                "command": "powershell.exe",
                "args": ["-NoProfile", "-NonInteractive", "-Command", "Start-Sleep -Seconds 4"],
            }
        }
    });
    std::fs::write(sandbox.cwd.path().join(".mcp.json"), serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    let command_line = format!(
        "\"{}\" --engine-arg=--api-key --engine-arg=sk-fixture-not-a-real-key --engine-arg=--endpoint --engine-arg={endpoint}",
        support::coda_exe().display()
    );
    let pty = spawn(&command_line, &sandbox);
    wait(&pty, "the box never showed the sleepy MCP server", Duration::from_secs(20), |screen| {
        contains(screen, "sleepy-fixture") && elapsed_label(screen).is_some()
    });

    pty.send(b"\x1b[200~typed-ahead-\x1b[201~");
    std::thread::sleep(Duration::from_millis(200));
    for (vk, scan, unit) in [(0x5A, 0x2C, 0x7A), (0x51, 0x10, 0x71)] {
        pty.send(format!("\x1b[{vk};{scan};{unit};1;0;1_\x1b[{vk};{scan};{unit};0;0;1_").as_bytes());
        std::thread::sleep(Duration::from_millis(100));
    }
    let typed = pty.screen();
    assert!(contains(&typed, "sleepy-fixture"), "startup ended before the input was typed:\n{}", typed.join("\n"));

    let ready = wait(&pty, "the typed-ahead input never reached the composer", Duration::from_secs(60), |screen| {
        !contains(screen, "Ctrl+C: cancel") && contains(screen, "typed-ahead-zq")
    });
    assert!(elapsed_label(&ready).is_none(), "the progress box is still drawn:\n{}", ready.join("\n"));

    for _ in 0..5 {
        if pty.wait_exit(Duration::ZERO).is_some() {
            break;
        }
        ctrl_c(&pty);
        std::thread::sleep(Duration::from_millis(300));
    }
    if pty.wait_exit(Duration::from_secs(30)).is_none() {
        fail(&pty, "coda did not exit on Ctrl+C", &pty.screen());
    }
    drop(runtime);
}

/// A project `.mcp.json` with one stdio server that records its parent (the
/// engine) and exits at once, so the engine logs it as failed and carries on.
fn write_reporting_mcp_config(project: &Path, pid_file: &Path) {
    let staging = pid_file.with_extension("tmp");
    // No double quotes: the script travels as one command-line argument.
    let script = format!(
        "$p = (Get-CimInstance Win32_Process -Filter ('ProcessId=' + $PID)).ParentProcessId; \
         Set-Content -LiteralPath '{staging}' -Value ('' + $p); \
         Move-Item -LiteralPath '{staging}' -Destination '{final}'",
        staging = staging.display(),
        final = pid_file.display(),
    );
    let config = serde_json::json!({
        "mcpServers": {
            "reporting-fixture": {
                "command": "powershell.exe",
                "args": ["-NoProfile", "-NonInteractive", "-Command", script],
            }
        }
    });
    std::fs::write(project.join(".mcp.json"), serde_json::to_vec_pretty(&config).unwrap()).unwrap();
}

#[test]
fn a_rejected_startup_option_aborts_cleanly() {
    if std::env::var(HELPER_ENV).is_ok() {
        return;
    }
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
    let endpoint = runtime.block_on(refusing_provider());
    let sandbox = support::Sandbox::new();
    let scratch = tempfile::tempdir().unwrap();
    let pid_file = scratch.path().join("engine.pid");
    write_reporting_mcp_config(sandbox.cwd.path(), &pid_file);

    // Accepted by the command line, refused by the engine once the session
    // is open: the launch fails while applying its startup options.
    let command_line = format!(
        "\"{}\" --permission-mode not-a-mode --engine-arg=--api-key --engine-arg=sk-fixture-not-a-real-key --engine-arg=--endpoint --engine-arg={endpoint}",
        support::coda_exe().display()
    );
    let pty = spawn(&command_line, &sandbox);
    let Some(code) = pty.wait_exit(Duration::from_secs(90)) else {
        fail(&pty, "coda did not exit after a startup option was rejected", &pty.screen());
    };
    assert_ne!(code, 0, "a rejected startup option must exit nonzero");
    const REJECTED: &str = "--permission-mode not-a-mode was not applied";
    assert!(pty.wait_for_output(REJECTED, Duration::from_secs(5)), "no readable error:\n{:?}", pty.output());
    let output = pty.output();
    let left = output.rfind(LEAVE_ALTERNATE_SCREEN).unwrap_or_else(|| panic!("the alternate screen was never left:\n{output:?}"));
    let error = output.rfind(REJECTED).unwrap();
    assert!(left < error, "the error was printed before the terminal was restored:\n{output:?}");

    let deadline = Instant::now() + Duration::from_secs(30);
    let engine_pid = loop {
        if let Some(pid) = std::fs::read_to_string(&pid_file).ok().and_then(|text| text.trim().parse::<u32>().ok()) {
            break pid;
        }
        assert!(Instant::now() < deadline, "the MCP fixture never reported the engine pid");
        std::thread::sleep(Duration::from_millis(100));
    };
    eprintln!("engine pid {engine_pid}");
    assert!(wait_gone(engine_pid, Duration::from_secs(10)), "the engine {engine_pid} outlived the failed launch");
    drop(runtime);
}

#[test]
fn with_redirected_output_nothing_starts() {
    if std::env::var(HELPER_ENV).is_ok() {
        return;
    }
    let sandbox = support::Sandbox::new();
    let mut command = std::process::Command::new(support::coda_exe());
    command
        .args(["--engine", MISSING_ENGINE])
        .current_dir(sandbox.cwd.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    for (key, value) in sandbox_env(&sandbox) {
        if value.is_empty() {
            command.env_remove(key);
        } else {
            command.env(key, value);
        }
    }
    let output = command.output().expect("coda starts");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "a launch without a terminal must exit nonzero");
    assert!(stderr.contains("needs a terminal (stdout is redirected)"), "stderr: {stderr:?}");
    // The (missing) engine was never started.
    assert!(!stderr.contains("failed to start the engine"), "stderr: {stderr:?}");
    assert!(!output.stdout.contains(&0x1b), "escape sequences on stdout: {stdout:?}");
    assert!(!output.stderr.contains(&0x1b), "escape sequences on stderr: {stderr:?}");
}
