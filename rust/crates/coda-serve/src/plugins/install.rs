//! Installing plugins from git, receipts, and content hashes.
//!
//! A git install checks the repository out into `~/.coda/plugins/<name>/`
//! and records where it came from in `.coda-plugin.json`:
//! `{ source: "git", url, ref, commit, installedAt, contentHash }`.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{mpsc, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// The receipt file name inside an installed plugin.
pub const RECEIPT_FILE: &str = ".coda-plugin.json";

/// `true` for strings that name a git repository rather than a local path.
pub fn looks_like_git_url(source: &str) -> bool {
    let s = source.trim();
    ["https://", "http://", "git@", "ssh://", "git://", "file://"]
        .iter()
        .any(|p| s.starts_with(p))
        || s.split('#').next().is_some_and(|u| u.ends_with(".git"))
}

/// `true` for a GitHub `owner/repo` shorthand: exactly one `/`, two valid
/// names and no scheme. Purely syntactic: whether a directory of that name
/// exists in the working directory does not matter.
pub fn is_github_shorthand(source: &str) -> bool {
    let s = source.trim();
    let Some((owner, repo)) = s.split_once('/') else {
        return false;
    };
    let valid = |part: &str| super::manifest::is_valid_name(part) && !part.starts_with('.');
    valid(owner) && valid(repo)
}

/// The clone URL for a GitHub `owner/repo` shorthand.
pub fn github_url(shorthand: &str) -> String {
    format!("https://github.com/{}.git", shorthand.trim())
}

/// Splits `url#ref` into the URL and the optional ref.
pub fn split_ref(source: &str) -> (String, Option<String>) {
    match source.rsplit_once('#') {
        Some((url, r)) if !r.is_empty() && !url.is_empty() => (url.to_owned(), Some(r.to_owned())),
        _ => (source.to_owned(), None),
    }
}

/// Overrides the git timeout (seconds).
pub const GIT_TIMEOUT_ENV: &str = "CODA_GIT_TIMEOUT_SECS";
const DEFAULT_GIT_TIMEOUT: Duration = Duration::from_secs(300);

fn parse_timeout(value: Option<&str>) -> Duration {
    value
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_GIT_TIMEOUT)
}

fn git_timeout() -> Duration {
    parse_timeout(std::env::var(GIT_TIMEOUT_ENV).ok().as_deref())
}

