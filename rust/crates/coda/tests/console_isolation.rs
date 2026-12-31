//! Shell commands must not share Coda's console on Windows.
//!
//! The incident: a nested PowerShell prompt (`'deploy' | pwsh -File x.ps1`
//! with `Read-Host`) painted itself across the TUI's composer. The command's
//! standard streams were redirected, but the shell still inherited the
//! console, so anything that talked to the console directly — a host's
//! prompt, `echo > CON`, a program opening `CONOUT$` — wrote straight onto
//! the screen behind the renderer's back.
//!
//! Every test here runs the real code under a real console host (ConPTY) and
//! checks what reached that console: the VT stream it emits, its physical
//! cells, and which processes are attached to it. The probe is this test
//! binary itself (`console_helper` with `CODA_CONSOLE_HELPER=probe`), so the
//! evidence is a direct `CONOUT$`/`CONIN$` access attempt, not an assertion
//! about creation flags.
#![cfg(windows)]

coda_test_home::guard!();

#[path = "support/conpty.rs"]
mod conpty;
mod support;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use conpty::{Pty, HELPER_ENV, SERIAL};

/// Selects a child role of this test binary: `agent|<report>` or
/// `serve|<report>`.
const CHILD_ENV: &str = "CODA_CONSOLE_CHILD";

/// Written to the console by the probe and by `cmd`; must never be seen.
const CONOUT_MARKER: &str = "LEAKED-CONOUT-MARKER";
const CMD_MARKER: &str = "LEAKED-CMD-MARKER";
/// The nested `Read-Host` prompt of the incident's command shape.
const PROMPT_MARKER: &str = "READHOST-PROMPT-MARKER";

const COLS: i16 = 120;
const ROWS: i16 = 40;

fn exe() -> PathBuf {
    std::env::current_exe().unwrap()
}

fn child_command_line(test: &str) -> String {
    format!("\"{}\" {test} --exact --nocapture --test-threads=1 -q", exe().display())
}

fn child_spec(role: &str) -> Option<String> {
    std::env::var(CHILD_ENV).ok()?.strip_prefix(&format!("{role}|")).map(str::to_owned)
}

fn lock() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

// ── The probe ────────────────────────────────────────────────────────────────

/// Not a test of its own: the console helper and probe entry point.
#[test]
fn console_helper() {
    match std::env::var(HELPER_ENV).as_deref() {
        Ok("probe") => probe(),
        Ok(mode) => conpty::helper_main(mode),
        Err(_) => {}
    }
}

/// Reports which console this process can reach, and tries to use it.
fn probe() {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Storage::FileSystem::{CreateFileW, WriteFile, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING};
    use windows_sys::Win32::System::Console::{GetConsoleProcessList, GetConsoleWindow};
    use windows_sys::Win32::UI::WindowsAndMessaging::IsWindowVisible;

    println!("PROBE-STDOUT-OK");
    eprintln!("PROBE-STDERR-OK");
    // SAFETY: plain console queries and a device open on handles closed here.
    unsafe {
        let mut pids = [0u32; 64];
        let count = GetConsoleProcessList(pids.as_mut_ptr(), pids.len() as u32) as usize;
        let list: Vec<String> = pids[..count.min(pids.len())].iter().map(u32::to_string).collect();
        println!("probe-console-pids=[{}]", list.join(","));
        let window = GetConsoleWindow();
        let visible = !window.is_null() && IsWindowVisible(window) != 0;
        println!("probe-console-window={} visible={visible}", !window.is_null());
        for device in ["CONOUT$", "CONIN$"] {
            let name = conpty::wide(device);
            let handle = CreateFileW(
                name.as_ptr(),
                0x8000_0000 | 0x4000_0000,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            );
            if handle.is_null() || handle as isize == -1 {
                println!("probe-{device}=unavailable");
                continue;
            }
            println!("probe-{device}=opened");
            if device == "CONOUT$" {
                let text = format!("\r\n{CONOUT_MARKER}\r\n");
                let mut written = 0u32;
                WriteFile(handle, text.as_ptr(), text.len() as u32, &mut written, std::ptr::null_mut());
            }
            CloseHandle(handle);
        }
    }
}

