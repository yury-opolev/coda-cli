//! The tool server that the client gives to the running engine (`mcp/attach`).
//!
//! The registry asks its live sources at each lookup, so the next request to the model has the new
//! tools. Nothing is restarted.

use std::sync::{Arc, RwLock};
use std::time::Duration;

use coda_mcp::config::McpConnectable;
use coda_mcp::McpClientManager;
use coda_proto::mcp::{McpAttachParams, McpAttachResult, McpAttachedServer};
use coda_tool::{Tool, ToolSource};
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::talk::{BridgeTool, Talk, INSTRUCTIONS};

/// How often a server is looked at that may have died.
const LOOK: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(crate) struct Attached {
    server: RwLock<Option<Running>>,
    /// One change after the other.
    changes: tokio::sync::Mutex<()>,
    /// The engine ends: nothing starts any more.
    stopping: CancellationToken,
    /// The sessions that the bridge listed. They outlive the server.
    talk: Arc<Talk>,
}

struct Running {
    manager: Arc<McpClientManager>,
    /// Its name, when the client said that it is the bridge.
    bridge: Option<String>,
    /// Ends the look at it.
    _watched: DropGuard,
}

impl Attached {
    /// The instructions about the attached tools; only those of the bridge have some.
    pub(crate) fn instructions(&self) -> Option<String> {
        let server = self.server.read().expect("attached server poisoned");
        server.as_ref()?.bridge.as_ref().map(|_| INSTRUCTIONS.to_owned())
    }

    /// Puts `server` in the place of the attached one; `None` only takes that one away. When the new
    /// one does not start, none is attached.
    pub(crate) async fn replace(&self, params: McpAttachParams) -> McpAttachResult {
        let McpAttachParams { server, is_bridge } = params;
        let _change = self.changes.lock().await;
        let started = match server {
            Some(_) if crate::mcp::mcp_disabled() => Err("MCP is switched off for this engine.".to_owned()),
            Some(server) => self.start(server, is_bridge).await.map(Some),
            None => Ok(None),
        };
        let (running, error) = match started {
            Ok(running) => (running, None),
            Err(why) => (None, Some(why)),
        };
        self.put(running).await;
        let tools = self.tools().iter().map(|tool| tool.name().to_owned()).collect();
        McpAttachResult { ok: error.is_none(), tools, error }
    }

    /// The end of the engine. It does not wait for a server that is starting.
    pub(crate) async fn shutdown(&self) {
        self.stopping.cancel();
        let _change = self.changes.lock().await;
        self.put(None).await;
    }

    async fn start(&self, server: McpAttachedServer, is_bridge: bool) -> Result<Running, String> {
        let McpAttachedServer { name, command, args, env } = server;
        let manager = Arc::new(McpClientManager::new());
        let server = McpConnectable { name: name.clone(), command, args, env };
        let errors = tokio::select! {
            biased;
            () = self.stopping.cancelled() => return Err("The engine is stopping.".to_owned()),
            errors = manager.connect_many(vec![server], None) => errors,
        };
        if let Some(error) = errors.into_iter().next() {
            return Err(error.error.to_string());
        }
        let watch = CancellationToken::new();
        let bridge = is_bridge.then(|| name.clone());
        tokio::spawn(revive(Arc::clone(&manager), name, watch.clone()));
        Ok(Running { manager, bridge, _watched: watch.drop_guard() })
    }

    async fn put(&self, running: Option<Running>) {
        let old = std::mem::replace(&mut *self.server.write().expect("attached server poisoned"), running);
        if let Some(old) = old {
            if let Err(why) = old.manager.shutdown().await {
                tracing::warn!(%why, "the attached tool server did not stop cleanly");
            }
        }
    }

    fn running(&self) -> Option<(Arc<McpClientManager>, Option<String>)> {
        let server = self.server.read().expect("attached server poisoned");
        server.as_ref().map(|running| (Arc::clone(&running.manager), running.bridge.clone()))
    }
}

/// Starts the server again when it died. The model cannot: `restart_mcp_server` knows only the
/// user's own servers.
async fn revive(manager: Arc<McpClientManager>, name: String, ended: CancellationToken) {
    loop {
        tokio::select! {
            () = ended.cancelled() => return,
            () = tokio::time::sleep(LOOK) => {}
        }
        if manager.server_faults().await.is_empty() {
            continue;
        }
        if let Err(why) = manager.restart_server(&name).await {
            tracing::warn!(%why, "the attached tool server did not start again");
        }
    }
}

