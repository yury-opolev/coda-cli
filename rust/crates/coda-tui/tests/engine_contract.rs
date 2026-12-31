//! End-to-end checks against a real `coda serve` process.
//!
//! These verify the wire contract against the actual engine rather than a mock,
//! which is the point of the strangler approach: if the C# host changes its
//! protocol, these fail rather than the UI silently misbehaving.
//!
//! They skip when no engine is installed, so the suite still runs on a machine
//! without Coda. To run them against the engine built from this workspace:
//!
//! ```text
//! cargo build --release -p coda
//! CODA_ENGINE=<target>\release\coda.exe cargo test -p coda-tui --test engine_contract
//! ```
//!
//! where `<target>` is the cargo target directory (`CARGO_TARGET_DIR`, or
//! `rust\target`); `coda` on `PATH` is used when `CODA_ENGINE` is unset.

coda_test_home::guard!();

use std::time::Duration;

use coda_client::{Engine, EngineCommand, Inbound};
use coda_proto::messages::{method, HistoryResult, InitializeParams, InitializeResult, ModelsResult, OkResult};
use serde_json::json;

/// Locates an engine, or returns `None` so the test can skip.
fn engine_command() -> Option<EngineCommand> {
    engine_command_in(None)
}

/// An engine environment of its own: the profile root (`CODA_HOME`) and the
/// working directory the engine runs in.
struct Isolation<'a> {
    coda_home: &'a std::path::Path,
    workspace: &'a std::path::Path,
}

/// [`engine_command`], optionally with a profile and a workspace for this test alone.
fn engine_command_in(isolation: Option<&Isolation<'_>>) -> Option<EngineCommand> {
    let program = std::env::var("CODA_ENGINE").unwrap_or_else(|_| "coda".to_string());

    // `--version` is credential-free, so it is a safe probe.
    let probe = std::process::Command::new(&program)
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();

    match probe {
        Ok(status) if status.success() => {
            let command = EngineCommand::new(program)
                .arg("serve")
                // Keep the contract test hermetic: never auto-start the
                // developer's real MCP servers just because they exist in
                // ~/.coda/.mcp.json.
                .env("CODA_SERVE_DISABLE_MCP", "1");
            let shared = std::path::PathBuf::from(std::env::var_os("CODA_HOME").expect("a test home"));
            let (home, workspace) = isolation
                .map_or((shared, std::env::temp_dir()), |iso| (iso.coda_home.into(), iso.workspace.into()));
            // An engine of before looks for its task logs in the home folder of the system.
            let command = ["CODA_HOME", "USERPROFILE", "HOME"]
                .into_iter()
                .fold(command, |command, name| command.env(name, &home));
            Some(command.working_dir(workspace))
        }
        _ => None,
    }
}

/// Runs the handshake and hands back the live connection.
async fn connect() -> Option<(
    Engine,
    coda_client::Connection,
    tokio::sync::mpsc::UnboundedReceiver<Inbound>,
    InitializeResult,
)> {
    connect_in(None).await
}

/// [`connect`], optionally with a profile and a workspace for this test alone.
async fn connect_in(
    isolation: Option<&Isolation<'_>>,
) -> Option<(
    Engine,
    coda_client::Connection,
    tokio::sync::mpsc::UnboundedReceiver<Inbound>,
    InitializeResult,
)> {
    let command = engine_command_in(isolation)?;
    let (engine, inbound) = Engine::spawn(command).expect("spawn the engine");
    let connection = engine.connection();

    let params = serde_json::to_value(InitializeParams::new("coda-tui-tests")).expect("serialise");
    let result = tokio::time::timeout(
        Duration::from_secs(90),
        connection.request(method::INITIALIZE, Some(params)),
    )
    .await
    .expect("initialize timed out")
    .expect("initialize failed");

    let initialized: InitializeResult = serde_json::from_value(result).expect("parse initialize");
    // The log is in the profile that the engine runs under.
    let home = isolation.map_or_else(|| std::env::var_os("CODA_HOME").expect("a test home").into(), |iso| iso.coda_home.to_owned());
    if let Some(log) = &initialized.telemetry_log_path {
        assert!(std::path::Path::new(log).starts_with(&home), "another profile: {log}");
    }
    Some((engine, connection, inbound, initialized))
}

#[tokio::test]
async fn completes_the_handshake_against_a_real_engine() {
    let Some((engine, _connection, _inbound, initialized)) = connect().await else {
        eprintln!("skipping: no `coda` engine on PATH");
        return;
    };

    assert_eq!(
        initialized.protocol_version,
        coda_proto::PROTOCOL_VERSION,
        "the engine speaks a protocol version this client does not"
    );
    assert_eq!(initialized.server_info, "coda");
    assert!(
        !initialized.session_id.is_empty(),
        "the engine must return a session id"
    );

    engine.shutdown(Duration::from_secs(5)).await.expect("shutdown");
}

