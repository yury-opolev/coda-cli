//! Host-level tests for the plugin management RPCs: a real [`ServeHost`]
//! with a temporary plugin home, driven through [`dispatch`], answering the
//! approval question like a client would.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use coda_proto::{FrameDecoder, RequestId};
use serde_json::{json, Value};
use tokio::sync::mpsc;

use super::test_support::{plugin, write};
use crate::dispatch::{dispatch, CancelRequestParams, RpcError, ServeBackend};
use crate::host::{ServeHost, StartupOptions};
use crate::mcp::McpBundle;
use crate::prompts::PromptChannel;
use crate::sink::ServeSink;

struct Fixture {
    _home: tempfile::TempDir,
    _ws: tempfile::TempDir,
    _market: tempfile::TempDir,
    coda: PathBuf,
    market: PathBuf,
    host: Arc<ServeHost>,
    channel: Arc<PromptChannel>,
    rx: mpsc::UnboundedReceiver<Vec<u8>>,
    decoder: FrameDecoder,
}

/// A directory marketplace `m` offering `alpha`: a skill plus an MCP server
/// (an executable component that needs approval).
fn marketplace(dir: &Path) {
    let root = dir.join("plugins/alpha");
    plugin(&root, "alpha");
    write(
        &root.join(".mcp.json"),
        r#"{"mcpServers":{"srv":{"command":"node","args":["server.js"]}}}"#,
    );
    write(
        &dir.join(".claude-plugin/marketplace.json"),
        r#"{"name":"m","plugins":[{"name":"alpha","source":"./plugins/alpha"}]}"#,
    );
}

impl Fixture {
    fn new(with_plugin_home: bool) -> Self {
        Self::with_channel(with_plugin_home, None)
    }