/// Runs `git` with `args` (in `dir` when given); stdout on success.
///
/// Git never prompts: stdin is closed, terminal and credential-manager
/// prompts are off, ssh runs in batch mode (unless the user configured
/// their own ssh command). Only the `https`, `http`, `ssh`, `git` and `file`
/// transports are allowed (`protocol.allow=never` plus an allow-list, and
/// `GIT_PROTOCOL_FROM_USER=0`), so `ext::`, `fd::` and other transport
/// helpers are refused. Local paths reach git only from local catalogs (see
/// [`super::catalog`]). A command that runs longer than [`GIT_TIMEOUT_ENV`]
/// seconds (default 300) is killed.
pub fn git(dir: Option<&Path>, args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new("git");
    cmd.args([
        "-c",
        "credential.interactive=never",
        "-c",
        "protocol.allow=never",
        "-c",
        "protocol.https.allow=always",
        "-c",
        "protocol.http.allow=always",
        "-c",
        "protocol.ssh.allow=always",
        "-c",
        "protocol.git.allow=always",
        "-c",
        "protocol.file.allow=always",
        "-c",
        "protocol.ext.allow=never",
    ]);
    if let Some(d) = dir {
        cmd.arg("-C").arg(d);
    }
    cmd.args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .env("GIT_PROTOCOL_FROM_USER", "0");
    if wants_batch_ssh(|k| std::env::var_os(k).is_some(), configured_ssh_command) {
        cmd.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
    }
    let timeout = git_timeout();
    let out = run_with_deadline(&mut cmd, timeout).map_err(|e| match e {
        RunError::Spawn(e) => format!("cannot run git: {e}"),
        RunError::Wait(e) => format!("git {} failed: {e}", args.join(" ")),
        RunError::TimedOut => format!(
            "git {} timed out after {} s",
            args.join(" "),
            timeout.as_secs()
        ),
    })?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    } else {
        Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// Batch-mode ssh is forced only when the user configured no ssh command of
/// their own (`GIT_SSH_COMMAND`, `GIT_SSH` or `core.sshCommand`), which
/// would otherwise be overridden.
fn wants_batch_ssh(env_set: impl Fn(&str) -> bool, configured: impl FnOnce() -> bool) -> bool {
    !env_set("GIT_SSH_COMMAND") && !env_set("GIT_SSH") && !configured()
}

/// Whether git's configuration sets `core.sshCommand`; asked once per
/// process. A failing query counts as "not set".
fn configured_ssh_command() -> bool {
    static CONFIGURED: OnceLock<bool> = OnceLock::new();
    *CONFIGURED.get_or_init(|| {
        let mut cmd = Command::new("git");
        cmd.args(["config", "--get", "core.sshCommand"])
            .env("GIT_TERMINAL_PROMPT", "0");
        run_with_deadline(&mut cmd, Duration::from_secs(10))
            .map(|out| out.status.success() && !out.stdout.trim_ascii().is_empty())
            .unwrap_or(false)
    })
}

#[derive(Debug)]
enum RunError {
    Spawn(std::io::Error),
    Wait(std::io::Error),
    TimedOut,
}

/// Runs `cmd` with stdin closed and stdout/stderr captured, killing it when
/// it outlives `timeout`.
fn run_with_deadline(cmd: &mut Command, timeout: Duration) -> Result<Output, RunError> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(RunError::Spawn)?;
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            let Some(mut p) = pipe else {
                return;
            };
            let mut chunk = [0u8; 8192];
            loop {
                match p.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.send(chunk[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        rx
    };
    let stdout = drain(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let stderr = drain(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                // The readers are not joined: a grandchild may still hold the
                // pipes open, and waiting for it would defeat the timeout.
                return Err(RunError::TimedOut);
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => {
                let _ = child.kill();
                return Err(RunError::Wait(e));
            }
        }
    };
    // A short grace so output written just before a late exit is not lost.
    let deadline = deadline.max(Instant::now() + Duration::from_millis(250));
    Ok(Output {
        status,
        stdout: collect_until(&stdout, deadline),
        stderr: collect_until(&stderr, deadline),
    })
}

/// Everything a reader sends until its pipe closes or `deadline` passes. A
/// grandchild may keep the pipe open after the child exits; then only what
/// arrived in time is returned, rather than waiting for the grandchild.
fn collect_until(rx: &mpsc::Receiver<Vec<u8>>, deadline: Instant) -> Vec<u8> {
    let mut buf = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining) {
            Ok(chunk) => buf.extend_from_slice(&chunk),
            Err(mpsc::RecvTimeoutError::Disconnected) => return buf,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                buf.extend(rx.try_iter().flatten());
                return buf;
            }
        }
    }
}

/// Refuses URLs git would read as options (`--upload-pack=…`).
fn check_arg(kind: &str, value: &str) -> Result<(), String> {
    if value.is_empty() || value.starts_with('-') {
        return Err(format!("invalid git {kind}: '{value}'"));
    }
    Ok(())
}

/// Checks a branch, tag or commit name: non-empty, no leading `-`, no
/// whitespace or control characters, none of `: ^ ~ ? * [ \`, no `..`, no
/// `@{`, and not ending in `.lock` or `/`. Applied to marketplace refs,
/// catalog refs, receipt refs and `url#ref` sources.
pub fn check_ref(r: &str) -> Result<(), String> {
    let why = if r.is_empty() {
        Some("it is empty")
    } else if r.starts_with('-') {
        Some("it starts with '-'")
    } else if r.chars().any(|c| c.is_whitespace() || c.is_control()) {
        Some("it contains whitespace or control characters")
    } else if r.contains([':', '^', '~', '?', '*', '[', '\\']) {
        Some("it contains one of : ^ ~ ? * [ \\")
    } else if r.contains("..") {
        Some("it contains '..'")
    } else if r.contains("@{") {
        Some("it contains '@{'")
    } else if r.ends_with(".lock") || r.ends_with('/') {
        Some("it ends with '.lock' or '/'")
    } else {
        None
    };
    match why {
        Some(why) => Err(format!("invalid git ref '{}': {why}", r.escape_debug())),
        None => Ok(()),
    }
}

