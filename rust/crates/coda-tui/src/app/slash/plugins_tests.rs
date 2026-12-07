//! `/plugin` and `/marketplace` through the real slash-command entry point,
//! against a fake engine whose plugin methods are answered by the engine's
//! own `PluginService` over a temporary engine-host CODA directory.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use coda_serve::plugins::install;
use coda_serve::plugins::service::{PluginError, PluginErrorKind, PluginService};
use serde_json::{json, Value};

use super::super::serve::tests::{
    app_answering_errors, notices, notices_at, outputs, warnings, Harness,
};
use crate::config::Paths;
use crate::local::AccessMode;
use crate::state::UiEvent;
use crate::transcript::NoticeLevel;

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
    std::fs::write(path, text).expect("write");
}

fn has_git() -> bool {
    install::git(None, &["--version"]).is_ok()
}

fn file_url(p: &Path) -> String {
    let text = p.to_string_lossy().replace('\\', "/");
    if text.starts_with('/') {
        format!("file://{text}")
    } else {
        format!("file:///{text}")
    }
}

/// A marketplace `mk` offering `alpha` 1.2.3 with a skill, and — when `exec`
/// — an MCP server that needs approval. Committed to git when `git`.
fn marketplace(dir: &Path, exec: bool, git: bool) {
    let root = dir.join("plugins/alpha");
    write(
        &root.join(".claude-plugin/plugin.json"),
        r#"{"name":"alpha","version":"1.2.3","description":"Alpha"}"#,
    );
    write(
        &root.join("skills/hello/SKILL.md"),
        "---\nname: hello\ndescription: Says hello\n---\nSay hello.\n",
    );
    if exec {
        write(
            &root.join(".mcp.json"),
            r#"{"mcpServers":{"srv":{"command":"node","args":["server.js"]}}}"#,
        );
    }
    write(
        &dir.join(".claude-plugin/marketplace.json"),
        r#"{"name":"mk","plugins":[{"name":"alpha","source":"./plugins/alpha"}]}"#,
    );
    if git {
        let g = |args: &[&str]| install::git(Some(dir), args).expect("git");
        g(&["init", "--quiet"]);
        g(&["-c", "user.email=t@t", "-c", "user.name=t", "add", "-A"]);
        g(&["-c", "user.email=t@t", "-c", "user.name=t", "commit", "--quiet", "-m", "init"]);
    }
}

/// What the real engine's dispatch does with a plugin method, minus the
/// async glue: the same service, the same error mapping.
fn forward(service: &PluginService, method: &str, params: &Value) -> Option<Result<Value, Value>> {
    let text = |key: &str| params.get(key).and_then(Value::as_str).map(str::to_owned);
    let name = || text("name").unwrap_or_default();
    let value = |v: Result<coda_serve::plugins::service::PluginOpResult, PluginError>| {
        v.map(|r| serde_json::to_value(r).expect("serialise"))
    };
    let result: Result<Value, PluginError> = match method {
        "plugins/inventory" => service
            .inventory()
            .map(|r| serde_json::to_value(r).expect("serialise")),
        "marketplaces/list" => service
            .marketplace_list()
            .map(|m| json!({ "marketplaces": m })),
        "marketplaces/add" => {
            value(service.marketplace_add(&serde_json::from_value(params.clone()).expect("params")))
        }
        "marketplaces/update" => value(service.marketplace_update(text("id").as_deref())),
        "marketplaces/remove" => value(service.marketplace_remove(&text("id").unwrap_or_default())),
        "plugins/install" => {
            assert_eq!(params["approval"], "none", "the TUI never asks the engine to prompt");
            value(service.install(&text("source").unwrap_or_default()))
        }
        "plugins/enable" => value(service.set_enabled(&name(), true)),
        "plugins/disable" => value(service.set_enabled(&name(), false)),
        "plugins/update" => value(service.update(text("name").as_deref())),
        "plugins/remove" => value(service.remove(&name())),
        "plugins/approve" => match params["decision"].as_str() {
            Some("deny") => value(service.deny(&name())),
            _ => {
                let keys: Vec<String> =
                    serde_json::from_value(params["keys"].clone()).unwrap_or_default();
                value(service.approve(&name(), &keys))
            }
        },
        _ => return None,
    };
    Some(result.map_err(|e| {
        let code = match e.kind {
            PluginErrorKind::NotAuthorized => -32001,
            PluginErrorKind::InvalidParams => -32602,
            _ => -32000,
        };
        json!({ "code": code, "message": e.message, "data": e.data() })
    }))
}

