//! Runs the real `logscan` binary.

use std::fs;
use std::io::Write;
use std::path::Path;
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

#[test]
fn diff_and_show_find_what_a_deploy_broke() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("app.log");
    let mut log = String::new();
    for minute in 0..60 {
        log.push_str(&format!("2026-12-04 15:{minute:02}:00,123 INFO job done\n"));
        if minute == 0 || minute >= 40 {
            log.push_str(&format!("2026-12-04 15:{minute:02}:01,047 ERROR lost\n"));
        }
        if minute == 41 {
            log.push_str("2026-12-04 15:41:02,000 FATAL worker panic now\n");
        }
    }
    fs::write(&file, log).unwrap();
    let run = |args: &[&str]| {
        let output = logscan().args(args).current_dir(&dir).output().unwrap();
        (
            output.status.success(),
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        )
    };

    let (ok, text, _) = run(&["diff", "app.log", "--since", "15:40"]);
    assert!(ok);
    let new = text.find("FATAL worker panic").unwrap();
    let more_common = text.find("ERROR lost").unwrap();
    assert!(new < more_common, "{text}");
    assert!(!text.contains("job done"), "{text}");
    assert!(
        text.ends_with("Drill down: logscan show app.log <id> --since 15:40\n"),
        "{text}"
    );

    let (_, json, _) = run(&["diff", "app.log", "--since", "15:40", "--json"]);
    let json: serde_json::Value = serde_json::from_str(&json).unwrap();
    let lost = &json["more_common"][0];
    assert_eq!((&lost["before"], &lost["after"]), (&1.into(), &20.into()));
    let id = lost["id"].as_str().unwrap();
    let (_, text, _) = run(&["show", "app.log", id, "--since", "15:40", "-n", "1"]);
    assert!(
        text.ends_with("\n\n  2026-12-04 15:40:01,047 ERROR lost\n"),
        "{text}"
    );

    let (ok, _, error) = run(&["diff", "app.log", "--since", "18:00"]);
    assert!(!ok);
    assert!(
        error.contains("the log ends at 2026-12-04 15:59:01, before"),
        "{error}"
    );
}

#[test]
fn show_goes_on_after_the_lines_that_it_printed() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("logs")).unwrap();
    for name in ["api.log", "web.log"] {
        let lines: String = (0..4).map(|i| format!("INFO job {i} done\n")).collect();
        fs::write(dir.path().join("logs").join(name), lines).unwrap();
    }
    let run = |args: &[&str]| {
        let output = logscan().args(args).current_dir(&dir).output().unwrap();
        assert!(output.status.success(), "{args:?}");
        (
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        )
    };
    let (json, _) = run(&["summarize", "logs", "--json"]);
    let json: serde_json::Value = serde_json::from_str(&json).unwrap();
    let id = json["frequent"][0]["id"].as_str().unwrap();

    // The lines go to stdout alone, so that they can be piped to another program.
    let (lines, note) = run(&["show", "logs", id, "-n", "3"]);
    assert!(
        lines.ends_with("api.log:\n  INFO job 0 done\n  INFO job 1 done\n  INFO job 2 done\n"),
        "{lines}"
    );
    let place = Path::new("logs").join("api.log");
    // The shell of Windows may need the place in quotes.
    let command = format!("More lines: logscan show logs {id} -n 3 --after ");
    assert!(note.starts_with(&command), "{note}");
    assert!(note.contains("api.log:3"), "{note}");
    let web = Path::new("logs").join("web.log");

    let after = format!("{}:3", place.display());
    let (lines, note) = run(&["show", "logs", id, "-n", "3", "--after", &after]);
    assert!(
        lines.ends_with(&format!(
            "api.log:\n  INFO job 3 done\n{}:\n  INFO job 0 done\n  INFO job 1 done\n",
            web.display()
        )),
        "{lines}"
    );
    assert!(note.contains("--after"), "{note}");

    let after = format!("{}:2", web.display());
    let (lines, note) = run(&["show", "logs", id, "--after", &after]);
    assert!(
        lines.ends_with("web.log:\n  INFO job 2 done\n  INFO job 3 done\n"),
        "{lines}"
    );
    assert_eq!(note, "");
}