#[tokio::test]
async fn lists_models_over_the_wire() {
    let Some((engine, connection, _inbound, _)) = connect().await else {
        eprintln!("skipping: no `coda` engine on PATH");
        return;
    };

    let value = tokio::time::timeout(
        Duration::from_secs(90),
        connection.request(method::MODELS, Some(json!({ "refresh": false }))),
    )
    .await
    .expect("models timed out");

    // A machine without configured credentials can legitimately fail here; the
    // assertion is that the *shape* is understood either way.
    if let Ok(value) = value {
        let result: ModelsResult = serde_json::from_value(value).expect("parse models result");
        assert!(
            ["live", "catalog", "builtin", ""].contains(&result.source.as_str()),
            "unexpected model source {:?}",
            result.source
        );
    }

    engine.shutdown(Duration::from_secs(5)).await.expect("shutdown");
}

#[tokio::test]
async fn reports_an_error_for_an_unknown_method() {
    let Some((engine, connection, _inbound, _)) = connect().await else {
        eprintln!("skipping: no `coda` engine on PATH");
        return;
    };

    let error = tokio::time::timeout(
        Duration::from_secs(30),
        connection.request("does/notExist", Some(json!({}))),
    )
    .await
    .expect("request timed out")
    .expect_err("an unknown method should be rejected");

    match error {
        coda_client::ClientError::Rpc(rpc) => assert_eq!(
            rpc.code,
            coda_proto::error_codes::METHOD_NOT_FOUND,
            "expected method-not-found, got {rpc:?}"
        ),
        other => panic!("expected a JSON-RPC error, got {other:?}"),
    }

    engine.shutdown(Duration::from_secs(5)).await.expect("shutdown");
}

#[tokio::test]
async fn returns_an_empty_history_for_a_fresh_session() {
    let Some((engine, connection, _inbound, _)) = connect().await else {
        eprintln!("skipping: no `coda` engine on PATH");
        return;
    };

    let value = tokio::time::timeout(
        Duration::from_secs(30),
        connection.request(method::HISTORY, Some(json!({}))),
    )
    .await
    .expect("history timed out")
    .expect("history failed");

    let result: HistoryResult = serde_json::from_value(value).expect("parse history");
    assert!(
        result.messages.is_empty(),
        "a fresh session should have no history"
    );

    engine.shutdown(Duration::from_secs(5)).await.expect("shutdown");
}

#[tokio::test]
async fn interrupt_is_accepted_with_no_turn_running() {
    let Some((engine, connection, _inbound, _)) = connect().await else {
        eprintln!("skipping: no `coda` engine on PATH");
        return;
    };

    let value = tokio::time::timeout(
        Duration::from_secs(30),
        connection.request(method::INTERRUPT, Some(json!({}))),
    )
    .await
    .expect("interrupt timed out")
    .expect("interrupt failed");

    let result: OkResult = serde_json::from_value(value).expect("parse interrupt");
    assert!(result.ok);

    engine.shutdown(Duration::from_secs(5)).await.expect("shutdown");
}

#[tokio::test]
async fn advertises_image_steering_and_refuses_images_with_no_turn_explicitly() {
    let Some((engine, connection, _inbound, initialized)) = connect().await else {
        eprintln!("skipping: no `coda` engine on PATH");
        return;
    };
    let capabilities = initialized.capabilities.expect("a Rust engine advertises capabilities");
    assert!(
        capabilities
            .get(coda_proto::messages::STEERING_IMAGES_CAPABILITY)
            .is_some_and(|entry| entry.supported),
        "the engine must advertise steering.images"
    );

    let value = tokio::time::timeout(
        Duration::from_secs(30),
        connection.request(
            method::STEER,
            Some(json!({ "text": "", "images": [{ "mediaType": "image/png", "base64": "AAAA" }] })),
        ),
    )
    .await
    .expect("steer timed out")
    .expect("steer failed");
    let result: coda_proto::messages::SteerResult = serde_json::from_value(value).expect("parse steer");
    assert!(!result.ok);
    assert_eq!(result.rejected_reason.as_deref(), Some("noActiveTurn"));

    engine.shutdown(Duration::from_secs(5)).await.expect("shutdown");
}

