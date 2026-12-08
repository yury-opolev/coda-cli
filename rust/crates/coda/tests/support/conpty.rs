//! A real Windows console host for tests: a pseudo console (ConPTY, what
//! Windows Terminal and VS Code use) with one process attached to it.
//!
//! The test reads the VT stream the console host emits — what a terminal
//! would display — and can read or write the console's physical cells
//! through a helper process attached to the same console, which is exactly
//! how a foreign program writing "outside the renderer" reaches the screen.
#![allow(dead_code)]

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows_sys::Win32::System::Console::{ClosePseudoConsole, CreatePseudoConsole, COORD, HPCON};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess, InitializeProcThreadAttributeList,
    TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject, EXTENDED_STARTUPINFO_PRESENT,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
    STARTF_USESTDHANDLES, STARTUPINFOEXW,
};

/// Environment variable selecting a helper mode of the test binary.
pub const HELPER_ENV: &str = "CODA_CONSOLE_HELPER";

const CREATE_UNICODE_ENVIRONMENT: u32 = 0x0000_0400;
/// The helper must own no console of its own before it attaches to one.
const DETACHED_PROCESS: u32 = 0x0000_0008;

/// Hosted processes are serialised: each test owns the console host it
/// creates, and parallel tests would otherwise race on inherited handles.
pub static SERIAL: Mutex<()> = Mutex::new(());

pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// The parent of process `pid`, while `pid` is running.
pub fn parent_pid(pid: u32) -> Option<u32> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    // SAFETY: a process snapshot walked with a correctly sized entry, then closed.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut found = None;
        let mut more = Process32FirstW(snapshot, &mut entry) != 0;
        while more {
            if entry.th32ProcessID == pid {
                found = Some(entry.th32ParentProcessID);
                break;
            }
            more = Process32NextW(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
        found
    }
}

/// One process running under its own pseudo console.
pub struct Pty {
    console: HPCON,
    process: HANDLE,
    thread: HANDLE,
    input: HANDLE,
    pub pid: u32,
    output: Arc<Mutex<Vec<u8>>>,
    _attributes: Vec<u8>,
}

// SAFETY: the raw handles are only used through `&self`/`&mut self` and the
// Win32 calls made with them are thread-safe.
unsafe impl Send for Pty {}

impl Pty {
    /// Starts `command_line` attached to a new `cols`×`rows` pseudo console,
    /// with `env` added to (or replacing entries of) this process's
    /// environment. An empty value removes the variable.
    pub fn spawn(command_line: &str, env: &[(&str, String)], cwd: Option<&Path>, cols: i16, rows: i16) -> Pty {
        // SAFETY: plain Win32 calls with owned, valid out-parameters; every
        // handle is closed in `Drop` or handed to the pseudo console.
        unsafe {
            let (mut in_read, mut in_write): (HANDLE, HANDLE) = (std::ptr::null_mut(), std::ptr::null_mut());
            let (mut out_read, mut out_write): (HANDLE, HANDLE) = (std::ptr::null_mut(), std::ptr::null_mut());
            assert_ne!(CreatePipe(&mut in_read, &mut in_write, std::ptr::null(), 0), 0);
            assert_ne!(CreatePipe(&mut out_read, &mut out_write, std::ptr::null(), 0), 0);
            let mut console: HPCON = 0;
            assert_eq!(
                CreatePseudoConsole(COORD { X: cols, Y: rows }, in_read, out_write, 0, &mut console),
                0,
                "CreatePseudoConsole failed"
            );
            // The pseudo console holds its own references.
            CloseHandle(in_read);
            CloseHandle(out_write);

            let mut size = 0usize;
            InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size);
            let mut attributes = vec![0u8; size];
            let list = attributes.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
            assert_ne!(InitializeProcThreadAttributeList(list, 1, 0, &mut size), 0);
            assert_ne!(
                UpdateProcThreadAttribute(
                    list,
                    0,
                    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                    console as *const _,
                    std::mem::size_of::<HPCON>(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                ),
                0
            );
            let mut startup: STARTUPINFOEXW = std::mem::zeroed();
            startup.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
            // Null standard handles: the child must talk to the pseudo
            // console, not inherit this test's redirected stdout.
            startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            startup.lpAttributeList = list;

            let mut command = wide(command_line);
            let overridden: Vec<&str> = env.iter().map(|(key, _)| *key).collect();
            let mut environment: Vec<u16> = std::env::vars()
                .filter(|(key, _)| !overridden.iter().any(|o| o.eq_ignore_ascii_case(key)))
                .chain(env.iter().filter(|(_, value)| !value.is_empty()).map(|(key, value)| (key.to_string(), value.clone())))
                .flat_map(|(key, value)| format!("{key}={value}").encode_utf16().chain(Some(0)).collect::<Vec<_>>())
                .collect();
            environment.push(0);
            let cwd = cwd.map(|dir| wide(&dir.display().to_string()));
            let mut process: PROCESS_INFORMATION = std::mem::zeroed();
            let created = CreateProcessW(
                std::ptr::null(),
                command.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
                environment.as_ptr() as *const _,
                cwd.as_ref().map_or(std::ptr::null(), |dir| dir.as_ptr()),
                &startup.StartupInfo,
                &mut process,
            );
            assert_ne!(created, 0, "could not start {command_line}: {}", std::io::Error::last_os_error());
            DeleteProcThreadAttributeList(list);

            let output = Arc::new(Mutex::new(Vec::<u8>::new()));
            let sink = Arc::clone(&output);
            let reader = out_read as usize;
            std::thread::spawn(move || {
                let mut buffer = [0u8; 8192];
                loop {
                    let mut count = 0u32;
                    if ReadFile(reader as HANDLE, buffer.as_mut_ptr(), buffer.len() as u32, &mut count, std::ptr::null_mut()) == 0
                        || count == 0
                    {
                        break;
                    }
                    sink.lock().unwrap().extend_from_slice(&buffer[..count as usize]);
                }
                CloseHandle(reader as HANDLE);
            });

            Pty {
                console,
                process: process.hProcess,
                thread: process.hThread,
                input: in_write,
                pid: process.dwProcessId,
                output,
                _attributes: attributes,
            }
        }
    }