#[test]
fn filters_choose_the_lines_that_are_read() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = String::new();
    for minute in 0..30 {
        let replica = minute % 2 + 1;
        log += &format!(
            "2026-12-04 15:{minute:02}:00 INFO request {minute} served by replica-{replica}\n"
        );
        if minute % 5 == 0 {
            log += &format!(
                "2026-12-04 15:{minute:02}:20 ERROR replica-{replica} lost its connection\n"
            );
        }
    }
    fs::write(dir.path().join("app.log"), log).unwrap();
    let run = |args: &[&str]| {
        let output = logscan().args(args).current_dir(&dir).output().unwrap();
        (
            output.status.success(),
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        )
    };
    let lines = |args: &[&str]| {
        let (ok, json, error) = run(&[args, &["--json"]].concat());
        assert!(ok, "{args:?}: {error}");
        let json: serde_json::Value = serde_json::from_str(&json).unwrap();
        json["total_lines"].as_u64().unwrap()
    };
    assert_eq!(lines(&["summarize", "app.log"]), 36);
    assert_eq!(lines(&["summarize", "app.log", "--grep", "replica-2"]), 18);
    let two = [
        "summarize",
        "app.log",
        "--grep",
        "request 3 ",
        "--grep",
        "request 4 ",
    ];
    assert_eq!(lines(&two), 2);
    assert_eq!(lines(&["summarize", "app.log", "--exclude", "INFO"]), 6);
    assert_eq!(lines(&["summarize", "app.log", "--level", "error"]), 6);
    assert_eq!(
        lines(&[
            "summarize",
            "app.log",
            "--from",
            "15:10",
            "--until",
            "15:20"
        ]),
        12
    );
    assert_eq!(
        lines(&["summarize", "app.log", "--times", "--until", "15:10"]),
        12
    );

    // The command for the lines of a pattern has the same filters, or its ids would be others.
    let filters = ["--level", "error", "--grep", "replica-1", "--from", "15:10"];
    let (_, text, _) = run(&[&["summarize", "app.log"], &filters[..]].concat());
    assert!(
        text.contains("Only lines that look like errors, that contain \"replica-1\", were read."),
        "{text}"
    );
    assert!(
        text.contains("Only lines from 2026-12-04 15:10:00 were read."),
        "{text}"
    );
    let command =
        "Drill down: logscan show app.log <id> --grep replica-1 --level error --from 15:10\n";
    assert!(text.ends_with(command), "{text}");
    let id = text.split_once('[').unwrap().1.split_once(']').unwrap().0;
    let (ok, shown, more) = run(&[&["show", "app.log", id, "-n", "1"], &filters[..]].concat());
    assert!(ok, "{more}");
    assert!(
        shown.ends_with("\n  2026-12-04 15:10:20 ERROR replica-1 lost its connection\n"),
        "{shown}"
    );
    assert!(
        more.contains(" -n 1 --grep replica-1 --level error --from 15:10 --after "),
        "{more}"
    );

    // A comparison can end before the log does.
    let (ok, text, error) = run(&[
        "diff", "app.log", "--since", "15:10", "--until", "15:20", "--level", "error",
    ]);
    assert!(ok, "{error}");
    assert!(
        text.contains("Only lines until 2026-12-04 15:20:00 were read."),
        "{text}"
    );
    assert!(
        text.ends_with("<id> --since 15:10 --level error --until 15:20\n"),
        "{text}"
    );

    let (ok, _, error) = run(&["summarize", "app.log", "--level", "loud"]);
    assert!(!ok);
    assert!(error.contains("possible values: warning, error"), "{error}");
    let (ok, _, error) = run(&["summarize", "app.log", "--sequential", "--until", "15:10"]);
    assert!(!ok);
    assert!(error.contains("--sequential"), "{error}");
}

#[test]
fn times_need_timestamps() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("app.log"), "INFO started\n").unwrap();
    let output = logscan()
        .current_dir(&dir)
        .args(["summarize", "app.log", "--times"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("no timestamps found"), "{error}");
}

