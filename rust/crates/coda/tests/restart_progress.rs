//! `/plugin reload` against a replacement engine that never finishes starting
//! must not freeze the terminal.
//!
//! The real `coda` front-end runs under a real console host (ConPTY). After
//! one exchange (so the session is saved), the project gets a `.mcp.json`
//! whose only server is a PowerShell script that never answers MCP
//! `initialize`. The replacement engine connects project MCP servers before
//! it reads its stdin, so it hangs in startup — for longer than this test
//! waits (the MCP connect timeout is 30 s). While it hangs the progress box
//! must keep animating, survive a resize and refuse prompts; Esc must stop
//! the replacement (and with it the MCP server), and the original engine
//! must keep answering.
#![cfg(windows)]

coda_test_home::guard!();

#[path = "support/conpty.rs"]
mod conpty;
mod support;

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use conpty::{Pty, HELPER_ENV, SERIAL};

const COLS: i16 = 120;
const ROWS: i16 = 40;

/// Not a test of its own: the console helper the screen reader runs.
#[test]
fn console_helper() {
    if let Ok(mode) = std::env::var(HELPER_ENV) {
        conpty::helper_main(&mode);
    }
}

/// A loopback provider: the n-th conversation request is answered with
/// `FIXTURE-REPLY-<n>`; anything else (model listing, …) is a 404.
async fn counting_provider() -> (String, Arc<AtomicUsize>) {
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let served = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&served);
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else { return };
            let counter = Arc::clone(&counter);
            tokio::spawn(async move {
                let body = support::read_one_request(&mut socket).await;
                let response = if body.contains("\"messages\"") {
                    let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{}",
                        support::text_turn(&format!("FIXTURE-REPLY-{n}"))
                    )
                } else {
                    "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_owned()
                };
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    (format!("http://127.0.0.1:{port}"), served)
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

/// The spinner glyph before the "Reloading plugins:" headline.
fn spinner(screen: &[String]) -> Option<char> {
    screen.iter().find_map(|row| {
        let head = &row[..row.find(" Reloading plugins:")?];
        head.chars().last()
    })
}

struct Session {
    pty: Pty,
}

impl Session {
    /// Panics with `what`, the current screen and the tail of the VT stream.
    fn fail(&self, what: &str, screen: &[String]) -> ! {
        let output = self.pty.output();
        let tail: String = output.chars().rev().take(4000).collect::<Vec<_>>().into_iter().rev().collect();
        panic!("{what}\n--- screen ---\n{}\n--- VT output tail ---\n{tail:?}", screen.join("\n"));
    }

    fn wait(&self, what: &str, timeout: Duration, check: impl Fn(&[String]) -> bool) -> Vec<String> {
        match self.pty.wait_for_screen(timeout, check) {
            Ok(screen) => screen,
            Err(screen) => self.fail(what, &screen),
        }
    }

    fn paste(&self, text: &str) {
        self.pty.send(format!("\x1b[200~{text}\x1b[201~").as_bytes());
        std::thread::sleep(Duration::from_millis(200));
    }

    /// One key press and release in win32-input-mode.
    fn key(&self, vk: u16, scan: u16, unit: u16, modifiers: u16) {
        self.pty
            .send(format!("\x1b[{vk};{scan};{unit};1;{modifiers};1_\x1b[{vk};{scan};{unit};0;{modifiers};1_").as_bytes());
        std::thread::sleep(Duration::from_millis(200));
    }

    fn enter(&self) {
        self.key(13, 28, 13, 0);
    }

    fn esc(&self) {
        self.key(0x1B, 1, 0x1B, 0);
    }

    fn ctrl(&self, letter: char) {
        const LEFT_CTRL_PRESSED: u16 = 0x0008;
        let vk = letter.to_ascii_uppercase() as u16;
        let scan = match letter {
            'c' => 46,
            'u' => 22,
            _ => 0,
        };
        self.key(vk, scan, vk - 0x40, LEFT_CTRL_PRESSED);
    }

    fn submit(&self, text: &str) {
        self.paste(text);
        self.enter();
    }
}

#[test]
fn a_hanging_plugin_reload_keeps_the_tui_live_and_esc_cancels_it() {
    if std::env::var(HELPER_ENV).is_ok() {
        return;
    }
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
    let (endpoint, served) = runtime.block_on(counting_provider());
    let sandbox = support::Sandbox::new();
    let scratch = tempfile::tempdir().unwrap();
    let pid_file = scratch.path().join("slow-fixture.pids");

    // No `--no-mcp`: the replacement engine must read the project `.mcp.json`.
    let command_line = format!(
        "\"{}\" --engine-arg=--api-key --engine-arg=sk-fixture-not-a-real-key --engine-arg=--endpoint --engine-arg={endpoint}",
        support::coda_exe().display()
    );
    let mut env: Vec<(&str, String)> = vec![
        ("CODA_HOME", sandbox.home.path().display().to_string()),
        // The user-scope `.mcp.json` otherwise resolves to the real ~/.coda.
        ("CODA_USER_MCP_DIR", sandbox.home.path().display().to_string()),
        ("CODA_DISABLE_PROJECT_MCP", String::new()),
    ];
    let removed = support::scrubbed_env_vars();
    for var in &removed {
        env.push((var.as_str(), String::new()));
    }
    let session = Session { pty: Pty::spawn(&command_line, &env, Some(sandbox.cwd.path()), COLS, ROWS) };

    session.wait("the front-end never became ready", Duration::from_secs(90), |screen| {
        screen.iter().any(|row| row.trim_start().starts_with("ready"))
    });

    // One exchange, so there is a saved session to restart on.
    session.submit("hello");
    session.wait("the first reply never arrived", Duration::from_secs(60), |screen| contains(screen, "FIXTURE-REPLY-1"));
    session.wait("the turn never finished", Duration::from_secs(30), |screen| {
        screen.iter().any(|row| row.trim_start().starts_with("ready"))
    });

    write_hanging_mcp_config(sandbox.cwd.path(), &pid_file);

    // ── The reload: the box appears and keeps animating ──────────────────────
    session.paste("/plugin reload");
    let pressed = Instant::now();
    session.enter();
    let first = session.wait("the reload progress box never appeared", Duration::from_secs(10), |screen| {
        contains(screen, "Reloading plugins:") && elapsed_label(screen).is_some()
    });
    let appeared = pressed.elapsed();
    eprintln!("progress box appeared {appeared:?} after Enter (screen-read latency included)");
    assert!(contains(&first, "Esc or Ctrl+C: cancel"), "no cancel hint:\n{}", first.join("\n"));

    let deadline = Instant::now() + Duration::from_secs(20);
    let pids = loop {
        if let Ok(text) = std::fs::read_to_string(&pid_file) {
            if let Ok(mcp_pid) = text.trim().parse::<u32>() {
                let engine_pid = conpty::parent_pid(mcp_pid).expect("the hanging MCP server is running");
                break [engine_pid, mcp_pid];
            }
        }
        if Instant::now() >= deadline {
            session.fail("the hanging MCP server never started (no pid file)", &session.pty.screen());
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let (engine_pid, mcp_pid) = (pids[0], pids[1]);
    eprintln!("replacement engine pid {engine_pid}, hanging MCP server pid {mcp_pid}");
    assert!(alive(engine_pid), "the replacement engine is not running");

    // ── The engine's own startup progress names the server it waits for ──────
    let named = session.wait("the box never showed the hanging MCP server", Duration::from_secs(20), |screen| {
        contains(screen, "loading plugins and MCP servers") && contains(screen, "slow-fixture")
    });
    eprintln!(
        "startup progress rows: {:?}",
        named.iter().filter(|row| row.contains("MCP")).map(|row| row.trim()).collect::<Vec<_>>()
    );

    let mut samples = Vec::new();
    for _ in 0..5 {
        let screen = session.pty.screen();
        if !contains(&screen, "Reloading plugins:") {
            session.fail("the progress box vanished while the engine still hangs", &screen);
        }
        samples.push((elapsed_label(&screen), spinner(&screen)));
        std::thread::sleep(Duration::from_millis(300));
    }
    eprintln!("samples (elapsed, spinner): {samples:?}");
    let elapsed: Vec<_> = samples.iter().filter_map(|(e, _)| e.clone()).collect();
    assert!(elapsed.len() == samples.len(), "an elapsed label was missing: {samples:?}");
    assert_ne!(elapsed.first(), elapsed.last(), "the elapsed time did not advance: {samples:?}");
    let mut glyphs: Vec<char> = samples.iter().filter_map(|(_, s)| *s).collect();
    glyphs.dedup();
    assert!(glyphs.len() >= 2, "the spinner did not move: {samples:?}");

    // ── A prompt meanwhile is refused, not run ───────────────────────────────
    session.submit("blocked");
    let refused = session.wait("no refusal notice for a prompt during the reload", Duration::from_secs(10), |screen| {
        contains(screen, "did not run")
    });
    assert!(contains(&refused, "Reloading plugins:"), "the box went away:\n{}", refused.join("\n"));
    assert!(!contains(&refused, "FIXTURE-REPLY-2"), "the refused prompt ran:\n{}", refused.join("\n"));

    // ── A resize redraws the box at the new size ─────────────────────────────
    session.pty.resize(100, 30);
    let resized = session.wait("the box was not redrawn after a resize", Duration::from_secs(10), |screen| {
        screen.len() == 30
            && screen.iter().all(|row| row.chars().count() <= 100)
            && contains(screen, "Reloading plugins:")
            && contains(screen, "Esc or Ctrl+C: cancel")
            && elapsed_label(screen).is_some()
    });
    assert!(alive(engine_pid), "the replacement engine ended on its own:\n{}", resized.join("\n"));

    // ── Esc cancels ──────────────────────────────────────────────────────────
    let pressed = Instant::now();
    session.esc();
    session.wait("Esc was not acknowledged", Duration::from_secs(3), |screen| {
        contains(screen, "Cancelling") || !contains(screen, "Reloading plugins:")
    });
    eprintln!("Esc acknowledged on screen {:?} after the key", pressed.elapsed());
    let cancelled = session.wait("the cancel never finished", Duration::from_secs(10), |screen| {
        contains(screen, "Nothing was changed") && !contains(screen, "Reloading plugins:") && !contains(screen, "Esc or Ctrl+C: cancel")
    });
    eprintln!("cancel finished {:?} after the key", pressed.elapsed());
    assert!(contains(&cancelled, "Cancelled reloading plugins"), "{}", cancelled.join("\n"));

    if !wait_gone(engine_pid, Duration::from_secs(5)) {
        session.fail(&format!("the replacement engine {engine_pid} is still running after the cancel"), &cancelled);
    }
    let mcp_gone = wait_gone(mcp_pid, Duration::from_secs(10));
    eprintln!("hanging MCP server {mcp_pid} gone after the cancel: {mcp_gone}");
    assert!(mcp_gone, "the replacement engine's MCP server {mcp_pid} outlived it");

    // ── The original engine still answers ────────────────────────────────────
    for _ in 0..3 {
        session.ctrl('u');
    }
    session.wait("the refused draft was not cleared", Duration::from_secs(5), |screen| !contains(screen, "blocked"));
    session.submit("again");
    session.wait("the original engine did not answer after the cancel", Duration::from_secs(60), |screen| {
        contains(screen, "FIXTURE-REPLY-2")
    });
    assert_eq!(served.load(Ordering::SeqCst), 2, "the provider served an unexpected number of turns");

    session.ctrl('c');
    session.ctrl('c');
    match session.pty.wait_exit(Duration::from_secs(30)) {
        Some(code) => eprintln!("coda exited with {code:#x}"),
        None => session.fail("coda did not exit on Ctrl+C Ctrl+C", &session.pty.screen()),
    }
    drop(runtime);
}
