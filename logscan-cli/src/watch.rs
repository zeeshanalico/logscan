//! `logscan watch`: reads a log while it is being written.

use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use logscan_core::{Config, NewPattern, Watcher};
use same_file::Handle;

/// How often to look for new lines.
const INTERVAL: Duration = Duration::from_millis(200);
const READ_BYTES: usize = 1 << 20;

enum Event {
    Read(Vec<u8>),
    /// The log was replaced or emptied, and goes on at the start of the file.
    NewFile,
    Nothing,
    End,
}

pub fn run(path: &Path, config: Config, all: bool, json: bool) -> Result<()> {
    let mut watcher = Watcher::new(config, all);
    let what = if all { "patterns" } else { "kinds of errors" };
    let mut next: Box<dyn FnMut() -> io::Result<Event>> = if path.as_os_str() == "-" {
        eprintln!("Reading stdin. New {what}, and known ones that surge, appear below. Press Ctrl+C to stop.");
        follow_pipe(io::stdin())
    } else {
        let meta = fs::metadata(path)?;
        if meta.is_dir() {
            bail!("this is a folder. Give one log file");
        }
        if meta.is_file() {
            let mut log = GrowingFile::open(path)?;
            watcher.learn(&mut log.file, Instant::now())?;
            log.position = log.file.stream_position()?;
            eprintln!(
                "Read {} lines. New {what}, and known ones that surge, appear below. Press Ctrl+C to stop.",
                watcher.lines()
            );
            Box::new(move || log.next())
        } else {
            follow_pipe(File::open(path)?) // such as `<(docker logs -f app)` in a shell
        }
    };

    loop {
        match next()? {
            Event::Read(bytes) => watcher.add(&bytes, Instant::now()),
            Event::NewFile => {
                eprintln!("The log was replaced or emptied. Reading it from its start.");
                watcher.next_file(Instant::now());
            }
            Event::Nothing => {}
            Event::End => {
                print(&watcher.finish(Instant::now()), json)?;
                return Ok(());
            }
        }
        if !print(&watcher.new_patterns(Instant::now()), json)? {
            return Ok(());
        }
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
fn follow_pipe(mut input: impl Read + Send + 'static) -> Box<dyn FnMut() -> io::Result<Event>> {
    let (sender, receiver) = sync_channel(4);
    thread::spawn(move || {
        let mut buffer = vec![0; 1 << 16];
        loop {
            let read = match input.read(&mut buffer) {
                Ok(0) => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                read => read.map(|n| buffer[..n].to_vec()),
            };
            let failed = read.is_err();
            if sender.send(read).is_err() || failed {
                break;
            }
        }
    });
    Box::new(move || next_read(&receiver))
}

fn next_read(receiver: &Receiver<io::Result<Vec<u8>>>) -> io::Result<Event> {
    match receiver.recv_timeout(INTERVAL) {
        Ok(read) => read.map(Event::Read),
        Err(RecvTimeoutError::Timeout) => Ok(Event::Nothing),
        Err(RecvTimeoutError::Disconnected) => Ok(Event::End),
    }
}

/// A log file, which log rotation may rename or empty.
struct GrowingFile {
    path: PathBuf,
    file: File,
    position: u64,
}

impl GrowingFile {
    fn open(path: &Path) -> io::Result<Self> {
        Ok(GrowingFile {
            path: path.to_path_buf(),
            file: File::open(path)?,
            position: 0,
        })
    }

    fn next(&mut self) -> io::Result<Event> {
        if let Some(bytes) = self.read()? {
            return Ok(Event::Read(bytes));
        }
        if self.file.metadata()?.len() < self.position {
            self.file.rewind()?;
            self.position = 0;
            return Ok(Event::NewFile);
        }
        if let Some(new) = self.replacement() {
            // The last lines may have been written just before the log was replaced.
            if let Some(bytes) = self.read()? {
                return Ok(Event::Read(bytes));
            }
            self.file = new;
            self.position = 0;
            return Ok(Event::NewFile);
        }
        thread::sleep(INTERVAL);
        Ok(Event::Nothing)
    }

    fn read(&mut self) -> io::Result<Option<Vec<u8>>> {
        let mut bytes = Vec::new();
        let n = (&self.file)
            .take(READ_BYTES as u64)
            .read_to_end(&mut bytes)?;
        self.position += n as u64;
        Ok((n > 0).then_some(bytes))
    }

    /// The file that has the path of the log now, if it is another one. The program may write to
    /// the old one for a while, so an empty file doesn't count. Neither does a missing one, which
    /// is normal for a moment during log rotation.
    fn replacement(&self) -> Option<File> {
        let new = File::open(&self.path).ok()?;
        let has_lines = new.metadata().is_ok_and(|m| m.is_file() && m.len() > 0);
        let handle = |file: &File| Handle::from_file(file.try_clone()?);
        let is_same = handle(&new).ok()? == handle(&self.file).ok()?;
        (has_lines && !is_same).then_some(new)
    }
}