/// Piped input can't be read twice, but every command has to.
#[test]
fn piped_input_gives_the_same_result_as_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = String::new();
    for i in 0..60_000 {
        let time = format!(
            "2026-12-04 {:02}:{:02}:{:02}",
            i / 3600,
            i / 60 % 60,
            i % 60
        );
        log.push_str(&match i {
            50_123 => format!("{time} FATAL worker panic\n"),
            _ if i % 7 == 0 => format!("{time} INFO job {i} done\n"),
            _ => format!("{time} INFO GET /users/{i} 200\n"),
        });
    }
    fs::write(dir.path().join("app.log"), log).unwrap();
    let run = |args: &[&str], file: &str| {
        let mut command = logscan();
        command.current_dir(&dir).args(args).arg(file);
        if file == "-" {
            command.stdin(fs::File::open(dir.path().join("app.log")).unwrap());
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{args:?} {file}");
        String::from_utf8(output.stdout).unwrap()
    };
    for args in [
        &["summarize", "--json"][..],
        &["summarize", "--json", "--times"],
        &["summarize", "--json", "--sequential"],
        &["diff", "--json", "--since", "13:00"],
    ] {
        let from_file = run(args, "app.log");
        assert!(from_file.contains("FATAL worker panic"), "{from_file}");
        assert_eq!(run(args, "-"), from_file, "{args:?}");
    }
}

/// `logscan summarize <(zcat app.log.gz)` passes the path of a pipe.
#[cfg(unix)]
#[test]
fn a_named_pipe_is_read_like_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let pipe = dir.path().join("pipe");
    assert!(Command::new("mkfifo")
        .arg(&pipe)
        .status()
        .unwrap()
        .success());
    let child = logscan()
        .arg("summarize")
        .arg(&pipe)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    fs::write(&pipe, "INFO started\n").unwrap();
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.starts_with("1 lines -> 1 patterns"), "{stdout}");
}

#[test]
fn files_and_folders_are_summarized_together() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("logs");
    fs::create_dir(&folder).unwrap();
    let day = |day: usize| -> String {
        (0..60)
            .map(|i| format!("2026-12-{day:02} 08:{i:02}:00 INFO job {i} done\n"))
            .collect()
    };
    fs::write(
        folder.join("app.log"),
        day(5) + "2026-12-05 09:00:00 FATAL panic now\n",
    )
    .unwrap();
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), Default::default());
    gzip.write_all(day(4).as_bytes()).unwrap();
    let packed = gzip.finish().unwrap();
    fs::write(folder.join("app.log.1.gz"), &packed).unwrap();
    fs::write(dir.path().join("web.log"), "2026-12-05 08:30:00 INFO up\n").unwrap();
    let run = |args: &[&str]| {
        let output = logscan().args(args).current_dir(&dir).output().unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.success(), stderr.is_empty(), "{stderr}");
        String::from_utf8(output.stdout).unwrap() + &stderr
    };

    let text = run(&["summarize", "web.log", "logs"]);
    assert!(
        text.starts_with("122 lines in 3 files -> 3 patterns"),
        "{text}"
    );
    assert!(
        text.ends_with("Drill down: logscan show web.log logs <id>\n"),
        "{text}"
    );
    let json: serde_json::Value =
        serde_json::from_str(&run(&["summarize", "web.log", "logs", "--json"])).unwrap();
    assert_eq!(json["files"]["list"][0]["lines"], 60);
    let id = json["rare"][0]["id"].as_str().unwrap();
    let text = run(&["show", "web.log", "logs", id]);
    assert!(
        text.ends_with("  2026-12-05 09:00:00 FATAL panic now\n"),
        "{text}"
    );

    let text = run(&["diff", "web.log", "logs", "--since", "2026-12-05"]);
    assert!(
        text.contains("60 lines") && text.contains("62 lines"),
        "{text}"
    );

    // One gzip file looks like the file that is in it.
    fs::write(dir.path().join("plain.log"), day(4)).unwrap();
    let plain = run(&["summarize", "plain.log"]);
    let gzip = run(&["summarize", "logs/app.log.1.gz"]);
    assert_eq!(
        plain.lines().next().unwrap(),
        gzip.lines().next().unwrap(),
        "{gzip}"
    );
    let text = run(&["summarize", "logs", "--sequential"]);
    assert!(text.contains("reads only a single file"), "{text}");
}

