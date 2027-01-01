//! The permission rules of a real `settings.json`, in a real headless run without approvals.

coda_test_home::guard!();

mod support;

use std::time::Duration;

use serde_json::{json, Value};
use support::{message_start, scripted_provider, sse_event, text_turn, Sandbox};

fn command_turn(command: &str) -> String {
    let input = json!({ "command": command }).to_string();
    let call = json!({ "type": "tool_use", "id": "toolu_1", "name": "run_command", "input": {} });
    message_start()
        + &sse_event("content_block_start", json!({ "type": "content_block_start", "index": 0, "content_block": call }))
        + &sse_event(
            "content_block_delta",
            json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "input_json_delta", "partial_json": input } }),
        )
        + &sse_event("content_block_stop", json!({ "type": "content_block_stop", "index": 0 }))
        + &sse_event(
            "message_delta",
            json!({ "type": "message_delta", "delta": { "stop_reason": "tool_use" }, "usage": { "output_tokens": 5 } }),
        )
        + &sse_event("message_stop", json!({ "type": "message_stop" }))
}

/// Runs `coda run` with these `permissions`. The model wants one command. What the person reads, and what the
/// model got for its command.
async fn run(permissions: Value, mode: &[&str], command: &str) -> (std::process::Output, String) {
    let sandbox = Sandbox::new();
    let settings = sandbox.home.path().join(".coda");
    std::fs::create_dir_all(&settings).unwrap();
    std::fs::write(settings.join("settings.json"), json!({ "permissions": permissions }).to_string()).unwrap();
    let provider = scripted_provider(vec![command_turn(command), text_turn("finished")]).await;
    let mut coda = tokio::process::Command::new(support::coda_exe());
    coda.current_dir(sandbox.cwd.path()).kill_on_drop(true);
    for name in support::scrubbed_env_vars() {
        coda.env_remove(name);
    }
    coda.env("CODA_HOME", sandbox.home.path())
        .env("CODA_SERVE_DISABLE_MCP", "1")
        .env("CODA_SERVE_API_KEY", "fake-test-key")
        .env("CODA_SERVE_ENDPOINT", &provider.endpoint)
        .args(["run", "--json", "--prompt", "do it"])
        .args(mode);
    let output = tokio::time::timeout(Duration::from_secs(60), coda.output()).await.expect("in time").unwrap();
    let last: Value = serde_json::from_str(provider.requests().last().unwrap()).unwrap();
    (output, last["messages"].as_array().unwrap().last().unwrap().to_string())
}

#[tokio::test]
async fn a_deny_rule_stops_a_command_without_approvals_and_the_run_goes_on() {
    let permissions = json!({ "allow": ["run_command"], "deny": ["run_command(echo secret*)", "write_file(x"] });
    let (output, result) = run(permissions, &["--yolo"], "echo one; echo secret-word").await;
    let told = String::from_utf8_lossy(&output.stderr);
    assert!(result.contains("Permission denied by a rule"), "{result}");
    assert!(told.contains("Refused by the rule run_command(echo secret*)"), "{told}");
    assert!(told.contains("write_file(x"), "the broken rule is told of: {told}");
    let answer: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(output.status.success() && answer["ok"] == true && answer["reply"] == "finished", "{answer} {told}");
}

#[tokio::test]
async fn an_allow_rule_lets_a_command_run_where_nobody_can_be_asked() {
    for (allow, runs) in [("run_command(echo *)", true), ("run_command(git *)", false)] {
        let (output, result) = run(json!({ "allow": [allow] }), &[], "echo one-word").await;
        assert_eq!(result.contains("one-word"), runs, "{result}");
        assert_eq!(String::from_utf8_lossy(&output.stderr), "", "nothing to tell");
    }
}
