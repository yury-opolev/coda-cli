//! The bridge's tools for the engine: an MCP server with which the session lists and writes to
//! the user's other sessions.
//!
//! A running engine takes no new server, so it gets this one with a restart. It then reads a copy
//! of the user's list with the server in it, and the project's file is never touched. The token is
//! in the engine's environment only, and the copy names the variable.

use std::path::PathBuf;

use coda_client::EngineCommand;
use serde_json::{json, Map, Value};

use crate::config::{read_json, ConfigError, Paths};

/// The engine reads the user's list from this folder.
const LIST_FOLDER: &str = "CODA_USER_MCP_DIR";
/// Each value is in a variable with this prefix.
const PREFIX: &str = "CODA_REMOTE_";

/// `command` with the server of `attach/tools`. Writes the copy, new each time, because the user
/// may have changed the list.
pub fn engine_with_tools(paths: &Paths, command: &EngineCommand, server: &Value) -> Result<EngineCommand, String> {
    let name = server.get("name").and_then(Value::as_str).filter(|name| !name.is_empty());
    let name = name.ok_or("push-agent-bridge offered no usable tools.")?;
    let (mut command, mut names) = (command.clone(), Map::new());
    for (key, value) in server.get("env").and_then(Value::as_object).into_iter().flatten() {
        let variable = format!("{PREFIX}{key}");
        names.insert(key.clone(), json!(format!("${{{variable}}}")));
        command = command.env(variable, value.as_str().unwrap_or_default());
    }
    let entry = json!({ "command": server["command"], "args": server["args"], "env": names });
    let folder = write_list(paths, name, entry).map_err(|error| format!("The list of MCP servers: {error}"))?;
    Ok(command.env(LIST_FOLDER, folder))
}

fn write_list(paths: &Paths, name: &str, entry: Value) -> Result<PathBuf, ConfigError> {
    let mut list = read_json(&paths.user_mcp())?;
    if !list.is_object() {
        list = json!({});
    }
    if !list["mcpServers"].is_object() {
        list["mcpServers"] = json!({});
    }
    list["mcpServers"][name] = entry;
    let folder = paths.user_root.join("remote");
    let file = folder.join(".mcp.json");
    let failed = |source| ConfigError::Write { path: file.clone(), source };
    std::fs::create_dir_all(&folder).map_err(failed)?;
    // Another session may read the file now: it is replaced, never half written.
    let new = folder.join(format!(".mcp.{}.tmp", std::process::id()));
    let written = std::fs::write(&new, list.to_string()).and_then(|()| std::fs::rename(&new, &file));
    if let Err(source) = written {
        let _ = std::fs::remove_file(&new);
        return Err(failed(source));
    }
    Ok(folder)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_engine_gets_the_users_servers_and_the_token_is_in_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().join("shop")).with_user_root(dir.path().join("user"));
        std::fs::create_dir_all(&paths.user_root).unwrap();
        let users = json!({ "mcpServers": { "docs": { "command": "docs-mcp" }, "push": { "command": "old" } } });
        std::fs::write(paths.user_mcp(), users.to_string()).unwrap();
        let server = json!({
            "name": "push", "command": "C:\\p\\bridge.exe", "args": ["tools-mcp"],
            "env": { "PUSH_TOOLS_TOKEN": "s3cret-token", "PUSH_TOOLS_ENDPOINT": "127.0.0.1:5" },
        });
        let command = EngineCommand::new("coda").arg("serve");
        let command = engine_with_tools(&paths, &command, &server).unwrap();

        let folder = paths.user_root.join("remote");
        let text = std::fs::read_to_string(folder.join(".mcp.json")).unwrap();
        assert!(!text.contains("s3cret-token"));
        let list: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(list["mcpServers"]["docs"]["command"], "docs-mcp");
        assert_eq!(list["mcpServers"]["push"]["command"], "C:\\p\\bridge.exe");
        assert_eq!(list["mcpServers"]["push"]["env"]["PUSH_TOOLS_TOKEN"], "${CODA_REMOTE_PUSH_TOOLS_TOKEN}");
        assert!(command.env.contains(&("CODA_REMOTE_PUSH_TOOLS_TOKEN".into(), "s3cret-token".into())));
        assert!(command.env.contains(&(LIST_FOLDER.into(), folder.into())));
        assert_eq!(std::fs::read_to_string(paths.user_mcp()).unwrap(), users.to_string());
        assert!(!dir.path().join("shop").exists());
    }

    #[test]
    fn a_broken_list_is_not_replaced_by_one_without_the_users_servers() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().join("shop")).with_user_root(dir.path().join("user"));
        std::fs::create_dir_all(&paths.user_root).unwrap();
        std::fs::write(paths.user_mcp(), "{ broken").unwrap();
        let server = json!({ "name": "push", "command": "b", "args": [], "env": {} });
        assert!(engine_with_tools(&paths, &EngineCommand::new("coda"), &server).is_err());
        assert!(!paths.user_root.join("remote").exists());
    }
}
