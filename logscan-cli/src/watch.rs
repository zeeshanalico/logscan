//! `logscan watch`: reads logs while they are being written.
//!
//! A file is known by its identity on disk and not only by its path, because log rotation renames
//! files and makes new ones. A file that was only renamed has nothing new.

use std::cmp::Reverse;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{bail, Context, Result};
use logscan_core::{Config, NewPattern, WatchGroup};
use same_file::Handle;

use crate::input;

/// How often to look for new lines.
const INTERVAL: Duration = Duration::from_millis(200);
/// How often to look for files that were replaced, and for new ones in the folders.
const SCAN_INTERVAL: Duration = Duration::from_secs(1);
const READ_BYTES: usize = 1 << 20;
/// Watch at most this many files. All are kept open, and on macOS a program can open 256.
const MAX_FILES: usize = 100;
/// Close a file in a folder this long after it was deleted.
const DELETED: Duration = Duration::from_secs(60);
/// Look at this much of a file to find out if it is text.
const HEAD_BYTES: u64 = 8 << 10;
/// Remember this much of the start of a file, and of what was last read of it.
const MARK_BYTES: u64 = 256;

/// What a pipe gave: the position of its log, and what was read, or `None` at its end.
type Piped = (usize, io::Result<Option<Vec<u8>>>);