/// The command under test: the probe as a nested child, an ordinary nested
/// console program writing to `CON`, and the incident's shape — a nested
/// PowerShell `Read-Host` fed an explicit piped answer.
fn fixture_command(dir: &Path) -> String {
    let script = dir.join("confirm.ps1");
    std::fs::write(
        &script,
        format!("$answer = Read-Host '{PROMPT_MARKER}: type deploy to continue'\r\n\"readhost-answer=[$answer]\"\r\n"),
    )
    .unwrap();
    let pwsh = if which("pwsh.exe") { "pwsh" } else { "powershell" };
    // The markers are assembled at run time so that the command line itself,
    // which a front-end may echo, never contains them.
    let (head, tail) = CMD_MARKER.split_at(7);
    format!(
        "$env:{HELPER_ENV}='probe'; & '{exe}' console_helper --exact --nocapture --test-threads=1 -q; \
         Remove-Item Env:{HELPER_ENV}; \
         $marker = '{head}' + '{tail}'; cmd /c \"echo $marker> CON\"; \
         'deploy' | {pwsh} -NoProfile -File '{script}'",
        exe = exe().display(),
        script = script.display(),
    )
}

fn which(program: &str) -> bool {
    std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
        .unwrap_or(false)
}

/// Consoles the probe reported being attached to, one list per probe run.
fn probe_consoles(text: &str) -> Vec<Vec<u32>> {
    text.lines()
        .filter_map(|line| line.trim().strip_prefix("probe-console-pids=["))
        .map(|rest| rest.trim_end_matches(']').split(',').filter_map(|pid| pid.trim().parse().ok()).collect())
        .collect()
}

/// What every captured fixture run must show: the probe's streams arrived
/// through the pipes, and the console it reached is not `hosts`'s.
fn assert_isolated_run(label: &str, captured: &str, hosts: &[u32]) {
    assert!(captured.contains("PROBE-STDOUT-OK"), "{label}: stdout was not captured:\n{captured}");
    assert!(captured.contains("PROBE-STDERR-OK"), "{label}: stderr was not captured:\n{captured}");
    let consoles = probe_consoles(captured);
    assert_eq!(consoles.len(), 1, "{label}: the probe did not run:\n{captured}");
    for host in hosts {
        assert!(
            !consoles[0].contains(host),
            "{label}: the shell's children share the hosting console (process {host} is attached to it):\n{captured}"
        );
    }
    assert!(
        !captured.contains("visible=true"),
        "{label}: a visible console window was created:\n{captured}"
    );
}

/// Nothing a shell child wrote to a console may reach the hosting one.
fn assert_console_clean(label: &str, pty: &Pty, screen: &[String]) {
    let stream = pty.output();
    let shown = screen.join("\n");
    for marker in [CONOUT_MARKER, CMD_MARKER, PROMPT_MARKER] {
        assert!(!stream.contains(marker), "{label}: {marker} reached the console host's output:\n{stream}");
        assert!(!shown.contains(marker), "{label}: {marker} is on the console screen:\n{shown}");
    }
}

// ── Inline and managed `run_command` ─────────────────────────────────────────

/// Child: runs the fixture through `run_command` inline (no task manager) and
/// as a managed task, then holds the console open until the host has read it.
#[test]
fn agent_child() {
    use coda_agent::tasks::TaskManager;
    use coda_agent::tool::{Tool, ToolContext, ToolContextServiceExt};
    use coda_agent::tools::RunCommandTool;

    let Some(report) = child_spec("agent") else { return };
    let report = PathBuf::from(report);
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let command = fixture_command(dir.path());
        let cwd = dir.path().display().to_string();

        let inline = RunCommandTool
            .execute(&serde_json::json!({ "command": command }), &ToolContext::new(&cwd), Default::default())
            .await;

        let manager = TaskManager::new("console-isolation", Some(dir.path().join("logs")), 64 * 1024, 32);
        let context = ToolContext::new(&cwd).with_main_context().with_task_manager(std::sync::Arc::clone(&manager));
        let handed = RunCommandTool
            .execute(&serde_json::json!({ "command": command, "waitSeconds": 0 }), &context, Default::default())
            .await;
        let (id, _) = handed.running_task_handle().expect("a managed shell task");
        let task = manager.find_task(id).expect("registered");
        tokio::time::timeout(Duration::from_secs(90), task.wait_for_completion())
            .await
            .expect("the managed task finishes");
        let managed = task.take_tool_output().unwrap_or_default();

        std::fs::write(
            &report,
            format!(
                "own-pid={}\n=== inline error={}\n{}\n=== managed\n{}\n",
                std::process::id(),
                inline.is_error,
                inline.content,
                managed
            ),
        )
        .unwrap();
    });
    hold_until_released(&report);
}