impl ToolSource for Attached {
    fn tools(&self) -> Vec<Arc<dyn Tool>> {
        let Some((manager, bridge)) = self.running() else { return Vec::new() };
        let tools = manager.tool_source().tools();
        match bridge {
            Some(server) => tools.into_iter().map(|tool| BridgeTool::of(tool, &server, &self.talk)).collect(),
            None => tools,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::{BufRead, Write};

    use serde_json::{json, Value};

    use super::*;

    const FAKE: &str = "CODA_ATTACHED_FAKE";
    /// The server dies at its first call, and leaves this file so that the next one lives.
    const DIES_ONCE: &str = "CODA_ATTACHED_DIES_ONCE";

    /// This test program again, as a server with the tool `tool`, or with several (`a,b`).
    pub(crate) fn server(name: &str, tool: &str) -> McpAttachedServer {
        let args = ["attached::tests::fake_server", "--exact", "--ignored", "--nocapture", "--test-threads=1", "-q"];
        McpAttachedServer {
            name: name.into(),
            command: std::env::current_exe().unwrap().to_string_lossy().into_owned(),
            args: args.map(str::to_owned).to_vec(),
            env: [(FAKE.to_owned(), tool.to_owned())].into(),
        }
    }

    #[test]
    #[ignore = "the fake server's process"]
    fn fake_server() {
        let Ok(tools) = std::env::var(FAKE) else { return };
        if tools == "hangs" {
            std::thread::sleep(std::time::Duration::from_secs(60));
        }
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            let Ok(asked) = serde_json::from_str::<Value>(&line) else { continue };
            let result = match asked["method"].as_str() {
                Some("initialize") => json!({
                    "protocolVersion": "2025-06-18", "capabilities": {}, "serverInfo": { "name": "fake", "version": "1" },
                }),
                Some("tools/list") => {
                    let tool = |name| json!({ "name": name, "description": "", "inputSchema": { "type": "object" } });
                    json!({ "tools": tools.split(',').map(tool).collect::<Vec<_>>() })
                }
                Some("tools/call") => {
                    if let Some(file) = std::env::var_os(DIES_ONCE).filter(|file| !std::path::Path::new(file).exists()) {
                        std::fs::write(file, "").unwrap();
                        std::process::exit(3);
                    }
                    // As `tool_result` of push-messenger's push-bridge writes them.
                    let result = match asked["params"]["name"].as_str() {
                        Some("list_sessions") => json!({
                            "code": "done",
                            "detail": "@bob \"Shop\" on desk: online\n@carol \"Mail\" on laptop: offline",
                        }),
                        _ => json!({ "code": "done", "detail": "sent", "conversation": "c-1" }),
                    };
                    json!({ "content": [{ "type": "text", "text": result.to_string() }], "isError": false })
                }
                _ => json!({}),
            };
            if asked.get("id").is_some() {
                let mut out = std::io::stdout();
                writeln!(out, "{}", json!({ "jsonrpc": "2.0", "id": asked["id"], "result": result })).unwrap();
                out.flush().unwrap();
            }
        }
        std::process::exit(0);
    }

    fn given(server: McpAttachedServer) -> McpAttachParams {
        McpAttachParams { server: Some(server), is_bridge: false }
    }

    fn names(attached: &Attached) -> Vec<String> {
        attached.tools().iter().map(|tool| tool.name().to_owned()).collect()
    }

    #[tokio::test]
    async fn the_tools_come_and_go_while_the_engine_runs() {
        let attached = Attached::default();
        assert!(names(&attached).is_empty());
        let result = attached.replace(given(server("push", "list_sessions"))).await;
        assert_eq!((result.ok, result.error), (true, None));
        assert_eq!(result.tools, ["mcp__push_list_sessions"]);
        assert_eq!(names(&attached), result.tools);

        let result = attached.replace(given(server("push", "send_message"))).await;
        assert!(result.ok);
        assert_eq!(names(&attached), ["mcp__push_send_message"]);

        assert!(attached.replace(McpAttachParams::default()).await.ok);
        assert!(names(&attached).is_empty());
        assert!(attached.replace(McpAttachParams::default()).await.ok);
    }

    #[tokio::test]
    async fn a_server_that_does_not_start_leaves_no_tools_and_says_why() {
        let attached = Attached::default();
        attached.replace(given(server("push", "list_sessions"))).await;
        let mut broken = server("push", "list_sessions");
        broken.command = "no-such-program-for-coda".into();
        broken.env.insert("TOKEN".into(), "s3cret".into());
        let result = attached.replace(given(broken)).await;
        assert!(!result.ok && result.tools.is_empty());
        let why = result.error.unwrap();
        assert!(!why.is_empty() && !why.contains("s3cret"), "{why}");
        assert!(names(&attached).is_empty());
    }

    #[tokio::test]
    async fn the_end_of_the_engine_waits_for_no_slow_server_and_nothing_starts_after_it() {
        let attached = Arc::new(Attached::default());
        let slow = Arc::clone(&attached);
        let slow = tokio::spawn(async move { slow.replace(given(server("push", "hangs"))).await });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let end = tokio::time::timeout(std::time::Duration::from_secs(5), attached.shutdown());
        end.await.expect("no waiting for the slow server");
        assert!(!slow.await.unwrap().ok);
        assert!(!attached.replace(given(server("push", "list_sessions"))).await.ok);
        assert!(names(&attached).is_empty());
    }

    #[tokio::test]
    async fn a_server_that_dies_is_started_again() {
        let dir = tempfile::tempdir().unwrap();
        let attached = Attached::default();
        let mut dies = server("push", "list_sessions");
        dies.env.insert(DIES_ONCE.into(), dir.path().join("died").to_string_lossy().into_owned());
        assert!(attached.replace(given(dies)).await.ok);
        let (manager, _) = attached.running().unwrap();
        let nothing = json!({});
        let call = || manager.call_tool("push", "list_sessions", &nothing);
        assert!(call().await.is_err());
        let healed = async {
            while call().await.is_err() {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(15), healed).await.expect("started again");
    }
}