pub fn run(paths: &[PathBuf], config: Config, all: bool, json: bool) -> Result<()> {
    let (sender, receiver) = sync_channel(4);
    input::stdin_once(paths)?;
    let mut logs = Watched::new(config, all, paths.len() > 1);
    let mut pipes = 0;
    for path in paths {
        let is_new_pipe =
            (logs.open(path, &sender)).with_context(|| format!("watching {}", path.display()))?;
        pipes += usize::from(is_new_pipe);
    }
    logs.open_folders();

    let what = if all { "patterns" } else { "kinds of errors" };
    let read = match (logs.files.len(), logs.are_named) {
        (0, false) => "Reading stdin.".to_string(),
        (_, false) => format!("Read {} lines.", logs.lines()),
        (1, true) => format!("Read {} lines in 1 file.", logs.lines()),
        (n, true) => format!("Read {} lines in {n} files.", logs.lines()),
    };
    if logs.left_out > 0 {
        eprintln!(
            "Left out in folders: {} that are compressed, old, not text or can't be read.",
            match logs.left_out {
                1 => "1 file".to_string(),
                n => format!("{n} files"),
            }
        );
    }
    eprintln!("{read} New {what}, and known ones that surge, appear below. Press Ctrl+C to stop.");

    loop {
        let is_idle = !logs.look()?;
        // This is also the pause before looking at the files again.
        let wait = if is_idle { INTERVAL } else { Duration::ZERO };
        if let Some((log, read)) = receive(&receiver, wait) {
            match read.context("reading a pipe")? {
                Some(bytes) => logs.group.log(log).add(&bytes, Instant::now()),
                None => pipes -= 1,
            }
        }
        if pipes == 0 && logs.files.is_empty() && logs.folders.is_empty() {
            print(&logs.group.finish(Instant::now()), json)?;
            return Ok(());
        }
        if !print(&logs.group.new_patterns(Instant::now()), json)? {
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

/// All logs that are being watched.
struct Watched {
    group: WatchGroup,
    files: Vec<GrowingFile>,
    folders: Vec<PathBuf>,
    /// Must the output say which log it is about?
    are_named: bool,
    /// Files in folders that are not watched.
    left_out: usize,
    /// It was said that there are too many files.
    is_full: bool,
    /// When the files were last scanned.
    scanned: Instant,
}

/// A log file, which log rotation may rename or empty.
struct GrowingFile {
    path: PathBuf,
    /// Position in the group.
    log: usize,
    file: Handle,
    /// The file that had the path before. While it is open, no other can get its identity.
    previous: Option<Handle>,
    position: u64,
    /// What the file had before the position. If it has something else there now, it was emptied
    /// and written again, as `copytruncate` of logrotate does.
    mark: Mark,
    is_in_folder: bool,
    /// Since when nothing has the path.
    deleted: Option<Instant>,
}

impl Watched {
    fn new(config: Config, all: bool, are_named: bool) -> Self {
        Watched {
            group: WatchGroup::new(config, all),
            files: Vec::new(),
            folders: Vec::new(),
            are_named,
            left_out: 0,
            is_full: false,
            scanned: Instant::now(),
        }
    }

    /// Read what was added to the files, and from time to time look for files that were replaced
    /// and for new ones. Returns whether there was anything.
    fn look(&mut self) -> Result<bool> {
        let mut found = self.read()?;
        if self.scanned.elapsed() >= SCAN_INTERVAL {
            found |= self.scan()?;
            self.scanned = Instant::now();
        }
        Ok(found)
    }

    /// Open what the user named. Returns whether it is a pipe. Folders are only noted.
    fn open(&mut self, path: &Path, sender: &SyncSender<Piped>) -> Result<bool> {
        let is_stdin = path.as_os_str() == "-";
        let meta = if is_stdin {
            None
        } else {
            Some(fs::metadata(path)?)
        };
        match meta {
            Some(meta) if meta.is_dir() => {
                self.folders.push(path.to_path_buf());
                self.are_named = true;
            }
            Some(meta) if meta.is_file() => {
                let file = Handle::from_path(path)?;
                if !self.has(&file) {
                    if self.files.len() == MAX_FILES {
                        bail!("more than {MAX_FILES} files. Give fewer");
                    }
                    self.add_old(path, file, false)?;
                }
            }
            // Stdin, or such as `<(docker logs -f app)` in a shell.
            meta => {
                if let Some(meta) = meta {
                    input::check_pipe(&meta)?;
                }
                let name = if is_stdin {
                    "stdin".to_string()
                } else {
                    path.display().to_string()
                };
                let log = self.group.add_log(self.are_named.then_some(name));
                if is_stdin {
                    follow_pipe(log, io::stdin(), sender.clone());
                } else {
                    follow_pipe(log, File::open(path)?, sender.clone());
                }
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Open the logs that are in the folders at the start, those that changed last first.
    fn open_folders(&mut self) {
        let (paths, left_out) = self.in_folders();
        self.left_out = left_out;
        let changed = |path: &PathBuf| fs::metadata(path).and_then(|meta| meta.modified());
        let mut paths: Vec<(SystemTime, PathBuf)> = (paths.into_iter())
            .map(|path| (changed(&path).unwrap_or(SystemTime::UNIX_EPOCH), path))
            .collect();
        paths.sort_by_key(|(changed, _)| Reverse(*changed));
        for (_, path) in paths {
            let Ok(file) = open_text(&path) else {
                self.left_out += 1;
                continue;
            };
            if self.has(&file) {
                continue;
            }
            if self.is_full() {
                break;
            }
            if self.add_old(&path, file, true).is_err() {
                self.left_out += 1;
            }
        }
    }

    /// Paths in the folders that may be logs, and the number of those that are not.
    fn in_folders(&self) -> (Vec<PathBuf>, usize) {
        let (mut paths, mut left_out) = (Vec::new(), 0);
        for folder in &self.folders {
            find(folder, &mut paths, &mut left_out);
        }
        (paths, left_out)
    }

    fn is_full(&mut self) -> bool {
        let is_full = self.files.len() >= MAX_FILES;
        if is_full && !self.is_full {
            eprintln!("There are more than {MAX_FILES} logs. The others are not watched.");
            self.is_full = true;
        }
        is_full
    }

    /// Is this one of the files, maybe renamed?
    fn has(&self, file: &Handle) -> bool {
        (self.files.iter()).any(|f| f.file == *file || f.previous.as_ref() == Some(file))
    }

    fn lines(&mut self) -> usize {
        let logs = self.files.iter().map(|f| f.log);
        logs.map(|log| self.group.log(log).lines()).sum()
    }

    /// Add a log and learn what it already has.
    fn add_old(&mut self, path: &Path, file: Handle, is_in_folder: bool) -> io::Result<()> {
        let i = self.add(path, file, is_in_folder);
        let result = self.learn(i);
        if result.is_err() {
            self.files.pop();
        }
        result
    }

    fn add(&mut self, path: &Path, file: Handle, is_in_folder: bool) -> usize {
        let name = path.display().to_string();
        self.files.push(GrowingFile {
            path: path.to_path_buf(),
            log: self.group.add_log(self.are_named.then_some(name)),
            file,
            previous: None,
            position: 0,
            mark: Mark::default(),
            is_in_folder,
            deleted: None,
        });
        self.files.len() - 1
    }

    fn learn(&mut self, i: usize) -> io::Result<()> {
        let GrowingFile { file, log, .. } = &mut self.files[i];
        let file = file.as_file_mut();
        self.group.log(*log).learn(&mut *file, Instant::now())?;
        let file = &mut self.files[i];
        file.position = file.file.as_file_mut().stream_position()?;
        file.mark = Mark::of(file.file.as_file_mut(), file.position)?;
        Ok(())
    }

    /// Read what was added to the files. Returns whether there was anything.
    fn read(&mut self) -> Result<bool> {
        let mut found = false;
        for i in 0..self.files.len() {
            found |= self.read_file(i)?;
        }
        Ok(found)
    }

    fn read_file(&mut self, i: usize) -> Result<bool> {
        let file = &mut self.files[i];
        let named = |path: &Path| format!("reading {}", path.display());
        let is_shorter = file.file.as_file().metadata()?.len() < file.position;
        // It can also be as long as it was again, or longer.
        if is_shorter || Mark::of(file.file.as_file_mut(), file.position)? != file.mark {
            file.file.as_file_mut().rewind()?;
            file.position = 0;
            file.mark = Mark::default();
            self.start_again(i);
            return Ok(true);
        }
        let mut bytes = Vec::new();
        let n = (file.file.as_file())
            .take(READ_BYTES as u64)
            .read_to_end(&mut bytes)
            .with_context(|| named(&file.path))?;
        file.position += n as u64;
        if n > 0 {
            file.mark = Mark::of(file.file.as_file_mut(), file.position)?;
        }
        self.group.log(file.log).add(&bytes, Instant::now());
        Ok(n > 0)
    }

    /// The log goes on at the start of its file, or in a new one.
    fn start_again(&mut self, i: usize) {
        let file = &self.files[i];
        if self.are_named {
            let path = file.path.display();
            eprintln!("{path} was replaced or emptied. Reading it from its start.");
        } else {
            eprintln!("The log was replaced or emptied. Reading it from its start.");
        }
        self.group.log(file.log).next_file(Instant::now());
    }

    /// Look for files that log rotation replaced, and for new ones in the folders. Returns whether
    /// there is more to read.
    fn scan(&mut self) -> Result<bool> {
        let mut found = false;
        for i in 0..self.files.len() {
            found |= self.replace(i)?;
        }
        let deleted = |f: &GrowingFile| f.deleted.is_some_and(|since| since.elapsed() > DELETED);
        self.files.retain(|f| !(f.is_in_folder && deleted(f)));

        if self.folders.is_empty() {
            return Ok(found);
        }
        for path in self.in_folders().0 {
            if self.files.iter().any(|f| f.path == path) {
                continue;
            }
            let Ok(file) = open_text(&path) else {
                continue;
            };
            let is_renamed = self.has(&file);
            if is_renamed && self.files.iter().any(|f| f.file == file) {
                // A program may still write to it. It is read as the log that it was.
                continue;
            }
            if self.is_full() {
                break;
            }
            if is_renamed {
                let _ = self.add_old(&path, file, true);
            } else {
                eprintln!("New log: {}", path.display());
                self.add(&path, file, true);
                found = true;
            }
        }
        Ok(found)
    }

    /// Go on with the file that has the path of this log now, if it is another one. The program may
    /// write to the old one for a while, so an empty file doesn't count. Neither does a missing one,
    /// which is normal for a moment during log rotation.
    fn replace(&mut self, i: usize) -> Result<bool> {
        let file = &mut self.files[i];
        let new = match File::open(&file.path) {
            Ok(new) => new,
            Err(e) => {
                if e.kind() == ErrorKind::NotFound {
                    file.deleted.get_or_insert_with(Instant::now);
                }
                return Ok(false);
            }
        };
        file.deleted = None;
        if !new.metadata().is_ok_and(|m| m.is_file() && m.len() > 0) {
            return Ok(false);
        }
        let Ok(new) = Handle::from_file(new) else {
            return Ok(false);
        };
        if new == file.file {
            return Ok(false);
        }
        // The last lines may have been written just before the log was replaced.
        if self.read_file(i)? {
            return Ok(true);
        }
        let is_renamed = self.has(&new);
        let file = &mut self.files[i];
        file.previous = Some(std::mem::replace(&mut file.file, new));
        file.position = 0;
        file.mark = Mark::default();
        if is_renamed {
            // Such as `app.log.1`, which was `app.log` until now.
            let name = self.are_named.then(|| file.path.display().to_string());
            file.log = self.group.add_log(name);
            self.learn(i)?;
        } else {
            self.start_again(i);
        }
        Ok(true)
    }
}

/// The first bytes of a file, and the last ones before a position.
#[derive(Default, PartialEq)]
struct Mark {
    start: Vec<u8>,
    end: Vec<u8>,
}

impl Mark {
    /// Afterwards, `file` is at `position` again.
    fn of(file: &mut File, position: u64) -> io::Result<Self> {
        let len = position.min(MARK_BYTES);
        let mut mark = Mark::default();
        file.rewind()?;
        (&*file).take(len).read_to_end(&mut mark.start)?;
        file.seek(SeekFrom::Start(position - len))?;
        (&*file).take(len).read_to_end(&mut mark.end)?;
        Ok(mark)
    }
}

/// Open a file from a folder if it can be a log.
fn open_text(path: &Path) -> io::Result<Handle> {
    let mut file = File::open(path)?;
    let mut head = Vec::new();
    (&file).take(HEAD_BYTES).read_to_end(&mut head)?;
    let is_utf16 = head.starts_with(&[0xff, 0xfe]) || head.starts_with(&[0xfe, 0xff]);
    if head.contains(&0) && !is_utf16 {
        return Err(io::Error::new(ErrorKind::InvalidData, "not text"));
    }
    file.rewind()?;
    Handle::from_file(file)
}

/// Find the files in a folder and the folders in it that may still be written to. Links to folders
/// are left out, because they could lead back to this one.
fn find(folder: &Path, paths: &mut Vec<PathBuf>, left_out: &mut usize) {
    let Ok(entries) = fs::read_dir(folder) else {
        *left_out += 1;
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().as_encoded_bytes().starts_with(b".") {
            continue;
        }
        let path = entry.path();
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            find(&path, paths, left_out);
        } else if is_old(&path) {
            *left_out += 1;
        } else if fs::metadata(&path).is_ok_and(|meta| meta.is_file()) {
            paths.push(path);
        }
    }
}

/// Is this the name of a log that was compressed or rotated, such as `app.log.1`?
fn is_old(path: &Path) -> bool {
    let Some(extension) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    let is_number = extension.len() <= 3 && extension.bytes().all(|b| b.is_ascii_digit());
    is_number || ["gz", "xz", "zst", "bz2", "zip", "7z", "tar", "old", "bak"].contains(&extension)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A busy log must not keep logscan from seeing that another one was made or replaced.
    #[test]
    fn new_files_are_found_while_another_file_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.log");
        fs::write(&path, "INFO started\n").unwrap();
        let mut logs = Watched::new(Config::default(), false, true);
        logs.open(dir.path(), &sync_channel(1).0).unwrap();
        logs.open_folders();
        assert_eq!(logs.files.len(), 1);

        fs::write(&path, "INFO started\nINFO ready\n").unwrap();
        fs::write(dir.path().join("job.log"), "ERROR disk full\n").unwrap();
        logs.scanned = Instant::now().checked_sub(SCAN_INTERVAL).unwrap();
        assert!(logs.look().unwrap());
        assert_eq!(logs.files.len(), 2);
    }

    #[test]
    fn rotated_logs_are_old() {
        for name in ["app.log.1", "app.log.12", "app.log.2.gz", "app.log.old"] {
            assert!(is_old(Path::new(name)), "{name}");
        }
        for name in ["app.log", "syslog", "app-2026-12-04.log", "app.log.INFO"] {
            assert!(!is_old(Path::new(name)), "{name}");
        }
    }
}
