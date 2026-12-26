//! Starts the real `logscan-mcp` binary and talks to it with an MCP client.

use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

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
async fn lists_all_tools() {
    let client = connect().await;
    let tools = client.list_all_tools().await.unwrap();
    let mut names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
    names.sort();
    assert_eq!(names, ["diff", "show", "summarize", "trace", "watch"]);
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

/// The command line's name for it, `--max-tokens`, would mean nothing to an AI.
#[tokio::test]
async fn the_budget_is_called_by_its_parameter_name() {
    let mut log = NamedTempFile::new().unwrap();
    for word in ["apple", "berry", "cherry", "grape", "lemon", "melon"] {
        writeln!(log, "{} --max-tokens", [word; 40].join(" ")).unwrap();
    }
    let client = connect().await;
    let args = json!({ "file": log.path(), "max_tokens": 400 });
    let result = call(&client, "summarize", args).await;
    assert!(text(&result).contains("raise max_tokens to see"));
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn diff_and_times_read_the_timestamps() {
    let mut log = NamedTempFile::new().unwrap();
    for minute in 0..60 {
        writeln!(log, "2026-12-04T15:{minute:02}:00Z INFO job done").unwrap();
    }
    writeln!(log, "2026-12-04T15:59:30Z FATAL worker panic now").unwrap();
    let client = connect().await;

    let args = json!({ "file": log.path(), "times": true });
    let result = call(&client, "summarize", args).await;
    assert!(text(&result).contains("FATAL worker panic now\n      at 15:59:30\n"));

    let args = json!({ "file": log.path(), "since": "15:30", "json": true });
    let result = call(&client, "diff", args).await;
    let diff: Value = serde_json::from_str(text(&result)).unwrap();
    assert_eq!(diff["new"].as_array().unwrap().len(), 1);
    assert_eq!(diff["more_common"].as_array().unwrap().len(), 0);

    let id = &diff["new"][0]["id"];
    let args = json!({ "file": log.path(), "id": id, "since": "15:30" });
    let result = call(&client, "show", args).await;
    assert!(text(&result).contains("1x since 2026-12-04 15:30:00Z, 0x before"));

    let args = json!({ "file": log.path(), "since": "teatime" });
    let result = call(&client, "diff", args).await;
    assert_eq!(result.is_error, Some(true));
    assert!(text(&result).contains("can't read \"teatime\" as a time"));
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
            "no log files in this folder",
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

#[tokio::test]
async fn several_files_are_read_together() {
    let dir = tempfile::tempdir().unwrap();
    let [api, web] = ["api.log", "web.log"].map(|name| dir.path().join(name));
    std::fs::write(&api, "INFO started\nINFO ready\n").unwrap();
    std::fs::write(&web, "FATAL worker panic\n").unwrap();
    let client = connect().await;

    for args in [
        json!({ "files": [&api, &web] }),
        json!({ "files": [dir.path()] }),
        json!({ "files": dir.path() }),
        json!({ "file": dir.path() }),
    ] {
        let result = call(&client, "summarize", args).await;
        let text = text(&result);
        assert!(text.starts_with("3 lines in 2 files"), "{text}");
        assert!(text.contains("of web.log  !! FATAL worker panic"), "{text}");
    }
    let result = call(&client, "summarize", json!({ "files": [] })).await;
    assert_eq!(result.is_error, Some(true));
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn trace_follows_a_request_through_files() {
    let dir = tempfile::tempdir().unwrap();
    let [api, web] = ["api.log", "web.log"].map(|name| dir.path().join(name));
    std::fs::write(&api, "2026-12-04T15:00:02Z ERROR lost req=ab12\n").unwrap();
    std::fs::write(&web, "2026-12-04T15:00:01Z INFO GET /pay req=ab12\n").unwrap();
    let client = connect().await;

    let args = json!({ "files": dir.path(), "id": "ab12" });
    let result = call(&client, "trace", args).await;
    let text_result = text(&result);
    assert!(text_result.starts_with("ab12: 2 entries in 2 of 2 files, 1 looks like an error"));
    let (first, second) = (text_result.find("web.log:1"), text_result.find("api.log:1"));
    assert!(first.is_some() && first < second, "{text_result}");

    let args = json!({ "files": dir.path(), "id": "ab12", "json": true });
    let result = call(&client, "trace", args).await;
    let request: Value = serde_json::from_str(text(&result)).unwrap();
    assert_eq!(request["entries"][1]["after_ms"], 1_000);

    let args = json!({ "files": dir.path(), "id": "ab1" });
    let result = call(&client, "trace", args).await;
    assert_eq!(result.is_error, Some(true));
    assert!(
        text(&result).contains("Give the whole id"),
        "{}",
        text(&result)
    );
    client.cancel().await.unwrap();
}

/// A pattern can have millions of lines, and all of them would be one tool result.
#[tokio::test]
async fn show_returns_at_most_200_lines_and_says_that_there_are_more() {
    let log = sample_log();
    let client = connect().await;
    let args = json!({ "file": log.path(), "json": true });
    let result = call(&client, "summarize", args).await;
    let summary: Value = serde_json::from_str(text(&result)).unwrap();
    let id = &summary["frequent"][0]["id"];

    let args = json!({ "file": log.path(), "id": id, "count": 1_000_000 });
    let result = call(&client, "show", args).await;
    let shown = text(&result);
    assert_eq!(shown.lines().filter(|l| l.starts_with("  ")).count(), 200);
    assert!(
        shown.ends_with(
            "\n(`count` can be at most 200. The pattern has more lines after these. To see them, \
             call `show` again with `after` set to \"200\".)\n"
        ),
        "{shown}"
    );

    // Nothing is said about `count` when it was not too high.
    let args = json!({ "file": log.path(), "id": id, "count": 200 });
    let result = call(&client, "show", args).await;
    assert!(!text(&result).contains("at most 200"));

    let tools = client.list_all_tools().await.unwrap();
    let show = tools.iter().find(|t| t.name == "show").unwrap();
    let count = &show.input_schema["properties"]["count"]["description"];
    assert!(count.as_str().unwrap().contains("at most 200"), "{count}");
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn filters_choose_the_lines_that_are_read() {
    let mut log = NamedTempFile::new().unwrap();
    for minute in 0..30 {
        let replica = minute % 2 + 1;
        writeln!(
            log,
            "2026-12-04 15:{minute:02}:00 INFO request {minute} served by replica-{replica}"
        )
        .unwrap();
        if minute % 5 == 0 {
            writeln!(
                log,
                "2026-12-04 15:{minute:02}:20 ERROR replica-{replica} lost its connection"
            )
            .unwrap();
        }
    }
    let client = connect().await;
    let with = |filters: Value| {
        let mut args = json!({ "files": log.path(), "json": true });
        args.as_object_mut()
            .unwrap()
            .extend(filters.as_object().unwrap().clone());
        args
    };
    for (filters, expected) in [
        (json!({}), 36),
        (json!({ "grep": "replica-2" }), 18),
        (json!({ "grep": ["request 3 ", "request 4 "] }), 2),
        (json!({ "exclude": ["INFO"] }), 6),
        (json!({ "level": "error" }), 6),
        (json!({ "from": "15:10", "until": "15:20" }), 12),
        (json!({ "times": true, "until": "15:10" }), 12),
        // What was kept of the whole log is not taken for it.
        (json!({}), 36),
    ] {
        let result = call(&client, "summarize", with(filters.clone())).await;
        let summary: Value = serde_json::from_str(text(&result)).unwrap();
        assert_eq!(summary["total_lines"], expected, "{filters}");
    }

    let filters = json!({ "level": "error", "grep": "replica-1", "from": "15:10" });
    let mut args = with(filters.clone());
    args["json"] = json!(false);
    let result = call(&client, "summarize", args).await;
    let summary = text(&result);
    assert!(
        summary.contains("Only lines from 2026-12-04 15:10:00 were read."),
        "{summary}"
    );
    assert!(
        summary.ends_with("a pattern id and the same `grep`, `level` and `from`"),
        "{summary}"
    );
    let id = summary
        .split_once('[')
        .unwrap()
        .1
        .split_once(']')
        .unwrap()
        .0;
    let mut args = with(filters);
    args.as_object_mut().unwrap().remove("json");
    args["id"] = json!(id);
    args["count"] = json!(1);
    let result = call(&client, "show", args).await;
    let shown = text(&result);
    assert!(
        shown.contains("\n  2026-12-04 15:10:20 ERROR replica-1 lost its connection\n"),
        "{shown}"
    );

    let args = json!({ "files": log.path(), "since": "15:10", "until": "15:20", "level": "error" });
    let result = call(&client, "diff", args).await;
    let changes = text(&result);
    assert!(
        changes.contains("Only lines until 2026-12-04 15:20:00 were read."),
        "{changes}"
    );
    assert!(
        changes.ends_with("the same `since`, `level` and `until`"),
        "{changes}"
    );

    let result = call(&client, "summarize", with(json!({ "level": "loud" }))).await;
    assert_eq!(result.is_error, Some(true));
    assert!(
        text(&result).contains("`warning` or `error`"),
        "{}",
        text(&result)
    );
    client.cancel().await.unwrap();
}

/// What `show` says to pass as `after` to see the next lines, if the pattern has more.
fn next_lines(shown: &str) -> Option<String> {
    let (_, rest) = shown.split_once("with `after` set to \"")?;
    Some(rest.split_once('"')?.0.to_string())
}

#[tokio::test]
async fn show_goes_on_after_the_lines_that_it_returned() {
    let log = sample_log();
    let client = connect().await;
    let args = json!({ "file": log.path(), "json": true });
    let summary: Value =
        serde_json::from_str(text(&call(&client, "summarize", args).await)).unwrap();
    let id = &summary["frequent"][0]["id"];

    let mut found = Vec::new();
    let mut after: Option<String> = None;
    let mut calls = 0;
    loop {
        let mut args = json!({ "file": log.path(), "id": id, "count": 150 });
        if let Some(after) = &after {
            args["after"] = json!(after);
        }
        let result = call(&client, "show", args).await;
        let shown = text(&result);
        let lines = shown.lines().filter(|l| l.starts_with("  "));
        found.extend(lines.map(|l| l.trim().to_string()));
        calls += 1;
        after = next_lines(shown);
        if after.is_none() {
            assert!(!shown.contains("more lines"), "{shown}");
            break;
        }
    }
    let expected: Vec<String> = (0..2_000)
        .map(|i| format!("t INFO GET /users/{i} 200 {}ms", i % 50))
        .collect();
    assert_eq!(found, expected);
    assert_eq!(calls, 14);

    // The few lines that were kept by `summarize` also say where the next ones are.
    let result = call(&client, "show", json!({ "file": log.path(), "id": id })).await;
    assert_eq!(next_lines(text(&result)).as_deref(), Some("5"));

    let args = json!({ "file": log.path(), "id": id, "after": "page 2" });
    let result = call(&client, "show", args).await;
    assert_eq!(result.is_error, Some(true));
    assert!(
        text(&result).contains("can't go on after \"page 2\""),
        "{}",
        text(&result)
    );
    client.cancel().await.unwrap();
}

fn logscan_mcp() -> std::process::Command {
    std::process::Command::new(env!("CARGO_BIN_EXE_logscan-mcp"))
}

/// Installers and people run these to see if the program works. No client is there to talk to.
#[test]
fn version_and_help_are_printed_without_starting_the_server() {
    let run = |arg: &str| {
        let output = logscan_mcp()
            .arg(arg)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        (
            output.status.code(),
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        )
    };
    let version = concat!("logscan-mcp ", env!("CARGO_PKG_VERSION"), "\n");
    for arg in ["--version", "-V"] {
        assert_eq!(run(arg), (Some(0), version.into(), String::new()));
    }
    for arg in ["--help", "-h"] {
        let (code, stdout, stderr) = run(arg);
        assert_eq!((code, stderr.as_str()), (Some(0), ""));
        assert!(stdout.contains("Usage: logscan-mcp"), "{stdout}");
    }

    let (code, stdout, stderr) = run("--port");
    assert_eq!((code, stdout.as_str()), (Some(2), ""));
    assert!(stderr.contains("unexpected argument '--port'"), "{stderr}");
    assert!(stderr.contains("--help"), "{stderr}");
}

/// A client that goes away does not wait for an answer, so nothing is left to parse for. The
/// server still takes five seconds to finish answers, for `printf '...' | logscan-mcp`.
#[test]
fn the_server_ends_with_its_client_even_while_it_parses() {
    use std::io::{BufRead, BufReader};
    use std::time::{Duration, Instant};

    // Links to one file are read as many files, which takes long but needs little room.
    let dir = tempfile::tempdir().unwrap();
    let lines: String = (0..150_000)
        .map(|i| format!("t INFO GET /users/{i} 200 {}ms\n", i % 50))
        .collect();
    std::fs::write(dir.path().join("0.log"), lines).unwrap();
    for i in 1..40 {
        std::fs::hard_link(
            dir.path().join("0.log"),
            dir.path().join(format!("{i}.log")),
        )
        .unwrap();
    }

    let mut server = logscan_mcp()
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = server.stdin.take().unwrap();
    let mut send = |message: Value| writeln!(stdin, "{message}").unwrap();
    send(
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "test", "version": "1" },
        }}),
    );
    let mut answer = String::new();
    let mut stdout = BufReader::new(server.stdout.take().unwrap());
    stdout.read_line(&mut answer).unwrap();
    assert!(answer.contains("\"serverInfo\""), "{answer}");
    send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
    send(
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
            "name": "summarize",
            "arguments": { "files": dir.path() },
        }}),
    );
    // Long enough for the server to start to parse.
    std::thread::sleep(Duration::from_millis(500));

    let closed = Instant::now();
    drop(stdin);
    let mut waited = Duration::ZERO;
    while server.try_wait().unwrap().is_none() && waited < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(20));
        waited = closed.elapsed();
    }
    let _ = server.kill();
    let _ = server.wait();
    assert!(
        waited < Duration::from_secs(12),
        "still running {waited:?} after its client went away"
    );
}

