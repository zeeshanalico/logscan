//! `logscan watch`: prints new errors in logs while they are being written.

use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use logscan_core::{Config, Follower, NewPattern};

use crate::input;

/// How often to look for new lines.
const INTERVAL: Duration = Duration::from_millis(200);

/// What a pipe gave: the position of its log, and what was read, or `None` at its end.
type Piped = (usize, io::Result<Option<Vec<u8>>>);

pub fn run(paths: &[PathBuf], config: Config, all: bool, json: bool) -> Result<()> {
    input::stdin_once(paths)?;
    let (sender, receiver) = sync_channel(4);
    let mut logs = Follower::new(config, all, paths.len() > 1);
    let mut pipes = 0;
    for path in paths {
        let is_new_pipe = open(&mut logs, path, &sender)
            .with_context(|| format!("watching {}", path.display()))?;
        pipes += usize::from(is_new_pipe);
    }
    logs.open_folders();

    let what = if all { "patterns" } else { "kinds of errors" };
    let read = match (logs.files(), logs.are_named()) {
        (0, false) => "Reading stdin.".to_string(),
        (_, false) => format!("Read {} lines.", logs.lines()),
        (1, true) => format!("Read {} lines in 1 file.", logs.lines()),
        (n, true) => format!("Read {} lines in {n} files.", logs.lines()),
    };
    print_notices(&mut logs);
    eprintln!("{read} New {what}, and known ones that surge, appear below. Press Ctrl+C to stop.");

    loop {
        let is_idle = !logs.poll()?;
        print_notices(&mut logs);
        // This is also the pause before looking at the files again.
        let wait = if is_idle { INTERVAL } else { Duration::ZERO };
        if let Some((log, read)) = receive(&receiver, wait) {
            match read.context("reading a pipe")? {
                Some(bytes) => logs.add_to_stream(log, &bytes),
                None => pipes -= 1,
            }
        }
        if pipes == 0 && logs.is_empty() {
            print(&logs.finish(), json)?;
            return Ok(());
        }
        if !print(&logs.new_patterns(), json)? {
            return Ok(());
        }
    }
}

/// Open what the user named. Returns whether it is a pipe.
fn open(logs: &mut Follower, path: &Path, sender: &SyncSender<Piped>) -> Result<bool> {
    if path.as_os_str() == "-" {
        let log = logs.add_stream("stdin".to_string());
        follow_pipe(log, io::stdin(), sender.clone());
        return Ok(true);
    }
    let meta = fs::metadata(path)?;
    if meta.is_dir() || meta.is_file() {
        logs.add_path(path)?;
        return Ok(false);
    }
    // Such as `<(docker logs -f app)` in a shell.
    input::check_pipe(&meta)?;
    let log = logs.add_stream(path.display().to_string());
    follow_pipe(log, File::open(path)?, sender.clone());
    Ok(true)
}

fn print_notices(logs: &mut Follower) {
    for notice in logs.notices() {
        eprintln!("{notice}");
    }
}

/// Returns whether anyone still reads the output.
fn print(patterns: &[NewPattern], json: bool) -> Result<bool> {
    let mut text = String::new();
    for pattern in patterns {
        if json {
            text.push_str(&serde_json::to_string(pattern)?);
            text.push('\n');
        } else {
            text.push_str(&pattern.render());
        }
    }
    let mut out = io::stdout().lock();
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        Err(e) if e.kind() == ErrorKind::BrokenPipe => Ok(false),
        result => Ok(result.map(|()| true)?),
    }
}

/// Reading a pipe can block for a long time, so another thread does it.
fn follow_pipe(log: usize, mut input: impl Read + Send + 'static, sender: SyncSender<Piped>) {
    thread::spawn(move || {
        let mut buffer = vec![0; 1 << 16];
        loop {
            let read = match input.read(&mut buffer) {
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                read => read.map(|n| (n > 0).then(|| buffer[..n].to_vec())),
            };
            let is_last = !matches!(read, Ok(Some(_)));
            if sender.send((log, read)).is_err() || is_last {
                break;
            }
        }
    });
}

fn receive(receiver: &Receiver<Piped>, wait: Duration) -> Option<Piped> {
    match receiver.recv_timeout(wait) {
        Ok(piped) => Some(piped),
        Err(RecvTimeoutError::Timeout) => None,
        Err(RecvTimeoutError::Disconnected) => {
            thread::sleep(wait);
            None
        }
    }
}