/// `true` when `dir` is the top level of its own git checkout. Never act on
/// a directory that is merely *inside* some other repository: `reset --hard`
/// there would rewrite the enclosing workspace.
pub fn is_own_checkout(dir: &Path) -> bool {
    dir.join(".git").exists()
        && git(Some(dir), &["rev-parse", "--show-toplevel"])
            .map(|top| super::canonical(Path::new(&top)) == super::canonical(dir))
            .unwrap_or(false)
}

/// Clones `url` (at `git_ref` when given) into `dest`, shallowly.
pub fn clone(url: &str, git_ref: Option<&str>, dest: &Path) -> Result<(), String> {
    check_arg("URL", url)?;
    if let Some(r) = git_ref {
        check_ref(r)?;
    }
    let dest_s = dest.to_string_lossy().into_owned();
    let mut args = vec!["clone", "--depth", "1", "--quiet"];
    if let Some(r) = git_ref {
        args.extend(["--branch", r]);
    }
    args.extend(["--", url, dest_s.as_str()]);
    git(None, &args).map(|_| ())
}

/// `true` for a full 40-hex-digit commit hash.
pub fn is_full_sha(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Checks a repository out into `dest`: the pinned commit `sha` when given
/// (it wins over `git_ref`), else `git_ref` (or the default branch),
/// shallowly where the server allows it.
pub fn clone_at(
    url: &str,
    git_ref: Option<&str>,
    sha: Option<&str>,
    dest: &Path,
) -> Result<(), String> {
    let Some(sha) = sha else {
        return clone(url, git_ref, dest);
    };
    check_arg("URL", url)?;
    if !is_full_sha(sha) {
        return Err(format!("invalid commit '{sha}': expected 40 hex digits"));
    }
    let dest_s = dest.to_string_lossy().into_owned();
    git(None, &["init", "--quiet", "--", dest_s.as_str()])?;
    git(Some(dest), &["remote", "add", "origin", "--", url])?;
    if git(
        Some(dest),
        &["fetch", "--depth", "1", "--quiet", "origin", sha],
    )
    .is_err()
    {
        // Servers that refuse fetching an unadvertised commit: fetch it all.
        git(Some(dest), &["fetch", "--quiet", "origin"])?;
    }
    git(Some(dest), &["checkout", "--quiet", "--detach", sha])?;
    Ok(())
}

/// Clones `url` at `git_ref`, which may be a branch, a tag or a full commit
/// hash (checked out with [`clone_at`]).
pub fn clone_ref(url: &str, git_ref: Option<&str>, dest: &Path) -> Result<(), String> {
    match git_ref {
        Some(r) if is_full_sha(r) => clone_at(url, None, Some(r), dest),
        _ => clone(url, git_ref, dest),
    }
}

/// Moves a checkout to the commit `git_ref` (or the remote's default branch)
/// currently points at. Returns the new commit.
pub fn fetch_and_reset(dir: &Path, git_ref: Option<&str>) -> Result<String, String> {
    if let Some(r) = git_ref {
        check_ref(r)?;
    }
    if !is_own_checkout(dir) {
        return Err(format!(
            "{} is not a git checkout of its own; not updating it",
            dir.display()
        ));
    }
    git(
        Some(dir),
        &[
            "fetch",
            "--depth",
            "1",
            "--quiet",
            "origin",
            git_ref.unwrap_or("HEAD"),
        ],
    )?;
    git(Some(dir), &["reset", "--hard", "--quiet", "FETCH_HEAD"])?;
    head_commit(dir)
}

pub fn head_commit(dir: &Path) -> Result<String, String> {
    git(Some(dir), &["rev-parse", "HEAD"])
}

/// The commit `git_ref` (or the default branch) names on the remote `url`
/// right now: `Ok(None)` when the remote has no such ref. A full commit hash
/// is returned as is, without asking the remote.
pub fn remote_commit(url: &str, git_ref: Option<&str>) -> Result<Option<String>, String> {
    check_arg("URL", url)?;
    if let Some(r) = git_ref {
        if is_full_sha(r) {
            return Ok(Some(r.to_ascii_lowercase()));
        }
        check_ref(r)?;
    }
    let want = git_ref.unwrap_or("HEAD");
    let peeled = format!("{want}^{{}}");
    let out = git(None, &["ls-remote", "--", url, want, &peeled])?;
    Ok(pick_ls_remote(&out, want))
}

/// The commit for `want` among `ls-remote` lines: a branch, then a peeled
/// (annotated) tag, then a tag, then an exact name, then the first line.
fn pick_ls_remote(out: &str, want: &str) -> Option<String> {
    let lines: Vec<(&str, &str)> = out
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .filter(|(sha, _)| is_full_sha(sha))
        .collect();
    let named = |name: String| lines.iter().find(|(_, n)| *n == name).map(|(s, _)| *s);
    named(format!("refs/heads/{want}"))
        .or_else(|| named(format!("refs/tags/{want}^{{}}")))
        .or_else(|| named(format!("refs/tags/{want}")))
        .or_else(|| named(want.to_owned()))
        .or_else(|| lines.first().map(|(s, _)| *s))
        .map(str::to_ascii_lowercase)
}

/// SHA-256 over every file's relative path and bytes (sorted; `.git` and the
/// receipt excluded), so any content change is visible in the receipt.
pub fn content_hash(root: &Path) -> String {
    let mut files = Vec::new();
    collect(root, root, &mut files);
    files.sort();
    let mut hasher = Sha256::new();
    for rel in files {
        hasher.update(rel.as_bytes());
        hasher.update([0]);
        if let Ok(bytes) = std::fs::read(root.join(&rel)) {
            hasher.update(&bytes);
        }
        hasher.update([0]);
    }
    super::trust::hex(&hasher.finalize())
}

fn collect(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name == ".git" || name == RECEIPT_FILE {
            continue;
        }
        let path = entry.path();
        match entry.file_type() {
            Ok(t) if t.is_dir() => collect(root, &path, out),
            Ok(t) if t.is_file() => {
                if let Ok(rel) = path.strip_prefix(root) {
                    out.push(rel.to_string_lossy().replace('\\', "/"));
                }
            }
            _ => {}
        }
    }
}