/// Keeps this process — and so the console — alive until the host has read
/// the screen, so the physical cells can still be inspected.
fn hold_until_released(report: &Path) {
    let release = report.with_extension("release");
    let deadline = Instant::now() + Duration::from_secs(120);
    while !release.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_for_file(pty: &Pty, path: &Path, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(text) = std::fs::read_to_string(path) {
            if !text.is_empty() {
                return text;
            }
        }
        if let Some(code) = pty.wait_exit(Duration::ZERO) {
            panic!("the hosted child exited with {code:#x} before writing {}:\n{}", path.display(), pty.output());
        }
        assert!(Instant::now() < deadline, "{} was never written", path.display());
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn section<'a>(report: &'a str, start: &str, end: Option<&str>) -> &'a str {
    let from = report.find(start).unwrap_or_else(|| panic!("no {start} in report:\n{report}"));
    let rest = &report[from..];
    match end.and_then(|e| rest.find(e)) {
        Some(to) => &rest[..to],
        None => rest,
    }
}

#[test]
fn inline_and_managed_shell_commands_cannot_reach_the_hosting_console() {
    if std::env::var(CHILD_ENV).is_ok() {
        return;
    }
    let _serial = lock();
    let dir = tempfile::tempdir().unwrap();
    let report_path = dir.path().join("agent.txt");
    let pty = Pty::spawn(
        &child_command_line("agent_child"),
        &[(CHILD_ENV, format!("agent|{}", report_path.display()))],
        None,
        COLS,
        ROWS,
    );
    let report = wait_for_file(&pty, &report_path, Duration::from_secs(180));
    let screen = pty.screen();
    std::fs::write(report_path.with_extension("release"), "").unwrap();
    assert_eq!(pty.wait_exit(Duration::from_secs(30)), Some(0), "the hosted child failed:\n{}", pty.output());

    eprintln!("--- agent report ---\n{report}");
    let host: u32 = report.lines().next().and_then(|l| l.strip_prefix("own-pid=")).unwrap().parse().unwrap();
    let inline = section(&report, "=== inline", Some("=== managed"));
    let managed = section(&report, "=== managed", None);
    assert_console_clean("run_command", &pty, &screen);
    assert_isolated_run("inline run_command", inline, &[host]);
    assert_isolated_run("managed run_command", managed, &[host]);
}

// ── Direct `coda serve` ──────────────────────────────────────────────────────

fn tool_use_turn(command: &str) -> String {
    use support::{message_start, sse_event};
    use serde_json::json;
    message_start()
        + &sse_event(
            "content_block_start",
            json!({ "type": "content_block_start", "index": 0,
                    "content_block": { "type": "tool_use", "id": "toolu_fixture", "name": "run_command", "input": {} } }),
        )
        + &sse_event(
            "content_block_delta",
            json!({ "type": "content_block_delta", "index": 0,
                    "delta": { "type": "input_json_delta", "partial_json": json!({ "command": command }).to_string() } }),
        )
        + &sse_event("content_block_stop", json!({ "type": "content_block_stop", "index": 0 }))
        + &sse_event(
            "message_delta",
            json!({ "type": "message_delta", "delta": { "stop_reason": "tool_use" }, "usage": { "output_tokens": 5 } }),
        )
        + &sse_event("message_stop", json!({ "type": "message_stop" }))
}

/// A loopback Anthropic-style provider: a `run_command` call first, a plain
/// answer once the tool result comes back. Records every request body.
async fn tool_provider(command: String) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorder = std::sync::Arc::clone(&requests);
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else { return };
            let body = support::read_one_request(&mut socket).await;
            let turn = if body.contains("tool_result") {
                Some(support::text_turn("The fixture ran."))
            } else if body.contains("\"messages\"") {
                Some(tool_use_turn(&command))
            } else {
                None
            };
            recorder.lock().unwrap().push(body);
            let response = match turn {
                Some(turn) => format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{turn}"
                ),
                None => "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_owned(),
            };
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    });
    (format!("http://127.0.0.1:{port}"), requests)
}