    /// Writes terminal input (VT / win32-input-mode bytes) to the console.
    pub fn send(&self, bytes: &[u8]) {
        let mut written = 0u32;
        // SAFETY: valid pipe handle owned by `self`.
        unsafe { WriteFile(self.input, bytes.as_ptr(), bytes.len() as u32, &mut written, std::ptr::null_mut()) };
    }

    /// Resizes the pseudo console, as a terminal window resize would.
    pub fn resize(&self, cols: i16, rows: i16) {
        use windows_sys::Win32::System::Console::ResizePseudoConsole;
        // SAFETY: valid pseudo console handle owned by `self`.
        let result = unsafe { ResizePseudoConsole(self.console, COORD { X: cols, Y: rows }) };
        assert_eq!(result, 0, "ResizePseudoConsole failed: {result:#x}");
    }

    /// Everything the console host has emitted so far.
    pub fn output(&self) -> String {
        String::from_utf8_lossy(&self.output.lock().unwrap()).into_owned()
    }

    /// Waits until the emitted VT stream contains `needle`.
    pub fn wait_for_output(&self, needle: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.output().contains(needle) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        false
    }

    /// The exit code once the process has ended, waiting up to `timeout`.
    pub fn wait_exit(&self, timeout: Duration) -> Option<u32> {
        // SAFETY: valid process handle owned by `self`.
        unsafe {
            if WaitForSingleObject(self.process, timeout.as_millis() as u32) != 0 {
                return None;
            }
            let mut code = 0u32;
            GetExitCodeProcess(self.process, &mut code);
            Some(code)
        }
    }