/// Reads a plugin's receipt, if it has one.
pub fn read_receipt(root: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(root.join(RECEIPT_FILE)).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn write_receipt(
    root: &Path,
    url: &str,
    git_ref: Option<&str>,
    commit: &str,
) -> Result<(), String> {
    write_receipt_fields(
        root,
        json!({
            "url": url,
            "ref": git_ref,
            "commit": commit,
        }),
    )
}

/// Writes a git receipt with `fields` (an object: `url`, `ref`, `sha`,
/// `subdir`, `marketplace`, `entry`, `commit`, `catalogEntry`, …) plus
/// `source`, `installedAt` and `contentHash`.
pub fn write_receipt_fields(root: &Path, fields: Value) -> Result<(), String> {
    let mut receipt = json!({"source": "git"});
    if let Value::Object(map) = fields {
        for (k, v) in map {
            receipt[k] = v;
        }
    }
    receipt["installedAt"] = Value::String(chrono::Utc::now().to_rfc3339());
    receipt["contentHash"] = Value::String(content_hash(root));
    std::fs::write(
        root.join(RECEIPT_FILE),
        serde_json::to_string_pretty(&receipt).unwrap_or_default(),
    )
    .map_err(|e| format!("cannot write the install receipt: {e}"))
}

/// A unique staging directory under `plugins_dir` (hidden, so discovery
/// skips it).
pub fn staging_dir(plugins_dir: &Path) -> PathBuf {
    plugins_dir.join(format!(".staging-{}", uuid::Uuid::new_v4().simple()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_sources_are_recognised() {
        assert!(looks_like_git_url("https://github.com/o/r"));
        assert!(looks_like_git_url("git@github.com:o/r.git"));
        assert!(looks_like_git_url("C:/src/repo.git#v1"));
        assert!(!looks_like_git_url("C:/src/plugin"));
        assert!(!looks_like_git_url("review@local"));
        assert_eq!(
            split_ref("https://x/r.git#v2"),
            ("https://x/r.git".to_owned(), Some("v2".to_owned()))
        );
        assert_eq!(
            split_ref("https://x/r.git"),
            ("https://x/r.git".to_owned(), None)
        );
        assert!(check_arg("ref", "--upload-pack=evil").is_err());
        assert!(clone("https://x/r.git", Some("-x"), Path::new("unused")).is_err());
    }

    #[test]
    fn github_shorthand_is_owner_slash_repo_only() {
        assert!(is_github_shorthand("anthropics/claude-code"));
        assert!(is_github_shorthand("o.x/r_y"));
        assert!(!is_github_shorthand("o/r/x"));
        assert!(!is_github_shorthand("https://github.com/o"));
        assert!(!is_github_shorthand("o/"));
        assert!(!is_github_shorthand("../r"));
        assert!(!is_github_shorthand("o\\r"));
        assert!(!is_github_shorthand("C:/r"));
    }

    /// Whether a string is a shorthand must not depend on the working
    /// directory: `src/plugins` exists relative to this crate.
    #[test]
    fn github_shorthand_ignores_the_working_directory() {
        assert!(Path::new("src/plugins").is_dir());
        assert!(is_github_shorthand("src/plugins"));
    }

    #[test]
    fn a_process_past_its_deadline_is_killed() {
        #[cfg(windows)]
        let mut cmd = {
            let mut c = Command::new("ping");
            c.args(["-n", "30", "127.0.0.1"]);
            c
        };
        #[cfg(not(windows))]
        let mut cmd = {
            let mut c = Command::new("sleep");
            c.arg("30");
            c
        };
        let started = std::time::Instant::now();
        let err = run_with_deadline(&mut cmd, std::time::Duration::from_millis(300)).unwrap_err();
        assert!(matches!(err, RunError::TimedOut), "{err:?}");
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
    }

    #[test]
    fn a_process_within_its_deadline_returns_its_output() {
        let mut cmd = Command::new("git");
        cmd.arg("--version");
        let Ok(out) = run_with_deadline(&mut cmd, std::time::Duration::from_secs(60)) else {
            return;
        };
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).contains("git version"));
    }

    /// A grandchild that inherits the pipes keeps them open after the child
    /// exits; collecting the output must still end at the deadline.
    #[test]
    fn a_grandchild_holding_the_pipes_does_not_block_past_the_deadline() {
        #[cfg(windows)]
        let mut cmd = {
            let mut c = Command::new("cmd");
            c.args(["/c", "echo hi & start /b ping -n 15 127.0.0.1"]);
            c
        };
        #[cfg(not(windows))]
        let mut cmd = {
            let mut c = Command::new("sh");
            c.args(["-c", "echo hi; sleep 15 &"]);
            c
        };
        let started = std::time::Instant::now();
        let result = run_with_deadline(&mut cmd, std::time::Duration::from_secs(2));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(8),
            "{:?}",
            started.elapsed()
        );
        let out = result.unwrap();
        assert!(String::from_utf8_lossy(&out.stdout).contains("hi"));
    }

    #[test]
    fn batch_mode_ssh_only_when_the_user_configured_no_ssh_command() {
        assert!(wants_batch_ssh(|_| false, || false));
        assert!(!wants_batch_ssh(|k| k == "GIT_SSH_COMMAND", || false));
        assert!(!wants_batch_ssh(|k| k == "GIT_SSH", || false));
        assert!(!wants_batch_ssh(|_| false, || true));
    }

    #[test]
    fn the_git_timeout_comes_from_the_environment() {
        assert_eq!(parse_timeout(None), std::time::Duration::from_secs(300));
        assert_eq!(
            parse_timeout(Some("12")),
            std::time::Duration::from_secs(12)
        );
        assert_eq!(
            parse_timeout(Some("0")),
            std::time::Duration::from_secs(300)
        );
        assert_eq!(
            parse_timeout(Some("x")),
            std::time::Duration::from_secs(300)
        );
    }

    /// A directory inside another repository is not updated: `reset --hard`
    /// there would rewrite the enclosing checkout.
    #[test]
    fn only_a_checkout_of_its_own_is_reset() {
        if git(None, &["--version"]).is_err() {
            return;
        }
        let repo = tempfile::tempdir().unwrap();
        git(Some(repo.path()), &["init", "--quiet"]).unwrap();
        let nested = repo.path().join(".coda/plugins/x");
        std::fs::create_dir_all(&nested).unwrap();
        assert!(!is_own_checkout(&nested));
        assert!(fetch_and_reset(&nested, None)
            .unwrap_err()
            .contains("not a git checkout of its own"));
        assert!(is_own_checkout(repo.path()));
    }

    #[test]
    fn refs_follow_git_ref_rules() {
        for ok in ["main", "v1.5.5", "feature/x", "release-2.0", "a@b", "HEAD"] {
            assert!(check_ref(ok).is_ok(), "{ok}");
        }
        for bad in [
            "", "-x", "--upload-pack=x", "a b", "a\tb", "a\u{7}", "a:b", "a^", "a~1", "a?",
            "a*", "a[b", "a\\b", "a..b", "a@{1}", "x.lock", "x/",
        ] {
            let err = check_ref(bad).unwrap_err();
            assert!(err.contains("invalid git ref"), "{bad}: {err}");
        }
        assert!(clone("https://x/r.git", Some("a..b"), Path::new("unused")).is_err());
        assert!(fetch_and_reset(Path::new("unused"), Some("x@{1}")).is_err());
        assert!(remote_commit("https://x/r.git", Some("a b")).is_err());
    }

    /// `fd::`, `foo::` and other transport helpers never run.
    #[test]
    fn transport_helpers_are_refused_by_git() {
        if git(None, &["--version"]).is_err() {
            eprintln!("skipping: git not available");
            return;
        }
        let out = tempfile::tempdir().unwrap();
        for url in ["fd::17", "foo::bar"] {
            let err = clone(url, None, &out.path().join("c")).unwrap_err();
            assert!(err.contains("not allowed"), "{url}: {err}");
            let err = clone_at(
                url,
                None,
                Some("99f40fddc9a3945daac1137a3298822f86c09861"),
                &out.path().join(format!("p{}", url.len())),
            )
            .unwrap_err();
            assert!(err.contains("not allowed"), "{url}: {err}");
        }
    }

    #[test]
    fn ls_remote_output_prefers_branches_then_peeled_tags() {
        let a = "a".repeat(40);
        let b = "b".repeat(40);
        let c = "c".repeat(40);
        let out = format!(
            "{a}\tHEAD\n{b}\trefs/heads/main\n{c}\trefs/tags/v1\n{a}\trefs/tags/v1^{{}}\n"
        );
        assert_eq!(pick_ls_remote(&out, "main"), Some(b.clone()));
        assert_eq!(pick_ls_remote(&out, "v1"), Some(a.clone()));
        assert_eq!(pick_ls_remote(&out, "HEAD"), Some(a.clone()));
        assert_eq!(pick_ls_remote("", "main"), None);
        assert_eq!(
            remote_commit("https://x/r.git", Some(&c.to_uppercase())).unwrap(),
            Some(c)
        );
    }

    #[test]
    fn remote_commit_asks_the_remote() {
        if git(None, &["--version"]).is_err() {
            eprintln!("skipping: git not available");
            return;
        }
        let repo = tempfile::tempdir().unwrap();
        git(Some(repo.path()), &["init", "--quiet"]).unwrap();
        let first = commit_file(repo.path(), "a.txt", "one");
        git(
            Some(repo.path()),
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "-c",
                "tag.gpgsign=false",
                "tag",
                "-a",
                "v1",
                "-m",
                "v1",
            ],
        )
        .unwrap();
        let second = commit_file(repo.path(), "a.txt", "two");
        let url = format!(
            "file://{}",
            repo.path().to_string_lossy().replace('\\', "/")
        );
        assert_eq!(remote_commit(&url, None).unwrap(), Some(second));
        assert_eq!(remote_commit(&url, Some("v1")).unwrap(), Some(first));
        assert_eq!(remote_commit(&url, Some("no-such")).unwrap(), None);
    }

    #[test]
    fn full_shas_are_forty_hex_digits() {
        assert!(is_full_sha("99f40fddc9a3945daac1137a3298822f86c09861"));
        assert!(is_full_sha("99F40FDDC9A3945DAAC1137A3298822F86C09861"));
        assert!(!is_full_sha("99f40fd"));
        assert!(!is_full_sha("zzf40fddc9a3945daac1137a3298822f86c09861"));
        assert!(!is_full_sha("main"));
    }

    fn commit_file(repo: &Path, file: &str, text: &str) -> String {
        std::fs::write(repo.join(file), text).unwrap();
        let g = |args: &[&str]| git(Some(repo), args).unwrap();
        g(&["-c", "user.email=t@t", "-c", "user.name=t", "add", "-A"]);
        g(&[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "--quiet",
            "-m",
            text,
        ]);
        head_commit(repo).unwrap()
    }

    /// A pinned commit is checked out even after the branch moved on.
    #[test]
    fn clone_at_checks_out_a_pinned_commit() {
        if git(None, &["--version"]).is_err() {
            return;
        }
        let repo = tempfile::tempdir().unwrap();
        git(Some(repo.path()), &["init", "--quiet"]).unwrap();
        let first = commit_file(repo.path(), "a.txt", "one");
        let second = commit_file(repo.path(), "a.txt", "two");
        let url = format!(
            "file://{}",
            repo.path().to_string_lossy().replace('\\', "/")
        );

        let out = tempfile::tempdir().unwrap();
        let pinned = out.path().join("pinned");
        clone_at(&url, Some("ignored-branch"), Some(&first), &pinned).unwrap();
        assert_eq!(head_commit(&pinned).unwrap(), first);
        assert_eq!(
            std::fs::read_to_string(pinned.join("a.txt")).unwrap(),
            "one"
        );

        let tip = out.path().join("tip");
        clone_at(&url, None, None, &tip).unwrap();
        assert_eq!(head_commit(&tip).unwrap(), second);

        assert!(clone_at(&url, None, Some("not-a-sha"), &out.path().join("x")).is_err());
    }

    #[test]
    fn a_receipt_records_the_given_fields() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.md"), "x").unwrap();
        write_receipt_fields(
            dir.path(),
            json!({"url": "u", "subdir": "s", "marketplace": "m", "entry": "e", "commit": "c"}),
        )
        .unwrap();
        let r = read_receipt(dir.path()).unwrap();
        assert_eq!(r["source"], "git");
        assert_eq!(r["subdir"], "s");
        assert_eq!(r["marketplace"], "m");
        assert_eq!(r["contentHash"], content_hash(dir.path()));
        assert!(r["installedAt"].is_string());
    }

    #[test]
    fn the_content_hash_tracks_content_but_not_git_or_the_receipt() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.md"), "one").unwrap();
        let h1 = content_hash(dir.path());
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join(".git/HEAD"), "x").unwrap();
        std::fs::write(dir.path().join(RECEIPT_FILE), "{}").unwrap();
        assert_eq!(h1, content_hash(dir.path()));
        std::fs::write(dir.path().join("a.md"), "two").unwrap();
        assert_ne!(h1, content_hash(dir.path()));
    }
}