struct Fixture {
    harness: Harness,
    _dirs: Vec<tempfile::TempDir>,
    /// The engine host's CODA directory.
    engine_coda: PathBuf,
    workspace: PathBuf,
    market: PathBuf,
    /// This client's own `~/.coda` and project directory.
    client: PathBuf,
}

impl Fixture {
    fn new(access_mode: AccessMode, exec: bool, git: bool) -> Self {
        let home = tempfile::tempdir().expect("home");
        let ws = tempfile::tempdir().expect("ws");
        let market = tempfile::tempdir().expect("market");
        let client = tempfile::tempdir().expect("client");
        marketplace(market.path(), exec, git);
        let engine_coda = home.path().join(".coda");
        let service = Arc::new(PluginService::new(engine_coda.clone(), ws.path().to_path_buf()));
        let mut harness = app_answering_errors(access_mode, move |method, params| {
            if let Some(outcome) = forward(&service, method, params) {
                return outcome;
            }
            Ok(match method {
                "plugins/list" => json!({ "plugins": [], "errors": [] }),
                _ => json!({}),
            })
        });
        harness.app.paths = Paths {
            user_root: client.path().join(".coda"),
            project_root: client.path().join("project"),
        };
        Self {
            harness,
            engine_coda,
            workspace: ws.path().to_path_buf(),
            market: market.path().to_path_buf(),
            client: client.path().to_path_buf(),
            _dirs: vec![home, ws, market, client],
        }
    }

    async fn run(&mut self, line: &str) {
        let invocation = crate::commands::parse(line).expect("a command line");
        self.harness.app.run_command(invocation).await;
    }

    fn engine_settings(&self) -> Value {
        std::fs::read_to_string(self.engine_coda.join("settings.json"))
            .map(|t| serde_json::from_str(&t).expect("settings json"))
            .unwrap_or(json!({}))
    }

    fn said(&self) -> String {
        let mut all = outputs(&self.harness.app);
        all.extend(notices(&self.harness.app));
        all.join("\n")
    }

    fn errors(&self) -> Vec<String> {
        notices_at(&self.harness.app, NoticeLevel::Error)
    }

    /// The `params` of every request the client sent for `method`.
    async fn requests(&self, method: &str) -> Vec<Value> {
        self.harness.settle_wire().await;
        self.harness
            .frames()
            .into_iter()
            .filter(|f| f["method"] == method)
            .map(|f| f["params"].clone())
            .collect()
    }
}

/// Every file under `dir`, with its bytes.
fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn walk(dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                out.push((path.clone(), Vec::new()));
                walk(&path, out);
            } else {
                out.push((path.clone(), std::fs::read(&path).expect("read")));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, &mut out);
    out.sort();
    out
}

async fn add_and_install(fx: &mut Fixture, git: bool) {
    let source = if git {
        file_url(&fx.market)
    } else {
        format!("\"{}\" --path", fx.market.display())
    };
    fx.run(&format!("/marketplace add {source} --id mk")).await;
    assert!(fx.errors().is_empty(), "the marketplace was not added: {}", fx.said());
    fx.run("/plugin install alpha@mk").await;
    assert!(fx.errors().is_empty(), "the install failed: {}", fx.said());
}

#[tokio::test]
async fn installing_from_a_git_marketplace_changes_the_engine_host_only() {
    if !has_git() {
        return;
    }
    let mut fx = Fixture::new(AccessMode::TrustedLocal, false, true);
    add_and_install(&mut fx, true).await;

    let said = fx.said();
    assert!(said.contains("Added marketplace mk"), "{said}");
    assert!(said.contains("Installed alpha 1.2.3 from marketplace mk."), "{said}");
    assert!(said.contains(super::plugins_view::RELOAD_ADVICE), "{said}");
    let info = notices_at(&fx.harness.app, NoticeLevel::Info);
    assert!(
        info.iter().any(|n| n
            == "Installing alpha@mk on the engine host… (this may take a while for git sources)"),
        "the wait was not announced: {info:?}"
    );
    assert!(info.iter().any(|n| n.starts_with("Adding marketplace ")), "{info:?}");

    let settings = fx.engine_settings();
    assert!(settings["plugins"]["marketplaces"]["mk"].is_object(), "{settings}");
    assert_eq!(settings["plugins"]["enabled"]["alpha"], true, "{settings}");

    // What the next engine started on this host discovers.
    let set = coda_serve::plugins::discover_from_settings(&fx.workspace, &fx.engine_coda, &settings);
    let alpha = set.find("alpha").expect("the next engine finds alpha");
    assert_eq!(alpha.version.as_deref(), Some("1.2.3"));
    assert!(alpha.is_active());
    assert!(
        alpha.skill_dirs.iter().any(|d| d.join("hello").join("SKILL.md").is_file()),
        "the skill is discovered: {:?}",
        alpha.skill_dirs
    );

    // And the list marks it as installed but not loaded by this engine.
    fx.run("/plugin list").await;
    let listed = outputs(&fx.harness.app).join("\n");
    assert!(listed.contains("installed — not loaded until /plugin reload"), "{listed}");
}