    /// The console's visible rows, read cell by cell from the console host by
    /// a helper attached to this console.
    pub fn screen(&self) -> Vec<String> {
        if let Some(code) = self.wait_exit(Duration::ZERO) {
            panic!("the hosted process exited with {code:#x}; it wrote:\n{}", self.output());
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("screen.txt");
        run_helper(&format!("screen|{}|{}", self.pid, file.display()));
        let text = std::fs::read_to_string(&file).expect("the screen reader wrote the screen");
        text.split('\n').map(|row| row.trim_end().to_string()).collect()
    }

    /// Polls the physical screen until `check` holds.
    pub fn wait_for_screen(&self, timeout: Duration, check: impl Fn(&[String]) -> bool) -> Result<Vec<String>, Vec<String>> {
        let deadline = Instant::now() + timeout;
        loop {
            let screen = self.screen();
            if check(&screen) {
                return Ok(screen);
            }
            if Instant::now() >= deadline {
                return Err(screen);
            }
            std::thread::sleep(Duration::from_millis(150));
        }
    }

    /// Writes `text` straight into the console's cells at (`x`, `y`) from a
    /// foreign process, as a program sharing the console would.
    pub fn inject(&self, text: &str, x: i16, y: i16) {
        run_helper(&format!("inject|{}|{x}|{y}|{text}", self.pid));
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        // SAFETY: handles owned by `self`, closed exactly once.
        unsafe {
            if WaitForSingleObject(self.process, 0) != 0 {
                // The whole tree: an engine or shell the hosted process
                // started would otherwise outlive a hard-killed parent.
                let _ = std::process::Command::new("taskkill")
                    .args(["/F", "/T", "/PID", &self.pid.to_string()])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
                TerminateProcess(self.process, 1);
                WaitForSingleObject(self.process, 5_000);
            }
            CloseHandle(self.input);
            ClosePseudoConsole(self.console);
            CloseHandle(self.process);
            CloseHandle(self.thread);
        }
    }
}

/// Runs this test binary's console helper (see [`helper_main`]) without a
/// console of its own, and waits for it.
fn run_helper(mode: &str) {
    use std::os::windows::process::CommandExt;
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["console_helper", "--exact", "--nocapture", "--test-threads=1", "-q"])
        .env(HELPER_ENV, mode)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .creation_flags(DETACHED_PROCESS)
        .output()
        .expect("the console helper starts");
    assert!(status.status.success(), "console helper {mode:?} failed: {}", String::from_utf8_lossy(&status.stderr));
}

/// The helper side: `screen|<pid>|<file>` or `inject|<pid>|<x>|<y>|<text>`.
/// Attaches to the console of `<pid>` and reads or writes its active screen
/// buffer (the alternate screen when a full-screen program is running).
pub fn helper_main(mode: &str) {
    use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING};
    use windows_sys::Win32::System::Console::{
        AttachConsole, GetConsoleScreenBufferInfo, ReadConsoleOutputCharacterW, WriteConsoleOutputCharacterW,
        CONSOLE_SCREEN_BUFFER_INFO,
    };
    let parts: Vec<&str> = mode.splitn(5, '|').collect();
    let pid: u32 = parts[1].parse().unwrap();
    // SAFETY: plain console calls on handles this function opens.
    unsafe {
        // Attaching can fail transiently while the console host is still
        // settling a newly started client.
        let mut attempts = 0;
        while AttachConsole(pid) == 0 {
            attempts += 1;
            assert!(attempts < 100, "attach to {pid}: {}", std::io::Error::last_os_error());
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let name = wide("CONOUT$");
        let out = CreateFileW(
            name.as_ptr(),
            0x8000_0000 | 0x4000_0000,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        );
        assert!(!out.is_null() && out as isize != -1, "CONOUT$: {}", std::io::Error::last_os_error());
        match parts[0] {
            "screen" => {
                let mut info: CONSOLE_SCREEN_BUFFER_INFO = std::mem::zeroed();
                assert_ne!(GetConsoleScreenBufferInfo(out, &mut info), 0);
                let window = info.srWindow;
                let width = (window.Right - window.Left + 1) as u32;
                let mut rows = Vec::new();
                for y in window.Top..=window.Bottom {
                    let mut cells = vec![0u16; width as usize];
                    let mut read = 0u32;
                    ReadConsoleOutputCharacterW(out, cells.as_mut_ptr(), width, COORD { X: window.Left, Y: y }, &mut read);
                    rows.push(String::from_utf16_lossy(&cells[..read as usize]));
                }
                std::fs::write(parts[2], rows.join("\n")).unwrap();
            }
            "inject" => {
                let mut info: CONSOLE_SCREEN_BUFFER_INFO = std::mem::zeroed();
                assert_ne!(GetConsoleScreenBufferInfo(out, &mut info), 0);
                let x: i16 = info.srWindow.Left + parts[2].parse::<i16>().unwrap();
                let y: i16 = info.srWindow.Top + parts[3].parse::<i16>().unwrap();
                let text: Vec<u16> = parts[4].encode_utf16().collect();
                let mut written = 0u32;
                assert_ne!(
                    WriteConsoleOutputCharacterW(out, text.as_ptr(), text.len() as u32, COORD { X: x, Y: y }, &mut written),
                    0
                );
            }
            other => panic!("unknown helper mode {other}"),
        }
        CloseHandle(out);
    }
}