#[test]
fn trace_follows_a_request_through_files() {
    let dir = tempfile::tempdir().unwrap();
    let logs = dir.path().join("logs");
    fs::create_dir(&logs).unwrap();
    let mut old = flate2::write::GzEncoder::new(Vec::new(), Default::default());
    old.write_all(b"2026-12-04T15:00:01.250Z INFO GET /pay req=ab12\n")
        .unwrap();
    fs::write(logs.join("web.log.1.gz"), old.finish().unwrap()).unwrap();
    fs::write(
        logs.join("api.log"),
        "2026-12-04T15:00:02.500Z ERROR lost req=ab12\n2026-12-04T15:00:03Z INFO req=cd34\n",
    )
    .unwrap();
    let run = |args: &[&str]| logscan().args(args).current_dir(&dir).output().unwrap();

    let output = run(&["trace", "logs", "ab12"]);
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.ends_with(
            "    +0.000s  web.log.1.gz:1  2026-12-04T15:00:01.250Z INFO GET /pay req=ab12\n    \
             +1.250s  api.log:1       !! 2026-12-04T15:00:02.500Z ERROR lost req=ab12\n"
        ),
        "{text}"
    );

    let output = run(&["trace", "logs", "ef56"]);
    assert_eq!(output.status.code(), Some(1));
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("no line has the id \"ef56\""), "{error}");
}

/// Reading `/dev/zero` would never end, and all of it would be kept in a temporary file.
#[cfg(unix)]
#[test]
fn a_device_is_not_read() {
    for command in ["summarize", "watch"] {
        let output = logscan()
            .args([command, "/dev/null"])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{command}");
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains("/dev/null"), "{error}");
        assert!(error.contains("this is a device"), "{error}");
    }
}

#[test]
fn stdin_can_be_given_only_once() {
    for command in ["summarize", "watch"] {
        let output = logscan()
            .args([command, "-", "-"])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{command}");
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains("`-` more than once"), "{command}: {error}");
    }
}

/// The id comes last, so a single argument is read as the id and it is the files that clap misses.
#[test]
fn a_missing_id_is_called_a_missing_id() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("app.log"), "INFO started\n").unwrap();
    // The usage starts with the name of the program, which is `logscan.exe` on Windows.
    for (args, message, usage) in [
        (
            ["show", "app.log"],
            "error: the pattern id is missing after app.log\n",
            " show [OPTIONS] <FILE>... <ID>\n",
        ),
        (
            ["trace", "app.log"],
            "error: the request id is missing after app.log\n",
            " trace [OPTIONS] <FILE>... <ID>\n",
        ),
        (
            ["show", "3fa2c91b"],
            "error: no log file is given before the pattern id 3fa2c91b\n",
            " show [OPTIONS] <FILE>... <ID>\n",
        ),
    ] {
        let output = logscan().current_dir(&dir).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.starts_with(message), "{args:?}: {error}");
        assert!(error.contains(usage), "{args:?}: {error}");
    }
}

#[test]
fn suggested_command_does_not_read_a_file_name_as_an_option() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("-x.log"), "INFO started\n").unwrap();
    let output = logscan()
        .current_dir(&dir)
        .args(["summarize", "--", "-x.log"])
        .output()
        .unwrap();
    let file = Path::new(".").join("-x.log");
    let hint = format!("Drill down: logscan show {} <id>\n", file.display());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.ends_with(&hint), "{stdout}");

    // The suggested command works.
    let id = logscan_core::parse("INFO started\n", &Default::default())[0].id();
    let output = logscan()
        .current_dir(&dir)
        .arg("show")
        .arg(&file)
        .arg(&id)
        .output()
        .unwrap();
    assert!(output.status.success());
}

/// Stdin is gone when the summary is printed, so `logscan show - <id>` would read nothing.
#[test]
fn piped_input_is_not_suggested_for_drilling_down() {
    for (args, hint) in [
        (
            &["summarize", "-"][..],
            "Drill down: save the log to a file, then run: logscan show <file> <id>\n",
        ),
        (
            &["diff", "-", "--since", "15:30"],
            "Drill down: save the log to a file, then run: logscan show <file> <id> --since 15:30\n",
        ),
    ] {
        let mut child = logscan()
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin
            .write_all(b"2026-12-04 15:00:00 INFO started\n2026-12-04 16:00:00 FATAL gone\n")
            .unwrap();
        drop(stdin);
        let output = child.wait_with_output().unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.ends_with(hint), "{stdout}");
    }
}