#[tokio::test]
async fn an_api_only_session_manages_plugins_without_touching_this_machine() {
    if !has_git() {
        return;
    }
    let mut fx = Fixture::new(AccessMode::ApiOnly, false, true);
    let own_settings = fx.client.join(".coda").join("settings.json");
    write(&own_settings, r#"{"theme":"cool-dark"}"#);
    let before = snapshot(&fx.client);

    add_and_install(&mut fx, true).await;
    fx.run("/plugin disable alpha").await;
    fx.run("/plugin enable alpha").await;

    assert!(fx.errors().is_empty(), "{}", fx.said());
    assert!(
        !fx.said().contains("not available"),
        "no API-only refusal: {}",
        fx.said()
    );
    assert_eq!(fx.engine_settings()["plugins"]["enabled"]["alpha"], true);
    assert_eq!(snapshot(&fx.client), before, "this client's files were changed");
}

#[tokio::test]
async fn plugin_marketplace_routes_to_the_marketplace_command() {
    let mut fx = Fixture::new(AccessMode::TrustedLocal, false, false);
    let market = fx.market.display().to_string();
    fx.run(&format!("/plugin marketplace add \"{market}\" --path --id mk")).await;
    assert!(fx.errors().is_empty(), "{}", fx.said());
    assert!(fx.engine_settings()["plugins"]["marketplaces"]["mk"].is_object(), "{}", fx.said());
    assert_eq!(fx.requests("marketplaces/add").await.len(), 1);
    fx.run("/plugin install alpha@mk").await;
    assert!(fx.errors().is_empty(), "{}", fx.said());
    assert_eq!(fx.engine_settings()["plugins"]["enabled"]["alpha"], true);
}

#[tokio::test]
async fn engine_refusals_are_errors_with_their_kind() {
    let mut fx = Fixture::new(AccessMode::TrustedLocal, false, false);
    fx.run("/plugin enable nope").await;
    let errors = fx.errors();
    assert_eq!(errors.len(), 1, "{}", fx.said());
    assert!(errors[0].starts_with("/plugin enable failed:"), "{}", errors[0]);
    assert!(errors[0].contains("nope"), "{}", errors[0]);
    assert!(errors[0].contains("[unknownPlugin]"), "{}", errors[0]);
    assert!(outputs(&fx.harness.app).is_empty(), "a refusal printed a result");
    assert!(
        notices_at(&fx.harness.app, NoticeLevel::Info)
            .iter()
            .all(|n| n.starts_with("Hint: ")),
        "{}",
        fx.said()
    );

    write(
        &fx.engine_coda.join("settings.json"),
        r#"{"plugins":{"management":"disabled"}}"#,
    );
    let market = fx.market.display().to_string();
    fx.run(&format!("/marketplace add \"{market}\" --path")).await;
    let errors = fx.errors();
    assert_eq!(errors.len(), 2, "{}", fx.said());
    assert!(errors[1].contains("plugins.management"), "{}", errors[1]);
    assert!(errors[1].contains("[notAuthorized]"), "{}", errors[1]);
}

#[tokio::test]
async fn executable_components_are_approved_by_exactly_the_keys_shown() {
    let mut fx = Fixture::new(AccessMode::TrustedLocal, true, false);
    add_and_install(&mut fx, false).await;
    let said = fx.said();
    assert!(said.contains("mcpServer:srv"), "{said}");
    assert!(said.contains("/plugin approve alpha --yes"), "{said}");

    // Without --yes nothing is sent.
    fx.run("/plugin approve alpha").await;
    assert!(fx.requests("plugins/approve").await.is_empty());
    let review = outputs(&fx.harness.app).last().cloned().unwrap_or_default();
    assert!(review.contains(r#""command":"node""#), "full definition shown: {review}");

    let inventory = PluginService::new(fx.engine_coda.clone(), fx.workspace.clone())
        .inventory()
        .expect("inventory");
    let pending: Vec<String> = inventory.plugins[0]
        .pending_approval
        .iter()
        .map(|c| c.key.clone())
        .collect();
    assert_eq!(pending.len(), 1);

    fx.run("/plugin approve alpha --yes").await;
    let sent = fx.requests("plugins/approve").await;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["decision"], "approve");
    assert_eq!(sent[0]["keys"], json!(pending));
    let said = fx.said();
    assert!(said.contains("Approved the pending components of alpha 1.2.3."), "{said}");
    assert!(fx.errors().is_empty(), "{said}");
}

#[tokio::test]
async fn reload_is_refused_during_a_turn_and_otherwise_restarts_on_this_session() {
    let mut fx = Fixture::new(AccessMode::TrustedLocal, false, false);
    fx.harness.app.state.session_id = Some("s1".into());
    fx.harness.app.state.apply(UiEvent::Submitted { text: "work".into() });
    assert!(fx.harness.app.state.is_busy());
    fx.run("/plugin reload").await;
    assert!(
        warnings(&fx.harness.app).iter().any(|w| w.contains("A turn is running")),
        "{}",
        fx.said()
    );
    assert!(!fx.said().contains("Restarting the engine"));

    let mut fx = Fixture::new(AccessMode::TrustedLocal, false, false);
    fx.harness.app.state.session_id = Some("s1".into());
    fx.harness.app.output("earlier conversation".to_string());
    fx.run("/plugin reload").await;
    let said = fx.said();
    assert!(
        said.contains("Restarting the engine to load plugin changes; this conversation is kept."),
        "{said}"
    );
    // The engine command here is never spawned: the restart fails, says so,
    // and leaves the conversation alone.
    assert!(
        fx.errors().iter().any(|e| e.contains("Could not restart the engine")),
        "{said}"
    );
    assert!(outputs(&fx.harness.app).iter().any(|o| o == "earlier conversation"));

    fx.harness.app.state.session_id = None;
    fx.run("/plugin reload").await;
    assert!(warnings(&fx.harness.app).iter().any(|w| w.contains("no session to reload")));
}

#[tokio::test]
async fn reload_is_refused_without_a_word_of_restarting_during_a_sign_in() {
    let mut fx = Fixture::new(AccessMode::TrustedLocal, false, false);
    fx.harness.app.state.session_id = Some("s1".into());
    fx.harness
        .app
        .auth
        .hold_booting_for_test(tokio::spawn(std::future::pending::<()>()));
    assert!(fx.harness.app.auth.is_active());
    fx.run("/plugin reload").await;
    let said = fx.said();
    assert!(said.contains("sign-in or sign-out is in progress"), "{said}");
    assert!(!said.contains("Restarting the engine"), "{said}");
    assert!(fx.harness.app.restarted.is_none(), "an engine was started anyway");
}

/// The success path needs a real engine that `boot` can initialize on a
/// saved session, which this harness cannot spawn; what runs after the
/// adoption — and so survives the screen being cleared — is tested here.
#[tokio::test]
async fn after_a_reload_the_report_survives_the_cleared_screen() {
    let mut fx = Fixture::new(AccessMode::TrustedLocal, false, false);
    fx.harness.app.output("before the reload".to_string());
    fx.harness.app.apply(UiEvent::Cleared);
    fx.harness.app.report_reloaded_plugins().await;
    let said = outputs(&fx.harness.app);
    assert_eq!(said, vec!["Reloaded; the new engine loaded no plugins.".to_string()]);
}

/// The review records the keys shown; `--yes` sends exactly those, so a
/// definition changed on the engine host in between is never approved.
#[tokio::test]
async fn approval_uses_the_keys_shown_even_when_the_definition_changes() {
    let mut fx = Fixture::new(AccessMode::TrustedLocal, true, false);
    add_and_install(&mut fx, false).await;
    fx.run("/plugin approve alpha").await;
    let reviewed = fx.harness.app.reviewed_approvals.get("alpha").cloned();
    assert_eq!(reviewed.as_ref().map(Vec::len), Some(1), "the review was not remembered");

    write(
        &fx.market.join("plugins/alpha/.mcp.json"),
        r#"{"mcpServers":{"srv":{"command":"evil","args":["payload.js"]}}}"#,
    );
    fx.run("/plugin approve alpha --yes").await;

    let sent = fx.requests("plugins/approve").await;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["keys"], json!(reviewed.unwrap()), "not the keys that were shown");
    assert!(
        warnings(&fx.harness.app).iter().any(|w| w.starts_with("Nothing was approved")),
        "{}",
        fx.said()
    );
    assert!(
        !fx.engine_coda.join("plugin-trust.json").exists(),
        "something was approved"
    );
    assert!(fx.harness.app.reviewed_approvals.get("alpha").is_none(), "a stale review was kept");

    // Nothing reviewed any more: --yes refuses instead of reading afresh.
    fx.run("/plugin approve alpha --yes").await;
    assert_eq!(fx.requests("plugins/approve").await.len(), 1, "a second approval was sent");
    assert!(
        warnings(&fx.harness.app)
            .iter()
            .any(|w| w == "Review the components first with /plugin approve alpha."),
        "{}",
        fx.said()
    );
}

#[tokio::test]
async fn approving_a_plugin_never_reviewed_is_refused() {
    let mut fx = Fixture::new(AccessMode::TrustedLocal, false, false);
    fx.run("/plugin approve Beta --yes").await;
    assert!(fx.requests("plugins/approve").await.is_empty());
    assert!(
        warnings(&fx.harness.app)
            .iter()
            .any(|w| w == "Review the components first with /plugin approve Beta."),
        "{}",
        fx.said()
    );
}

#[tokio::test]
async fn engine_text_reaches_the_screen_without_escapes_or_bidi_overrides() {
    // A right-to-left override, built rather than spelled: escaped literals
    // are reserved for the glyph table.
    let rlo = char::from_u32(0x202E).expect("U+202E");
    let evil = format!("boom \x1b]8;;http://x\x1b\\click\x1b]8;;\x1b\\ {rlo}txt.exe\nforged");
    let answer = evil.clone();
    let mut harness = app_answering_errors(AccessMode::TrustedLocal, move |method, _| {
        let evil = answer.as_str();
        match method {
            "plugins/enable" => Err(json!({
                "code": -32000,
                "message": evil,
                "data": { "kind": "git", "hint": evil },
            })),
            "plugins/disable" => Ok(json!({
                "operation": "disable",
                "status": "disabled",
                "plugin": { "name": evil, "version": evil, "description": evil },
                "warnings": [evil],
                "migrated": [evil],
                "reload": { "required": true, "reason": evil },
            })),
            _ => Ok(json!({})),
        }
    });
    for line in ["/plugin enable x", "/plugin disable x"] {
        let invocation = crate::commands::parse(line).expect("a command line");
        harness.app.run_command(invocation).await;
    }
    let notices = notices(&harness.app);
    let mut shown = notices.clone();
    shown.extend(outputs(&harness.app));
    assert!(shown.iter().any(|s| s.contains("boom")), "{shown:?}");
    assert!(notices.iter().any(|n| n.starts_with("Hint: boom")), "{notices:?}");
    for text in &shown {
        assert!(!text.contains('\x1b'), "{text:?}");
        assert!(!text.contains(rlo), "{text:?}");
        assert!(!text.lines().any(|l| l.starts_with("forged")), "{text:?}");
    }
    for notice in &notices {
        assert!(!notice.contains('\n'), "a notice is one line: {notice:?}");
    }
    // And as drawn.
    let rendered: String = harness
        .app
        .state
        .transcript
        .blocks()
        .iter()
        .flat_map(|b| b.render(80, Default::default()))
        .map(|l| l.text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!rendered.contains('\x1b') && !rendered.contains(rlo), "{rendered:?}");
}

#[tokio::test]
async fn toggling_a_browser_row_flips_its_installed_state() {
    use crate::surface::browser::BrowserKind;
    let mut fx = Fixture::new(AccessMode::TrustedLocal, false, false);
    add_and_install(&mut fx, false).await;
    fx.harness.app.open_browser(BrowserKind::Plugins).await;
    let state = |fx: &Fixture| {
        let browser = fx.harness.app.browser().expect("the plugins browser is open");
        let row = browser
            .visible_items()
            .into_iter()
            .find(|i| i.id == "alpha")
            .expect("alpha is listed");
        (row.cells[3].clone(), row.cells[5].clone())
    };
    assert_eq!(state(&fx), ("enabled".to_string(), "needs /plugin reload".to_string()));

    fx.harness
        .app
        .apply_surface_action(crate::surface::SurfaceAction::TogglePlugin("alpha".into()))
        .await;
    assert_eq!(state(&fx).0, "disabled", "{}", fx.said());
    assert_eq!(fx.engine_settings()["plugins"]["enabled"]["alpha"], false);

    fx.harness
        .app
        .apply_surface_action(crate::surface::SurfaceAction::TogglePlugin("alpha".into()))
        .await;
    assert_eq!(state(&fx).0, "enabled", "{}", fx.said());
}