/// Splits the engine's entire stdout into frames, failing on any byte that
/// is not part of a well-formed `Content-Length` frame carrying JSON.
fn decode_every_frame(raw: &[u8]) -> Result<Vec<serde_json::Value>, String> {
    let mut frames = Vec::new();
    let mut rest = raw;
    while !rest.is_empty() {
        let header_end = rest
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or_else(|| format!("stray bytes after {} frames: {:?}", frames.len(), String::from_utf8_lossy(rest)))?;
        let header = std::str::from_utf8(&rest[..header_end]).map_err(|_| "a header is not UTF-8".to_owned())?;
        let length: usize = header
            .strip_prefix("Content-Length: ")
            .and_then(|n| n.parse().ok())
            .ok_or_else(|| format!("not a frame header after {} frames: {header:?}", frames.len()))?;
        let body = rest
            .get(header_end + 4..header_end + 4 + length)
            .ok_or_else(|| "a truncated frame".to_owned())?;
        frames.push(serde_json::from_slice(body).map_err(|e| format!("a frame is not JSON: {e}"))?);
        rest = &rest[header_end + 4 + length..];
    }
    Ok(frames)
}

/// Child: launches `coda serve` itself — inheriting this console, with no
/// help from `coda-client` — runs the fixture through a mocked model turn,
/// then makes one more request.
#[test]
fn serve_child() {
    let Some(report) = child_spec("serve") else { return };
    let report = PathBuf::from(report);
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let text = runtime.block_on(drive_serve());
    std::fs::write(&report, text).unwrap();
    hold_until_released(&report);
}