/// Runs `logscan watch` and gives the lines it prints, which must come within a few seconds.
struct Watch {
    child: std::process::Child,
    lines: std::sync::mpsc::Receiver<String>,
}

impl Watch {
    fn start(command: &mut Command) -> Self {
        use std::io::{BufRead, BufReader, Read};
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (sender, lines) = std::sync::mpsc::channel();
        let outputs: [Box<dyn Read + Send>; 2] = [
            Box::new(child.stdout.take().unwrap()),
            Box::new(child.stderr.take().unwrap()),
        ];
        for output in outputs {
            let sender = sender.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(output).lines() {
                    let _ = sender.send(line.unwrap());
                }
            });
        }
        Watch { child, lines }
    }

    fn next(&self) -> String {
        let timeout = std::time::Duration::from_secs(20);
        self.lines.recv_timeout(timeout).expect("no output")
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn watch_follows_a_file_through_log_rotation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.log");
    let append = |text: &str| {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(text.as_bytes()).unwrap();
    };
    append("INFO started\nERROR job 1 failed\n");
    let watch = Watch::start(logscan().arg("watch").arg(&path));
    assert!(watch.next().starts_with("Read 2 lines."));

    append("ERROR job 2 failed\nERROR disk full\n");
    assert_eq!(watch.next(), "line 4  !! ERROR disk full");

    // Renamed, and a new one is made.
    fs::rename(&path, dir.path().join("app.log.1")).unwrap();
    append("ERROR disk full\nERROR no route to db\n");
    assert!(watch.next().starts_with("The log was replaced"));
    assert_eq!(watch.next(), "line 2  !! ERROR no route to db");

    // Emptied.
    fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&path)
        .unwrap();
    assert!(watch.next().starts_with("The log was replaced"));
    append("FATAL gone\n");
    assert_eq!(watch.next(), "line 1  !! FATAL gone");
}

#[test]
fn watch_reads_a_pipe_that_stays_open() {
    let mut watch = Watch::start(
        logscan()
            .args(["watch", "-", "--json"])
            .stdin(Stdio::piped()),
    );
    assert!(watch.next().starts_with("Reading stdin."));
    let mut pipe = watch.child.stdin.take().unwrap();
    pipe.write_all(b"INFO started\nERROR disk full\n").unwrap();
    let new: serde_json::Value = serde_json::from_str(&watch.next()).unwrap();
    assert_eq!(new["line"], 2);
    assert_eq!(new["flagged"], true);
    assert_eq!(new["example"], "ERROR disk full");

    // Without a line break, just before the input ends.
    pipe.write_all(b"FATAL gone").unwrap();
    drop(pipe);
    assert!(watch.next().contains("FATAL gone"));
    assert!(watch.child.wait().unwrap().success());
}

#[test]
fn watch_explains_what_it_can_not_read() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("old.gz"), b"\x1f\x8b\x08\0\0").unwrap();
    for (file, message) in [("old.gz", "compressed"), ("no.log", "no.log")] {
        let output = logscan()
            .current_dir(&dir)
            .args(["watch", file])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains(message), "{error}");
    }
}

#[test]
fn watch_reports_a_known_error_that_surges() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.log");
    let log: String = (10..40)
        .map(|i| format!("2026-12-04 08:{i}:00 INFO up\n2026-12-04 08:{i}:30 ERROR db lost\n"))
        .collect();
    fs::write(&path, log).unwrap();
    let watch = Watch::start(logscan().args(["watch", "--json"]).arg(&path));
    assert!(watch.next().starts_with("Read 60 lines."));
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    let errors = "2026-12-04 08:40:00 ERROR db lost\n".repeat(25);
    file.write_all(errors.as_bytes()).unwrap();
    let new: serde_json::Value = serde_json::from_str(&watch.next()).unwrap();
    assert_eq!(new["surge"]["last_minute"], 25);
    assert_eq!(new["surge"]["per_minute_before"], 1.0);
    assert_eq!(new["line"], 85);
}