fn append(path: &Path, text: &str) {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    file.write_all(text.as_bytes()).unwrap();
}

#[tokio::test]
async fn watch_returns_what_is_new_since_the_last_call() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("app.log");
    append(&log, "INFO started\nERROR job 1 failed\n");
    let client = connect().await;
    let args = json!({ "files": &log });

    let result = call(&client, "watch", args.clone()).await;
    let start = "Started watching 1 file with 2 lines.";
    assert!(text(&result).starts_with(start), "{}", text(&result));

    // An error that was written just before the call must not be missed.
    append(
        &log,
        "ERROR job 2 failed\nERROR disk full\nERROR disk full\n",
    );
    let result = call(&client, "watch", args.clone()).await;
    let new = "3 lines were added.\n\nNew kinds of errors:\nline 4  !! ERROR disk full\n      2x, last at line 5\n";
    assert!(text(&result).ends_with(new), "{}", text(&result));

    let result = call(&client, "watch", args.clone()).await;
    let none = "no lines were added.\nNo new kinds of errors.\n";
    assert!(text(&result).ends_with(none), "{}", text(&result));

    // It was not fixed, also not after log rotation.
    std::fs::rename(&log, dir.path().join("app.log.1")).unwrap();
    append(&log, "INFO started\nERROR disk full\n");
    let result = call(&client, "watch", args.clone()).await;
    let again = "No new kinds of errors.\n\n\
        Reported before, and written again since the last check:\n\
        line 4  !! ERROR disk full\n      again 1x, last at line 2\n";
    assert!(text(&result).ends_with(again), "{}", text(&result));
    assert!(text(&result).contains("was replaced or emptied"));

    // Other options are another watch, for which nothing is new.
    let args = json!({ "files": &log, "all": true, "json": true });
    let result = call(&client, "watch", args.clone()).await;
    let first: Value = serde_json::from_str(text(&result)).unwrap();
    assert_eq!(first["started"], true);
    append(&log, "INFO bye\n");
    let result = call(&client, "watch", args).await;
    let second: Value = serde_json::from_str(text(&result)).unwrap();
    assert_eq!(second["started"], false);
    assert_eq!(second["lines_added"], 1);
    assert_eq!(second["new"][0]["example"], "INFO bye");
    assert_eq!(second["new"][0]["count"], 1);
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn watch_waits_for_an_error_in_any_log_of_a_folder() {
    let dir = tempfile::tempdir().unwrap();
    let [api, web] = ["api.log", "web.log"].map(|name| dir.path().join(name));
    append(&api, "INFO started\n");
    let client = connect().await;
    let args = json!({ "files": dir.path(), "wait": 40 });
    call(&client, "watch", json!({ "files": dir.path() })).await;

    let called = Instant::now();
    let write = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        append(&web, "ERROR no route to db\n");
    };
    let (result, ()) = tokio::join!(call(&client, "watch", args), write);
    assert!(called.elapsed() < Duration::from_secs(20));
    let text_result = text(&result);
    assert!(text_result.contains("New log: "), "{text_result}");
    assert!(text_result.contains("web.log line 1  !! ERROR no route to db"));

    // The same error in another log is not new.
    append(&api, "ERROR no route to db\n");
    let result = call(&client, "watch", json!({ "files": dir.path() })).await;
    let text_result = text(&result);
    assert!(text_result.contains("No new kinds"), "{text_result}");
    let last = format!("again 1x, last at line 2 of {}\n", api.display());
    assert!(text_result.ends_with(&last), "{text_result}");
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn watch_keeps_what_does_not_fit_for_the_next_call() {
    let log = NamedTempFile::new().unwrap();
    let client = connect().await;
    let args = json!({ "files": log.path(), "max_tokens": 1 });
    call(&client, "watch", args.clone()).await;
    append(log.path(), "WARN queue is long\nERROR disk full\n");

    let result = call(&client, "watch", args.clone()).await;
    assert!(text(&result).contains("ERROR disk full"));
    assert!(text(&result).contains("1 more did not fit"));
    assert!(!text(&result).contains("WARN"));
    let result = call(&client, "watch", args).await;
    assert!(text(&result).contains("WARN queue is long"));
    assert!(!text(&result).contains("did not fit"));
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn too_many_watches_end_the_oldest_but_a_wrong_path_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let client = connect().await;
    let watch = |name: &str| {
        let args = json!({ "files": dir.path().join(name) });
        let client = &client;
        async move { text(&call(client, "watch", args).await).to_string() }
    };
    for name in ["a.log", "b.log", "c.log", "d.log"] {
        append(&dir.path().join(name), "INFO started\n");
    }
    for name in ["a.log", "b.log", "c.log"] {
        assert!(!watch(name).await.contains("Ended the watch"));
    }
    assert!(watch("missing.log").await.contains("missing.log"));
    assert!(watch("a.log").await.starts_with("Since the last check"));
    assert!(watch("d.log").await.contains("Ended the watch"));
    assert!(watch("a.log").await.starts_with("Since the last check"));
    assert!(watch("b.log").await.starts_with("Started"));
    client.cancel().await.unwrap();
}