async fn drive_serve() -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let sandbox = support::Sandbox::new();
    let (endpoint, requests) = tool_provider(fixture_command(sandbox.cwd.path())).await;

    let mut command = tokio::process::Command::new(support::coda_exe());
    command
        .args(["serve", "--no-mcp", "--yolo", "--api-key", "sk-fixture-not-a-real-key", "--endpoint", &endpoint])
        .current_dir(sandbox.cwd.path())
        .env("CODA_HOME", sandbox.home.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    for var in support::scrubbed_env_vars() {
        command.env_remove(var);
    }
    let mut engine = command.spawn().expect("coda serve starts");
    let engine_pid = engine.id().unwrap_or_default();
    let mut stdin = engine.stdin.take().unwrap();
    let mut stdout = engine.stdout.take().unwrap();

    let mut raw = Vec::new();
    let mut decoder = coda_proto::FrameDecoder::new();
    let mut responses = std::collections::HashMap::new();
    let send = |id: u64, method: &str, params: serde_json::Value| {
        let body = serde_json::json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        coda_proto::encode_frame(&serde_json::to_vec(&body).unwrap())
    };

    let steps: [(u64, &str, serde_json::Value); 3] = [
        (1, "initialize", serde_json::to_value(coda_proto::messages::InitializeParams::new("console-isolation")).unwrap()),
        (2, "session/prompt", serde_json::to_value(coda_proto::messages::PromptParams::text("Run the fixture.")).unwrap()),
        (3, "session/getState", serde_json::json!({})),
    ];
    for (id, method, params) in steps {
        stdin.write_all(&send(id, method, params)).await.unwrap();
        stdin.flush().await.unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        while !responses.contains_key(&id) {
            let mut chunk = [0u8; 8192];
            let read = tokio::time::timeout_at(deadline, stdout.read(&mut chunk))
                .await
                .unwrap_or_else(|_| panic!("no response to {method}"))
                .unwrap();
            assert!(read > 0, "the engine closed stdout during {method}");
            raw.extend_from_slice(&chunk[..read]);
            decoder.feed(&chunk[..read]);
            while let Some(frame) = decoder.next_frame().expect("the engine's stdout stays framed") {
                let value: serde_json::Value = serde_json::from_slice(&frame).expect("JSON frame");
                if value.get("method").is_some() && value.get("id").is_some() {
                    // A server request this client does not serve.
                    let reply = serde_json::json!({ "jsonrpc": "2.0", "id": value["id"],
                        "error": { "code": -32601, "message": "not in this test" } });
                    stdin.write_all(&coda_proto::encode_frame(&serde_json::to_vec(&reply).unwrap())).await.unwrap();
                } else if let Some(id) = value.get("id").and_then(|v| v.as_u64()) {
                    responses.insert(id, value);
                }
            }
        }
    }
    drop(stdin);
    let _ = tokio::time::timeout(Duration::from_secs(30), async {
        let mut rest = Vec::new();
        let _ = stdout.read_to_end(&mut rest).await;
        raw.extend_from_slice(&rest);
        let _ = engine.wait().await;
    })
    .await;

    let frames = decode_every_frame(&raw);
    let tool_result = requests.lock().unwrap().iter().find(|b| b.contains("tool_result")).cloned().unwrap_or_default();
    let tool_result: serde_json::Value = serde_json::from_str(&tool_result).unwrap_or_default();
    let captured = tool_result["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
        .filter(|block| block["type"] == "tool_result")
        .map(|block| match &block["content"] {
            serde_json::Value::String(s) => s.clone(),
            other => other.to_string().replace("\\n", "\n").replace("\\r", "\r"),
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "own-pid={}\nengine-pid={engine_pid}\nframes={}\nprompt-ok={}\nstate-ok={}\n=== captured\n{captured}\n",
        std::process::id(),
        match &frames {
            Ok(frames) => format!("ok {}", frames.len()),
            Err(error) => format!("broken: {error}"),
        },
        responses.get(&2).is_some_and(|r| r.get("result").is_some()),
        responses.get(&3).is_some_and(|r| r.get("result").is_some()),
    )
}

#[test]
fn a_directly_launched_engine_keeps_shell_children_off_its_console() {
    if std::env::var(CHILD_ENV).is_ok() {
        return;
    }
    let _serial = lock();
    let dir = tempfile::tempdir().unwrap();
    let report_path = dir.path().join("serve.txt");
    let pty = Pty::spawn(
        &child_command_line("serve_child"),
        &[(CHILD_ENV, format!("serve|{}", report_path.display()))],
        None,
        COLS,
        ROWS,
    );
    let report = wait_for_file(&pty, &report_path, Duration::from_secs(240));
    let screen = pty.screen();
    std::fs::write(report_path.with_extension("release"), "").unwrap();
    assert_eq!(pty.wait_exit(Duration::from_secs(30)), Some(0), "the hosted child failed:\n{}", pty.output());

    eprintln!("--- serve report ---\n{report}");
    let field = |name: &str| {
        report.lines().find_map(|l| l.strip_prefix(&format!("{name}="))).unwrap_or_default().to_owned()
    };
    assert!(field("frames").starts_with("ok "), "the engine's stdout carried non-protocol bytes: {}", field("frames"));
    assert_eq!(field("prompt-ok"), "true", "the prompt did not complete");
    assert_eq!(field("state-ok"), "true", "a request after the shell fixture failed");
    let hosts: Vec<u32> = [field("own-pid"), field("engine-pid")].iter().map(|p| p.parse().unwrap()).collect();
    assert_console_clean("coda serve", &pty, &screen);
    assert_isolated_run("coda serve run_command", section(&report, "=== captured", None), &hosts);
}

// ── The interactive front-end ────────────────────────────────────────────────

/// The real `coda` front-end in a sandbox, under a console host. It starts
/// its own engine through `coda-client`, as an installed `coda` does.
struct Tui {
    pty: Pty,
    _sandbox: support::Sandbox,
    _runtime: tokio::runtime::Runtime,
}

fn tui() -> Tui {
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
    let sandbox = support::Sandbox::new();
    let (endpoint, _) = runtime.block_on(tool_provider("Write-Output unused".into()));
    let command_line = format!(
        "\"{}\" --engine-arg=--no-mcp --engine-arg=--api-key --engine-arg=sk-fixture-not-a-real-key \
         --engine-arg=--endpoint --engine-arg={endpoint}",
        support::coda_exe().display()
    );
    let removed = support::scrubbed_env_vars();
    let mut env: Vec<(&str, String)> = vec![("CODA_HOME", sandbox.home.path().display().to_string())];
    for var in &removed {
        env.push((var.as_str(), String::new()));
    }
    let pty = Pty::spawn(&command_line, &env, Some(sandbox.cwd.path()), COLS, ROWS);
    Tui { pty, _sandbox: sandbox, _runtime: runtime }
}


impl Tui {
    fn wait_until_ready(&self) -> Vec<String> {
        self.pty
            .wait_for_screen(Duration::from_secs(60), |screen| screen.iter().any(|row| row.trim_start().starts_with("ready")))
            .unwrap_or_else(|screen| panic!("the front-end never became ready:\n{}", screen.join("\n")))
    }

    /// A paste, framed the way Windows Terminal frames one.
    fn paste(&self, text: &str) {
        self.pty.send(format!("\x1b[200~{text}\x1b[201~").as_bytes());
        std::thread::sleep(Duration::from_millis(200));
    }

    /// One key press and release in win32-input-mode
    /// (`ESC [ Vk ; Sc ; Uc ; Kd ; Cs ; Rc _`).
    fn key(&self, vk: u16, scan: u16, unit: u16, modifiers: u16) {
        self.pty.send(format!("\x1b[{vk};{scan};{unit};1;{modifiers};1_\x1b[{vk};{scan};{unit};0;{modifiers};1_").as_bytes());
        std::thread::sleep(Duration::from_millis(200));
    }

    fn enter(&self) {
        self.key(13, 28, 13, 0);
    }

    fn ctrl_l(&self) {
        const LEFT_CTRL_PRESSED: u16 = 0x0008;
        self.key(0x4C, 38, 0x0C, LEFT_CTRL_PRESSED);
    }

    /// The screen once it has stopped changing.
    fn settled_screen(&self) -> Vec<String> {
        let mut previous = self.pty.screen();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            std::thread::sleep(Duration::from_millis(400));
            let current = self.pty.screen();
            if current == previous || Instant::now() >= deadline {
                return current;
            }
            previous = current;
        }
    }
}

fn occurrences(screen: &[String], needle: &str) -> usize {
    screen.iter().map(|row| row.matches(needle).count()).sum()
}

#[test]
fn the_local_shell_escape_cannot_reach_the_terminal() {
    if std::env::var(CHILD_ENV).is_ok() {
        return;
    }
    let _serial = lock();
    let tui = tui();
    tui.wait_until_ready();
    let dir = tempfile::tempdir().unwrap();

    tui.paste(&format!("!{}", fixture_command(dir.path())));
    tui.enter();
    // Typed while the command is still running: it belongs to the composer,
    // exactly once, and is never handed to the shell.
    tui.paste("typed-while-running");

    let screen = tui
        .pty
        .wait_for_screen(Duration::from_secs(90), |screen| occurrences(screen, "readhost-answer=[deploy]") > 0)
        .unwrap_or_else(|screen| panic!("the `!` command never reported:\n{}", screen.join("\n")));
    let screen = {
        drop(screen);
        tui.settled_screen()
    };
    let shown = screen.join("\n");
    eprintln!("--- `!` screen ---\n{shown}");
    assert_console_clean("`!` shell escape", &tui.pty, &screen);
    assert_isolated_run("`!` shell escape", &shown, &[tui.pty.pid]);
    assert_eq!(occurrences(&screen, "typed-while-running"), 1, "the draft typed during the command:\n{shown}");
}

#[test]
fn ctrl_l_repaints_every_physical_cell_and_keeps_the_draft() {
    if std::env::var(CHILD_ENV).is_ok() {
        return;
    }
    let _serial = lock();
    let tui = tui();
    tui.wait_until_ready();
    tui.paste("a draft that must survive");
    let clean = tui.settled_screen();
    let composer_row = clean.iter().position(|row| row.contains("a draft that must survive")).expect("the draft is shown");

    // A foreign program writing to the shared console: over blank transcript
    // cells and right across the composer, behind the renderer's back.
    tui.pty.inject("INJECTED-DEBRIS-ONE", 40, 20);
    tui.pty.inject("INJECTED-DEBRIS-TWO", 60, composer_row as i16);
    let dirty = tui.pty.screen();
    assert_eq!(occurrences(&dirty, "INJECTED-DEBRIS"), 2, "the injection did not land:\n{}", dirty.join("\n"));

    tui.ctrl_l();
    match tui.pty.wait_for_screen(Duration::from_secs(10), |screen| screen == clean.as_slice()) {
        Ok(_) => {}
        Err(after) => panic!(
            "Ctrl+L left the physical screen different from a clean frame.\n--- clean ---\n{}\n--- after Ctrl+L ---\n{}",
            clean.join("\n"),
            after.join("\n")
        ),
    }
}