    fn with_channel(with_plugin_home: bool, timeout: Option<Duration>) -> Self {
        let home = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let market = tempfile::tempdir().unwrap();
        marketplace(market.path());
        let coda = home.path().join(".coda");
        let (tx, rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sink = Arc::new(ServeSink::new(tx.clone()));
        let channel = Arc::new(PromptChannel::with_timeout_for_test(
            tx,
            "test-engine",
            timeout,
        ));
        let host = ServeHost::new_with_optional_client_and_mcp(
            None,
            sink,
            Arc::clone(&channel),
            ws.path().to_string_lossy().into_owned(),
            McpBundle::disabled(),
            StartupOptions {
                plugin_home: with_plugin_home.then(|| coda.clone()),
                ..Default::default()
            },
            None,
            None,
        );
        Self {
            market: market.path().to_path_buf(),
            coda,
            host,
            channel,
            rx,
            decoder: FrameDecoder::new(),
            _home: home,
            _ws: ws,
            _market: market,
        }
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let params = (!params.is_null()).then_some(params);
        dispatch(method, params, self.host.as_ref()).await
    }

    async fn add_marketplace(&self) {
        self.call(
            "marketplaces/add",
            json!({"source": self.market.to_string_lossy(), "id": "m", "kind": "directory"}),
        )
        .await
        .expect("marketplaces/add");
    }

    fn spawn(
        &self,
        method: &'static str,
        params: Value,
    ) -> tokio::task::JoinHandle<Result<Value, RpcError>> {
        let host = Arc::clone(&self.host);
        tokio::spawn(async move { dispatch(method, Some(params), host.as_ref()).await })
    }

    /// The next `request/question` the engine wrote: `(id, requestId, params)`.
    async fn next_question(&mut self) -> (i64, String, Value) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            while let Ok(Some(frame)) = self.decoder.next_frame() {
                let msg: Value = serde_json::from_slice(&frame).unwrap();
                if msg["method"] == "request/question" {
                    let params = msg["params"].clone();
                    return (
                        msg["id"].as_i64().unwrap(),
                        params["requestId"].as_str().unwrap().to_owned(),
                        params,
                    );
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no request/question was issued"
            );
            match self.rx.try_recv() {
                Ok(bytes) => self.decoder.feed(&bytes),
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    }

    fn answer(&self, id: i64, answer: &str) {
        self.channel
            .route_response(&RequestId::Number(id), Ok(json!({"answer": answer})));
    }

    fn trust_file(&self) -> PathBuf {
        self.coda.join("plugin-trust.json")
    }
}

async fn finish(task: tokio::task::JoinHandle<Result<Value, RpcError>>) -> Result<Value, RpcError> {
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("the operation must not hang")
        .expect("task")
}

#[tokio::test]
async fn install_without_prompting_reports_the_pending_components() {
    let fx = Fixture::new(true);
    fx.add_marketplace().await;
    let r = fx
        .call("plugins/install", json!({"source": "alpha@m"}))
        .await
        .unwrap();
    assert_eq!(r["status"], "approvalRequired", "{r}");
    assert_eq!(r["approval"]["state"], "pending");
    let pending = &r["approval"]["pending"][0];
    assert_eq!(pending["label"], "mcpServer:srv");
    assert!(pending["key"].as_str().is_some_and(|k| !k.is_empty()));
    assert!(!fx.trust_file().exists(), "nothing is approved implicitly");
    assert_eq!(r["reload"]["required"], true);
}

#[tokio::test]
async fn prompting_and_approving_records_exactly_the_keys_shown() {
    let mut fx = Fixture::new(true);
    fx.add_marketplace().await;
    let task = fx.spawn(
        "plugins/install",
        json!({"source": "alpha@m", "approval": "prompt"}),
    );
    let (id, _, params) = fx.next_question().await;
    let question = params["question"].as_str().unwrap();
    assert!(
        question.contains("alpha") && question.contains("marketplace:m"),
        "{question}"
    );
    assert!(
        question.contains("mcpServer:srv") && question.contains("server.js"),
        "{question}"
    );
    assert!(question.contains("engine host"), "{question}");
    assert_eq!(params["options"], json!(["Approve", "Deny"]));
    fx.answer(id, "approve");
    let r = finish(task).await.unwrap();
    assert_eq!(r["operation"], "install");
    assert_eq!(r["status"], "approved", "{r}");
    assert_eq!(r["approval"]["state"], "approved");
    assert_eq!(r["approval"]["approved"], json!(["mcpServer:srv"]));
    assert_eq!(r["plugin"]["trust"], "approved");
    let trust = std::fs::read_to_string(fx.trust_file()).expect("approval recorded");
    let status = fx.call("plugins/inventory", Value::Null).await.unwrap();
    assert_eq!(status["plugins"][0]["pendingApproval"], json!([]));
    assert!(!trust.is_empty());
}

#[tokio::test]
async fn answering_deny_records_nothing() {
    let mut fx = Fixture::new(true);
    fx.add_marketplace().await;
    let task = fx.spawn(
        "plugins/install",
        json!({"source": "alpha@m", "approval": "prompt"}),
    );
    let (id, _, _) = fx.next_question().await;
    fx.answer(id, "Deny");
    let r = finish(task).await.unwrap();
    assert_eq!(r["status"], "denied", "{r}");
    assert_eq!(r["approval"]["state"], "denied");
    assert_eq!(r["approval"]["pending"][0]["label"], "mcpServer:srv");
    assert!(!fx.trust_file().exists());
    assert_eq!(r["plugin"]["enabled"], true, "the install itself stands");
}

#[tokio::test]
async fn cancel_request_is_a_dismissal_and_records_nothing() {
    let mut fx = Fixture::new(true);
    fx.add_marketplace().await;
    let task = fx.spawn(
        "plugins/install",
        json!({"source": "alpha@m", "approval": "prompt"}),
    );
    let (_, handle, _) = fx.next_question().await;
    fx.host
        .session_cancel_request(CancelRequestParams {
            request_id: handle,
            reason: None,
        })
        .await
        .unwrap();
    let r = finish(task).await.unwrap();
    // `session/cancelRequest` is the engine's "declined" signal.
    assert_eq!(r["status"], "denied", "{r}");
    assert!(!fx.trust_file().exists());
}

#[tokio::test]
async fn a_disconnect_cancels_the_approval() {
    let mut fx = Fixture::new(true);
    fx.add_marketplace().await;
    let task = fx.spawn(
        "plugins/install",
        json!({"source": "alpha@m", "approval": "prompt"}),
    );
    fx.next_question().await;
    fx.channel.fail_all_pending();
    let r = finish(task).await.unwrap();
    assert_eq!(r["status"], "cancelled", "{r}");
    assert_eq!(r["approval"]["state"], "cancelled");
    assert!(!fx.trust_file().exists());
}

#[tokio::test]
async fn a_request_timeout_cancels_the_approval() {
    let mut fx = Fixture::with_channel(true, Some(Duration::from_millis(100)));
    fx.add_marketplace().await;
    let task = fx.spawn(
        "plugins/install",
        json!({"source": "alpha@m", "approval": "prompt"}),
    );
    fx.next_question().await;
    let r = finish(task).await.unwrap();
    assert_eq!(r["approval"]["state"], "cancelled", "{r}");
    assert!(!fx.trust_file().exists());
}

#[tokio::test]
async fn disabled_management_is_not_authorized_and_changes_nothing() {
    let fx = Fixture::new(true);
    write(
        &fx.coda.join("settings.json"),
        r#"{"theme":"x","plugins":{"management":"disabled"}}"#,
    );
    let before = std::fs::read(fx.coda.join("settings.json")).unwrap();
    let err = fx
        .call(
            "marketplaces/add",
            json!({"source": fx.market.to_string_lossy(), "id": "m"}),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, -32001);
    assert_eq!(err.data.as_ref().unwrap()["kind"], "notAuthorized");
    let err = fx
        .call(
            "plugins/approve",
            json!({"name": "alpha", "decision": "prompt"}),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, -32001);
    assert_eq!(
        std::fs::read(fx.coda.join("settings.json")).unwrap(),
        before
    );
    let inv = fx.call("plugins/inventory", Value::Null).await.unwrap();
    assert_eq!(inv["management"]["enabled"], false);
}

#[tokio::test]
async fn without_a_plugin_home_every_method_is_unsupported() {
    let fx = Fixture::new(false);
    let calls = [
        ("plugins/inventory", Value::Null),
        ("plugins/install", json!({"source": "alpha@m"})),
        ("plugins/enable", json!({"name": "alpha"})),
        ("plugins/disable", json!({"name": "alpha"})),
        ("plugins/update", Value::Null),
        ("plugins/remove", json!({"name": "alpha"})),
        (
            "plugins/approve",
            json!({"name": "alpha", "decision": "deny"}),
        ),
        ("marketplaces/list", Value::Null),
        ("marketplaces/add", json!({"source": "o/r"})),
        ("marketplaces/update", Value::Null),
        ("marketplaces/remove", json!({"id": "m"})),
    ];
    for (method, params) in calls {
        let err = fx.call(method, params).await.unwrap_err();
        assert_eq!(err.code, -32000, "{method}");
        assert_eq!(
            err.data.as_ref().unwrap()["kind"],
            "unsupported",
            "{method}"
        );
        assert_eq!(err.message, super::rpc::UNAVAILABLE);
    }
}

#[tokio::test]
async fn inventory_reports_that_a_new_install_needs_a_new_engine() {
    let fx = Fixture::new(true);
    fx.add_marketplace().await;
    fx.call("plugins/install", json!({"source": "alpha@m"}))
        .await
        .unwrap();
    let inv = fx.call("plugins/inventory", Value::Null).await.unwrap();
    let alpha = &inv["plugins"][0];
    assert_eq!(alpha["name"], "alpha");
    assert_eq!(alpha["loaded"], false);
    assert_eq!(alpha["requiresNewEngine"], true);
    let list = fx.call("marketplaces/list", Value::Null).await.unwrap();
    assert_eq!(list["marketplaces"][0]["id"], "m");
    assert_eq!(list["marketplaces"][0]["plugins"][0]["installed"], true);
}

#[tokio::test]
async fn approve_by_keys_deny_and_enable_disable_remove() {
    let fx = Fixture::new(true);
    fx.add_marketplace().await;
    let r = fx
        .call("plugins/install", json!({"source": "alpha@m"}))
        .await
        .unwrap();
    let key = r["approval"]["pending"][0]["key"]
        .as_str()
        .unwrap()
        .to_owned();

    let err = fx
        .call("plugins/approve", json!({"name": "alpha"}))
        .await
        .unwrap_err();
    assert_eq!(err.code, -32602, "approve needs the keys shown");
    let r = fx
        .call(
            "plugins/approve",
            json!({"name": "alpha", "decision": "deny"}),
        )
        .await
        .unwrap();
    assert_eq!(r["status"], "denied");
    let err = fx
        .call(
            "plugins/approve",
            json!({"name": "alpha", "keys": ["stale"]}),
        )
        .await
        .unwrap_err();
    assert_eq!(err.data.as_ref().unwrap()["kind"], "approvalChanged");
    let r = fx
        .call("plugins/approve", json!({"name": "alpha", "keys": [key]}))
        .await
        .unwrap();
    assert_eq!(r["status"], "approved");
    assert!(fx.trust_file().exists());

    let r = fx
        .call("plugins/disable", json!({"name": "alpha"}))
        .await
        .unwrap();
    assert_eq!(r["status"], "disabled");
    let r = fx
        .call("plugins/enable", json!({"name": "alpha"}))
        .await
        .unwrap();
    assert_eq!(r["status"], "enabled");
    let r = fx
        .call("plugins/remove", json!({"name": "alpha"}))
        .await
        .unwrap();
    assert_eq!(r["operation"], "remove");
    let r = fx
        .call("marketplaces/remove", json!({"id": "m"}))
        .await
        .unwrap();
    assert_eq!(r["operation"], "marketplaceRemove", "{r}");
    let err = fx
        .call("plugins/enable", json!({"name": "ghost"}))
        .await
        .unwrap_err();
    assert_eq!(err.code, -32000);
    assert_eq!(err.data.as_ref().unwrap()["kind"], "unknownPlugin");
}

#[tokio::test]
async fn approve_with_a_prompt_asks_and_records() {
    let mut fx = Fixture::new(true);
    fx.add_marketplace().await;
    fx.call("plugins/install", json!({"source": "alpha@m"}))
        .await
        .unwrap();
    let task = fx.spawn(
        "plugins/approve",
        json!({"name": "alpha", "decision": "prompt"}),
    );
    let (id, _, _) = fx.next_question().await;
    fx.answer(id, "Approve");
    let r = finish(task).await.unwrap();
    assert_eq!(r["operation"], "approve");
    assert_eq!(r["status"], "approved", "{r}");
    assert!(fx.trust_file().exists());
}

#[tokio::test]
async fn an_approval_answered_after_a_drain_began_records_nothing() {
    let mut fx = Fixture::new(true);
    fx.add_marketplace().await;
    let task = fx.spawn(
        "plugins/install",
        json!({"source": "alpha@m", "approval": "prompt"}),
    );
    let (id, _, _) = fx.next_question().await;
    fx.host
        .begin_draining(None, chrono::Utc::now() + chrono::Duration::seconds(60))
        .await
        .unwrap();
    fx.answer(id, "Approve");
    let r = finish(task).await.unwrap();
    assert_eq!(r["status"], "cancelled", "{r}");
    assert_eq!(r["approval"]["state"], "cancelled");
    assert_eq!(r["approval"]["approved"], json!([]));
    assert!(
        r["warnings"][0].as_str().unwrap().contains("restarting"),
        "{r}"
    );
    assert!(!fx.trust_file().exists());
}

#[tokio::test]
async fn definitions_too_long_to_show_are_never_asked_about() {
    let mut fx = Fixture::new(true);
    let root = fx._ws.path().join("long");
    plugin(&root, "long");
    let arg = "a".repeat(5_000);
    write(
        &root.join(".mcp.json"),
        &json!({"mcpServers": {"srv": {"command": "node", "args": [arg]}}}).to_string(),
    );
    let r = tokio::time::timeout(
        Duration::from_secs(10),
        fx.call(
            "plugins/install",
            json!({"source": root.to_string_lossy(), "approval": "prompt"}),
        ),
    )
    .await
    .expect("no question is awaited")
    .unwrap();
    assert_eq!(r["status"], "approvalRequired", "{r}");
    assert_eq!(r["approval"]["state"], "pending");
    let key = r["approval"]["pending"][0]["key"].as_str().unwrap();
    let warning = r["warnings"][0].as_str().unwrap();
    assert!(
        warning.contains("too long to show") && warning.contains("plugins/inventory"),
        "{warning}"
    );
    assert!(warning.contains(key), "{warning}");
    assert!(!fx.trust_file().exists());
    while let Ok(bytes) = fx.rx.try_recv() {
        assert!(
            !String::from_utf8_lossy(&bytes).contains("request/question"),
            "no question is asked"
        );
    }
}

#[tokio::test]
async fn relative_sources_resolve_against_the_workspace() {
    let fx = Fixture::new(true);
    plugin(&fx._ws.path().join("local"), "local");
    let r = fx
        .call("plugins/install", json!({"source": "./local"}))
        .await
        .unwrap();
    assert_eq!(r["plugin"]["name"], "local", "{r}");
}

#[tokio::test]
async fn names_and_ids_are_trimmed() {
    let fx = Fixture::new(true);
    fx.add_marketplace().await;
    fx.call("plugins/install", json!({"source": "alpha@m"}))
        .await
        .unwrap();
    let r = fx
        .call("plugins/disable", json!({"name": " alpha "}))
        .await
        .unwrap();
    assert_eq!(r["status"], "disabled", "{r}");
    let r = fx
        .call("marketplaces/remove", json!({"id": "  m  "}))
        .await
        .unwrap();
    assert_eq!(r["operation"], "marketplaceRemove", "{r}");
    let err = fx
        .call("marketplaces/remove", json!({"id": "  "}))
        .await
        .unwrap_err();
    assert_eq!(err.code, -32602);
}

#[tokio::test]
async fn a_draining_engine_refuses_changes_but_still_reports() {
    let fx = Fixture::new(true);
    fx.host
        .begin_draining(None, chrono::Utc::now() + chrono::Duration::seconds(60))
        .await
        .unwrap();
    let err = fx
        .call(
            "marketplaces/add",
            json!({"source": fx.market.to_string_lossy(), "id": "m"}),
        )
        .await
        .unwrap_err();
    assert_eq!(err, RpcError::restart_pending());
    assert!(fx.call("plugins/inventory", Value::Null).await.is_ok());
    assert!(fx.call("marketplaces/list", Value::Null).await.is_ok());
}