/// MINOR 6: the main path — a full streaming prompt turn — previously had no
/// live coverage in the contract suite.  This test sends a prompt, collects
/// at least one event, and verifies `event/turnComplete` arrives, which is the
/// signal that makes the TUI transition from "working" back to "ready".
///
/// It sends a prompt with the login of the profile that `CODA_TEST_REAL_HOME` names.
#[ignore = "talks to a real provider with a real login; see CODA_TEST_REAL_HOME in rust/README.md"]
#[tokio::test]
async fn streaming_prompt_turn_receives_turn_complete() {
    if !coda_test_home::runs_with_real_home("streaming_prompt_turn_receives_turn_complete") {
        return;
    }
    let Some((engine, connection, mut inbound, _)) = connect().await else {
        eprintln!("skipping: no `coda` engine on PATH");
        return;
    };

    // Send a minimal prompt.  We do not care about credentials or a real model;
    // we only assert on the wire contract, so any engine response is fine.
    let params = serde_json::to_value(coda_proto::messages::PromptParams::text(
        "reply with the single word DONE".to_string(),
    ))
    .expect("serialise");

    let prompt_result = tokio::time::timeout(
        Duration::from_secs(10),
        connection.request(method::PROMPT, Some(params)),
    )
    .await;

    // The engine may reject the prompt (e.g. no credentials), which is
    // acceptable here — what we need to verify is that an error does NOT
    // silently hang the inbound stream, and that if the engine accepts it the
    // turnComplete event eventually arrives.
    match prompt_result {
        Err(_) | Ok(Err(_)) => {
            // Prompt was rejected or timed out — engine may lack credentials.
            // Skip without failing: the protocol contract for this path requires
            // a live, authenticated engine.
            eprintln!("skipping streaming turn: engine rejected or timed out");
            engine.shutdown(Duration::from_secs(5)).await.expect("shutdown");
            return;
        }
        Ok(Ok(_)) => {}
    }

    // Drain events until we see turnComplete or the engine gives up.
    let turn_complete = tokio::time::timeout(Duration::from_secs(120), async {
        while let Some(msg) = inbound.recv().await {
            if let coda_client::Inbound::Notification { ref method, .. } = msg {
                if method == coda_proto::events::event_method::TURN_COMPLETE {
                    return true;
                }
            }
        }
        false
    })
    .await
    .unwrap_or(false);

    assert!(
        turn_complete,
        "event/turnComplete must arrive after a streaming prompt turn"
    );

    engine.shutdown(Duration::from_secs(5)).await.expect("shutdown");
}

/// Runs `git` in `dir`; `None` when git cannot be started.
fn git(dir: &std::path::Path, args: &[&str]) -> Option<std::process::Output> {
    std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .output()
        .ok()
}

/// A `file://` URL for a local path.
fn file_url(path: &std::path::Path) -> String {
    let p = path.to_string_lossy().replace('\\', "/");
    if p.starts_with('/') {
        format!("file://{p}")
    } else {
        format!("file:///{p}")
    }
}

/// Writes `files` (relative path, text) into `dir` and commits them as a new
/// git repository. `None` when git is missing.
fn committed_repo(dir: &std::path::Path, files: &[(&str, String)]) -> Option<()> {
    for (rel, text) in files {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, text).expect("write fixture");
    }
    let ok = |args: &[&str]| git(dir, args).is_some_and(|o| o.status.success());
    (ok(&["init", "--quiet"])
        && ok(&["add", "."])
        && ok(&[
            "-c",
            "user.email=t@example.com",
            "-c",
            "user.name=t",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            "fixture",
        ]))
    .then_some(())
}

/// A committed git repository holding the plugin `beta` at its root.
fn fixture_beta(dir: &std::path::Path) -> Option<()> {
    committed_repo(
        dir,
        &[
            (
                ".claude-plugin/plugin.json",
                json!({ "name": "beta", "version": "0.1.0" }).to_string(),
            ),
            (
                "skills/greet/SKILL.md",
                "---\nname: greet\ndescription: Greets.\n---\n\nGreet.\n".to_string(),
            ),
        ],
    )
}

/// Writes a committed git marketplace offering `alpha` (a relative entry
/// with a skill and an MCP server that needs approval) and `beta` (a
/// remote-style `url` entry pointing at `beta_url`). `None` when git is
/// missing.
fn fixture_marketplace(dir: &std::path::Path, beta_url: &str) -> Option<()> {
    committed_repo(
        dir,
        &[
            (
                ".claude-plugin/marketplace.json",
                json!({
                    "name": "fixture-market",
                    "owner": { "name": "t" },
                    "plugins": [
                        { "name": "alpha", "source": "./plugins/alpha" },
                        { "name": "beta", "source": { "source": "url", "url": beta_url } }
                    ]
                })
                .to_string(),
            ),
            (
                "plugins/alpha/.claude-plugin/plugin.json",
                json!({ "name": "alpha", "version": "2.3.4" }).to_string(),
            ),
            (
                "plugins/alpha/skills/hello/SKILL.md",
                "---\nname: hello\ndescription: Says hello.\n---\n\nSay hello.\n".to_string(),
            ),
            (
                "plugins/alpha/.mcp.json",
                json!({ "mcpServers": { "srv": { "command": "definitely-not-a-real-binary" } } })
                    .to_string(),
            ),
        ],
    )
}

