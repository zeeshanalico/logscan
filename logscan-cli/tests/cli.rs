//! Runs the real `logscan` binary.

use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};

fn logscan() -> Command {
    Command::new(env!("CARGO_BIN_EXE_logscan"))
}

/// Windows PowerShell 5.1 writes UTF-16 with a byte order mark for `>`.
#[test]
fn utf16_log_is_read_like_utf8() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("app.log");
    let text = "t INFO started\r\nt FATAL worker panic\r\n";
    let summary = |bytes: Vec<u8>| {
        fs::write(&file, bytes).unwrap();
        let output = logscan().arg("summarize").arg(&file).output().unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    };

    let utf8 = summary(text.into());
    assert!(utf8.contains("!! t FATAL worker panic\n"), "{utf8}");
    let utf16 = format!("\u{feff}{text}")
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    assert_eq!(summary(utf16), utf8);
}

#[test]
fn suggested_command_quotes_a_path_with_spaces() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("my app.log"), "INFO started\n").unwrap();
    let output = logscan()
        .current_dir(&dir)
        .args(["summarize", "my app.log"])
        .output()
        .unwrap();
    let quote = if cfg!(windows) { '"' } else { '\'' };
    let hint = format!("Drill down: logscan show {quote}my app.log{quote} <id>\n");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.ends_with(&hint), "{stdout}");
}

/// `logscan summarize app.log | head -1` must not end in a crash message.
#[test]
fn closed_output_pipe_is_not_an_error() {
    // The id of the only pattern in "INFO started\n".
    let id = logscan_core::parse("INFO started\n", &Default::default())[0].id();
    for args in [
        vec!["summarize", "-"],
        vec!["summarize", "-", "--json"],
        vec!["show", "-", &id],
    ] {
        let mut child = logscan()
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // logscan prints only after its input ends, so the pipe is always closed by then.
        drop(child.stdout.take());
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(b"INFO started\n").unwrap();
        drop(stdin);

        let output = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{args:?}: {stderr}");
        assert_eq!(stderr, "", "{args:?}");
    }
}