#[test]
fn watch_follows_the_logs_in_a_folder() {
    let dir = tempfile::tempdir().unwrap();
    let logs = dir.path().join("logs");
    fs::create_dir_all(logs.join("api")).unwrap();
    let append = |name: &str, text: &str| {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(logs.join(name))
            .unwrap();
        file.write_all(text.as_bytes()).unwrap();
    };
    append("web.log", "INFO started\nERROR job 1 failed\n");
    append("api/api.log", "INFO started\n");
    append("web.log.1", "ERROR old\n");
    append("data.bin", "\0\0\0");
    append("other.txt", "INFO not in the folder\n");
    fs::rename(logs.join("other.txt"), dir.path().join("other.txt")).unwrap();
    let watch = Watch::start(
        logscan()
            .current_dir(&dir)
            .args(["watch", "logs", "other.txt"]),
    );
    assert!(watch.next().starts_with("Left out in folders: 2 files"));
    assert!(watch.next().starts_with("Read 4 lines in 3 files."));
    let path = |name: &str| Path::new("logs").join(name).display().to_string();

    // Known in another log, and new.
    append("api/api.log", "ERROR job 2 failed\nERROR disk full\n");
    let api = Path::new("api").join("api.log");
    let api = path(api.to_str().unwrap());
    assert_eq!(watch.next(), format!("{api} line 3  !! ERROR disk full"));
    append("web.log", "ERROR disk full\nFATAL gone\n");
    assert_eq!(
        watch.next(),
        format!("{} line 4  !! FATAL gone", path("web.log"))
    );

    // A new file, with an error that is known and one that is not.
    append("job.log", "ERROR disk full\nERROR no route to db\n");
    assert_eq!(watch.next(), format!("New log: {}", path("job.log")));
    assert_eq!(
        watch.next(),
        format!("{} line 2  !! ERROR no route to db", path("job.log"))
    );

    // A file that was renamed is not new, but the one that takes its place is.
    fs::rename(logs.join("web.log"), logs.join("web-2026-12-04.log")).unwrap();
    append("web.log", "ERROR job 3 failed\nFATAL lost\n");
    assert!(watch.next().starts_with(&path("web.log")));
    assert_eq!(
        watch.next(),
        format!("{} line 2  !! FATAL lost", path("web.log"))
    );
    std::thread::sleep(std::time::Duration::from_millis(2_500));
    append("web-2026-12-04.log", "FATAL one more line\n");
    assert_eq!(
        watch.next(),
        format!(
            "{} line 5  !! FATAL one more line",
            path("web-2026-12-04.log")
        )
    );
}

#[test]
fn watch_reads_a_pipe_and_a_file_together() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.log");
    fs::write(&path, "ERROR disk full\n").unwrap();
    let mut watch = Watch::start(
        logscan()
            .current_dir(&dir)
            .args(["watch", "--json", "-", "app.log"])
            .stdin(Stdio::piped()),
    );
    assert!(watch.next().starts_with("Read 1 lines in 1 file."));
    let mut pipe = watch.child.stdin.take().unwrap();
    pipe.write_all(b"ERROR disk full\nFATAL gone\n").unwrap();
    let new: serde_json::Value = serde_json::from_str(&watch.next()).unwrap();
    assert_eq!((&new["file"], &new["line"]), (&"stdin".into(), &2.into()));

    // The file is still watched when the pipe has ended.
    drop(pipe);
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    file.write_all(b"FATAL gone\nFATAL lost\n").unwrap();
    let new: serde_json::Value = serde_json::from_str(&watch.next()).unwrap();
    assert_eq!((&new["file"], &new["line"]), (&"app.log".into(), &3.into()));
}

/// `copytruncate` of logrotate empties a log in place. By the time logscan looks again, the
/// program may have written more to it than it had before.
#[test]
fn watch_notices_a_log_that_was_overwritten_by_a_longer_one() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.log");
    let jobs = |n: usize| -> String { (0..n).map(|i| format!("INFO job {i} done\n")).collect() };
    fs::write(&path, jobs(50)).unwrap();
    let watch = Watch::start(logscan().arg("watch").arg(&path));
    assert!(watch.next().starts_with("Read 50 lines."));

    // Written over the old lines in one step, so the file is never shorter than it was.
    let mut file = fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.write_all(format!("ERROR disk full\n{}", jobs(200)).as_bytes())
        .unwrap();
    assert!(watch.next().starts_with("The log was replaced"));
    assert_eq!(watch.next(), "line 1  !! ERROR disk full");
}