async fn call(
    connection: &coda_client::Connection,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value, coda_client::ClientError> {
    tokio::time::timeout(Duration::from_secs(120), connection.request(method, Some(params)))
        .await
        .unwrap_or_else(|_| panic!("{method} timed out"))
}

/// The `data.kind` of a plugin-management JSON-RPC error.
fn error_kind(result: Result<serde_json::Value, coda_client::ClientError>) -> String {
    match result {
        Err(coda_client::ClientError::Rpc(rpc)) => rpc
            .data
            .as_ref()
            .and_then(|d| d.get("kind"))
            .and_then(|k| k.as_str())
            .unwrap_or_else(|| panic!("error without data.kind: {rpc:?}"))
            .to_owned(),
        other => panic!("expected a JSON-RPC error, got {other:?}"),
    }
}

/// Everything already received; fails on a reverse request or an error
/// notification, which this headless flow must never produce.
fn assert_quiet_wire(inbound: &mut tokio::sync::mpsc::UnboundedReceiver<Inbound>) {
    while let Ok(message) = inbound.try_recv() {
        match message {
            Inbound::Notification { method, params } => assert!(
                !method.to_ascii_lowercase().contains("error"),
                "unexpected error notification {method}: {params:?}"
            ),
            Inbound::Request { method, params, .. } => {
                panic!("unexpected reverse request {method}: {params:?}")
            }
        }
    }
}

#[tokio::test]
async fn installs_a_git_marketplace_plugin_headlessly_and_the_next_engine_loads_it() {
    if engine_command().is_none() {
        eprintln!("skipping: no `coda` engine on PATH");
        return;
    }
    let home = tempfile::tempdir().expect("home");
    let workspace = tempfile::tempdir().expect("workspace");
    let market = tempfile::tempdir().expect("market");
    let beta = tempfile::tempdir().expect("beta");
    if fixture_beta(beta.path()).is_none()
        || fixture_marketplace(market.path(), &file_url(beta.path())).is_none()
    {
        eprintln!("skipping: git not available");
        return;
    }
    let isolation = Isolation {
        coda_home: home.path(),
        workspace: workspace.path(),
    };

    // Engine A: register the marketplace and install from it, headlessly.
    let (engine, connection, mut inbound, _) =
        connect_in(Some(&isolation)).await.expect("engine A");

    let added = call(
        &connection,
        method::MARKETPLACES_ADD,
        json!({ "source": file_url(market.path()), "kind": "git" }),
    )
    .await
    .expect("marketplaces/add");
    assert_eq!(added["status"], "added", "{added}");
    assert_eq!(added["marketplace"]["id"], "fixture-market", "{added}");

    let installed = call(
        &connection,
        method::PLUGINS_INSTALL,
        json!({ "source": "alpha@fixture-market" }),
    )
    .await
    .expect("plugins/install");
    assert_eq!(installed["status"], "approvalRequired", "{installed}");
    assert_eq!(installed["plugin"]["version"], "2.3.4", "{installed}");
    assert_eq!(installed["plugin"]["requiresNewEngine"], true, "{installed}");
    assert_eq!(installed["reload"]["required"], true, "{installed}");
    let key = installed["plugin"]["pendingApproval"][0]["key"]
        .as_str()
        .expect("a pending component key")
        .to_owned();
    assert!(!key.is_empty());

    let approved = call(
        &connection,
        method::PLUGINS_APPROVE,
        json!({ "name": "alpha", "decision": "approve", "keys": [key] }),
    )
    .await
    .expect("plugins/approve");
    assert_eq!(approved["status"], "approved", "{approved}");
    assert_eq!(approved["plugin"]["trust"], "approved", "{approved}");

    let denied = call(
        &connection,
        method::PLUGINS_APPROVE,
        json!({ "name": "alpha", "decision": "deny" }),
    )
    .await
    .expect("plugins/approve deny");
    assert_eq!(denied["status"], "nothingPending", "{denied}");

    // A remote-style `url` entry: allowed to point at a `file://` repository
    // because the marketplace itself is local.
    let beta_installed = call(
        &connection,
        method::PLUGINS_INSTALL,
        json!({ "source": "beta@fixture-market" }),
    )
    .await
    .expect("plugins/install beta");
    assert_eq!(beta_installed["status"], "installed", "{beta_installed}");
    assert_eq!(beta_installed["plugin"]["version"], "0.1.0", "{beta_installed}");
    assert_eq!(beta_installed["plugin"]["origin"]["kind"], "git", "{beta_installed}");

    assert_eq!(
        error_kind(
            call(
                &connection,
                method::PLUGINS_INSTALL,
                json!({ "source": "nope@fixture-market" }),
            )
            .await
        ),
        "unknownPlugin"
    );
    assert_eq!(
        error_kind(
            call(
                &connection,
                method::MARKETPLACES_ADD,
                json!({
                    "source": file_url(&market.path().join("no-such-repo")),
                    "kind": "git"
                }),
            )
            .await
        ),
        "git"
    );

    assert_quiet_wire(&mut inbound);
    engine.shutdown(Duration::from_secs(5)).await.expect("shutdown A");

    // Engine B: same profile and workspace; the plugin is loaded at startup.
    let (engine, connection, mut inbound, _) =
        connect_in(Some(&isolation)).await.expect("engine B");

    let listed = call(&connection, method::PLUGINS_LIST, json!({}))
        .await
        .expect("plugins/list");
    let alpha = listed["plugins"]
        .as_array()
        .and_then(|ps| ps.iter().find(|p| p["name"] == "alpha"))
        .unwrap_or_else(|| panic!("alpha is not loaded: {listed}"));
    assert_eq!(alpha["enabled"], true, "{alpha}");
    assert_eq!(alpha["version"], "2.3.4", "{alpha}");
    assert_eq!(alpha["trust"], "approved", "{alpha}");
    let beta = listed["plugins"]
        .as_array()
        .and_then(|ps| ps.iter().find(|p| p["name"] == "beta"))
        .unwrap_or_else(|| panic!("beta is not loaded: {listed}"));
    assert_eq!(beta["enabled"], true, "{beta}");
    assert_eq!(beta["version"], "0.1.0", "{beta}");

    let skills = call(&connection, method::SKILLS_LIST, json!({}))
        .await
        .expect("skills/list");
    assert!(
        skills["skills"]
            .as_array()
            .is_some_and(|s| s.iter().any(|s| s["name"] == "alpha:hello")),
        "the plugin skill is not listed: {skills}"
    );
    assert!(
        skills["skills"]
            .as_array()
            .is_some_and(|s| s.iter().any(|s| s["name"] == "beta:greet")),
        "the remote entry's skill is not listed: {skills}"
    );

    let inventory = call(&connection, method::PLUGINS_INVENTORY, json!({}))
        .await
        .expect("plugins/inventory");
    let alpha = inventory["plugins"]
        .as_array()
        .and_then(|ps| ps.iter().find(|p| p["name"] == "alpha"))
        .unwrap_or_else(|| panic!("alpha is not in the inventory: {inventory}"));
    assert_eq!(alpha["loaded"], true, "{alpha}");
    assert_eq!(alpha["requiresNewEngine"], false, "{alpha}");

    assert_quiet_wire(&mut inbound);
    engine.shutdown(Duration::from_secs(5)).await.expect("shutdown B");

    assert!(
        !workspace.path().join(".coda").exists(),
        "the engine wrote a .coda directory into the workspace"
    );
    assert!(
        home.path().join(".coda").join("marketplaces").join("fixture-market").is_dir(),
        "the marketplace was not cloned into the isolated CODA_HOME"
    );
}

/// The folder of a project must never become the profile: it could bring its own settings and trust.
#[test]
fn a_profile_that_is_no_full_path_is_refused_with_one_line() {
    for args in [&[][..]] {
        let project = tempfile::tempdir().unwrap();
        for (name, folder) in [
            ("CODA_HOME", "profile"), ("CODA_HOME", "."), ("CODA_HOME", "..\\profile"),
            ("CODA_SETTINGS_DIR", "."), ("CODA_USER_MCP_DIR", "."),
        ] {
            let output = std::process::Command::new(env!("CARGO_BIN_EXE_coda-tui"))
                .args(args as &[&str])
                .current_dir(project.path())
                .env(name, folder)
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            let told = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            assert!(!output.status.success(), "{args:?} {name} {folder}");
            assert!(told.contains(&format!("{name} must be a full path")) && told.lines().count() == 1, "{args:?}: {told}");
            assert_eq!(std::fs::read_dir(project.path()).unwrap().count(), 0, "{args:?} {name} {folder}");
        }
    }
}
