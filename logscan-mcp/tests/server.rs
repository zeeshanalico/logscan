//! Starts the real `logscan-mcp` binary and talks to it with an MCP client.

use std::io::Write;

use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::service::RunningService;
use rmcp::transport::TokioChildProcess;
use rmcp::{RoleClient, ServiceExt};
use serde_json::{json, Value};
use tempfile::NamedTempFile;

type Client = RunningService<RoleClient, ()>;

async fn connect() -> Client {
    let command = tokio::process::Command::new(env!("CARGO_BIN_EXE_logscan-mcp"));
    ().serve(TokioChildProcess::new(command).unwrap())
        .await
        .unwrap()
}

/// 2,000 routine lines, one panic, and one line that is not valid UTF-8.
fn sample_log() -> NamedTempFile {
    let mut f = NamedTempFile::new().unwrap();
    for i in 0..2_000 {
        writeln!(f, "t INFO GET /users/{i} 200 {}ms", i % 50).unwrap();
    }
    writeln!(
        f,
        "t FATAL worker panic: index out of range at src/handler.rs:88"
    )
    .unwrap();
    f.write_all(b"t WARN bad bytes \xff\xfe\n").unwrap();
    f
}

async fn call(client: &Client, tool: &'static str, args: Value) -> CallToolResult {
    let args = args.as_object().unwrap().clone();
    client
        .call_tool(CallToolRequestParams::new(tool).with_arguments(args))
        .await
        .unwrap()
}

fn text(result: &CallToolResult) -> &str {
    &result.content[0].as_text().unwrap().text
}

#[tokio::test]
async fn lists_both_tools() {
    let client = connect().await;
    let tools = client.list_all_tools().await.unwrap();
    let mut names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
    names.sort();
    assert_eq!(names, ["show", "summarize"]);
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn summarize_then_show_finds_the_panic() {
    let log = sample_log();
    let client = connect().await;

    let result = call(&client, "summarize", json!({ "file": log.path() })).await;
    assert_ne!(result.is_error, Some(true));
    assert!(text(&result).starts_with("2,002 lines -> 3 patterns"));

    let result = call(
        &client,
        "summarize",
        json!({ "file": log.path(), "json": true }),
    )
    .await;
    let summary: Value = serde_json::from_str(text(&result)).unwrap();
    let panic = summary["frequent"]
        .as_array()
        .unwrap()
        .iter()
        .chain(summary["rare"].as_array().unwrap())
        .find(|p| p["template"].as_str().unwrap().contains("panic"))
        .unwrap();

    // Ids are accepted with the brackets that the text summary prints.
    let id = format!("[{}]", panic["id"].as_str().unwrap());
    let result = call(&client, "show", json!({ "file": log.path(), "id": id })).await;
    assert_ne!(result.is_error, Some(true));
    assert!(text(&result).contains("1x  t FATAL worker panic"));
    assert!(text(&result).contains("first seen at line 2001"));
    assert!(text(&result)
        .ends_with("  t FATAL worker panic: index out of range at src/handler.rs:88\n"));
    client.cancel().await.unwrap();
}

/// Windows PowerShell 5.1 writes this for `>`.
#[tokio::test]
async fn utf16_log_is_read() {
    let mut log = NamedTempFile::new().unwrap();
    let content = "\u{feff}t INFO started\r\nt FATAL worker panic\r\n";
    let bytes: Vec<u8> = content.encode_utf16().flat_map(u16::to_le_bytes).collect();
    log.write_all(&bytes).unwrap();

    let client = connect().await;
    let result = call(&client, "summarize", json!({ "file": log.path() })).await;
    assert!(text(&result).contains("!! t FATAL worker panic\n"));
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn show_returns_the_requested_number_of_lines() {
    let log = sample_log();
    let client = connect().await;
    let result = call(
        &client,
        "summarize",
        json!({ "file": log.path(), "json": true }),
    )
    .await;
    let summary: Value = serde_json::from_str(text(&result)).unwrap();
    let id = &summary["frequent"][0]["id"];

    for (args, expected) in [
        (json!({ "file": log.path(), "id": id }), 5),
        (json!({ "file": log.path(), "id": id, "count": 12 }), 12),
    ] {
        let result = call(&client, "show", args).await;
        let examples = text(&result)
            .lines()
            .filter(|l| l.starts_with("  "))
            .count();
        assert_eq!(examples, expected);
    }
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn bad_input_is_a_tool_error_and_the_server_survives() {
    let log = sample_log();
    let dir = tempfile::tempdir().unwrap();
    let client = connect().await;

    for (tool, args, message) in [
        (
            "summarize",
            json!({ "file": dir.path().join("missing.log") }),
            "missing.log",
        ),
        ("summarize", json!({ "file": "-" }), "stdin"),
        (
            "summarize",
            json!({ "file": dir.path() }),
            "not a regular file",
        ),
        (
            "summarize",
            json!({ "file": log.path(), "similarity": 1.5 }),
            "between 0.0 and 1.0",
        ),
        (
            "show",
            json!({ "file": log.path(), "id": "00000000" }),
            "no pattern with id 00000000",
        ),
    ] {
        let result = call(&client, tool, args).await;
        assert_eq!(result.is_error, Some(true), "{message}");
        assert!(text(&result).contains(message), "{}", text(&result));
    }

    let result = call(&client, "summarize", json!({ "file": log.path() })).await;
    assert_ne!(result.is_error, Some(true));
    client.cancel().await.unwrap();
}
