//! Following logs on disk while they are being written.
//!
//! A file is known by its identity on disk and not only by its path, because log rotation renames
//! files and makes new ones. A file that was only renamed has nothing new.

use std::cmp::Reverse;
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom};
use std::mem;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use same_file::Handle;

use crate::drain::Config;
use crate::watch::{NewPattern, Repeat, WatchGroup};

/// How often to look for files that were replaced, and for new ones in the folders.
const SCAN_INTERVAL: Duration = Duration::from_secs(1);
const READ_BYTES: usize = 1 << 20;
/// Watch at most this many files. All are kept open, and on macOS a program can open 256.
const MAX_FILES: usize = 100;
/// Close a file in a folder this long after it was deleted.
const DELETED: Duration = Duration::from_secs(60);
/// Look at this much of a file to find out if it is text.
const HEAD_BYTES: u64 = 8 << 10;
/// Remember this much of the end of what was read of a file, to notice that it was written anew.
const TAIL_BYTES: usize = 256;

/// Finds new kinds of errors in log files and folders of them while they are being written, also
/// after log rotation. See [`WatchGroup`] for what is new.
///
/// Nothing happens in the background: call [`Follower::poll`] a few times per second.
///
/// ```no_run
/// use logscan_core::{Config, Follower};
/// use std::{path::Path, thread, time::Duration};
///
/// let mut logs = Follower::new(Config::default(), false, false);
/// logs.add_path(Path::new("app.log"))?;
/// logs.open_folders();
/// loop {
///     if !logs.poll()? {
///         thread::sleep(Duration::from_millis(200));
///     }
///     for pattern in logs.new_patterns() {
///         print!("{}", pattern.render());
///     }
/// }
/// # Ok::<(), std::io::Error>(())
/// ```
pub struct Follower {
    group: WatchGroup,
    files: Vec<GrowingFile>,
    folders: Vec<PathBuf>,
    /// Must the output say which log it is about?
    are_named: bool,
    /// It was said that there are too many files.
    is_full: bool,
    notices: Vec<String>,
    scanned: Instant,
    checks: VecDeque<Check>,
    read_until: Option<Instant>,
}

/// All that was in the files at `start` had been read at `end`.
struct Check {
    start: Instant,
    end: Instant,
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
    /// The last bytes before `position`, at most [`TAIL_BYTES`]. If the file has others there, it
    /// was written anew, even if it is longer now than it was.
    tail: Vec<u8>,
    is_in_folder: bool,
    /// Since when nothing has the path.
    deleted: Option<Instant>,
}

impl Follower {
    /// With `all`, every new pattern is reported, and not only errors and trouble. With
    /// `are_named`, the patterns say which log they are in. They also do if there is a folder.
    pub fn new(config: Config, all: bool, are_named: bool) -> Self {
        Follower {
            group: WatchGroup::new(config, all),
            files: Vec::new(),
            folders: Vec::new(),
            are_named,
            is_full: false,
            notices: Vec::new(),
            scanned: Instant::now(),
            checks: VecDeque::new(),
            read_until: None,
        }
    }

    /// Add a log file and learn what it already has, or add a folder. The logs in folders are only
    /// opened by [`Follower::open_folders`], after all paths were added.
    pub fn add_path(&mut self, path: &Path) -> io::Result<()> {
        let meta = fs::metadata(path)?;
        if meta.is_dir() {
            self.folders.push(path.to_path_buf());
            self.are_named = true;
            return Ok(());
        }
        // Reading a device or pipe could block forever.
        if !meta.is_file() {
            return Err(invalid("not a regular file".into()));
        }
        let file = Handle::from_path(path)?;
        if !self.has(&file) {
            if self.files.len() == MAX_FILES {
                return Err(invalid(format!("more than {MAX_FILES} files. Give fewer")));
            }
            self.add_old(path, file, false)?;
        }
        Ok(())
    }

    /// Add a log that is not a file, and return its number for [`Follower::add_to_stream`].
    pub fn add_stream(&mut self, name: String) -> usize {
        self.group.add_log(self.are_named.then_some(name))
    }

    /// Add what came through a stream. It may end in the middle of a line.
    pub fn add_to_stream(&mut self, stream: usize, bytes: &[u8]) {
        self.group.log(stream).add(bytes, Instant::now());
    }

    /// Are there no files or folders? Streams don't count.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.folders.is_empty()
    }

    /// How many files are open.
    pub fn files(&self) -> usize {
        self.files.len()
    }

    /// Does the output say which log it is about?
    pub fn are_named(&self) -> bool {
        self.are_named
    }

    /// Lines in all files.
    pub fn lines(&mut self) -> usize {
        let logs = self.files.iter().map(|f| f.log);
        logs.map(|log| self.group.log(log).lines()).sum()
    }

    /// Lines that were added since the start.
    pub fn added_lines(&self) -> u64 {
        self.group.added_lines()
    }

    /// What the user should know since the last call, such as that a log was replaced.
    pub fn notices(&mut self) -> Vec<String> {
        mem::take(&mut self.notices)
    }

    /// Read what was added to the files, and once per second look for new and replaced ones.
    /// Returns whether there was anything. Then there may be more to read.
    pub fn poll(&mut self) -> io::Result<bool> {
        let start = Instant::now();
        let read = self.read()?;
        // Also while a file is being written all the time, or a new one would never be found.
        if self.scanned.elapsed() < SCAN_INTERVAL {
            return Ok(read);
        }
        let found = self.scan()?;
        self.scanned = Instant::now();
        if !read && !found {
            let end = self.scanned;
            self.checks.push_back(Check { start, end });
        }
        Ok(read || found)
    }

    /// See [`WatchGroup::new_patterns`].
    pub fn new_patterns(&mut self) -> Vec<NewPattern> {
        let found = self.group.new_patterns(Instant::now());
        let unread = self.group.unread_since();
        while let Some(check) = self.checks.front() {
            if unread.is_some_and(|at| at <= check.end) {
                break;
            }
            self.read_until = Some(check.start);
            self.checks.pop_front();
        }
        found
    }

    /// See [`WatchGroup::repeats`].
    pub fn repeats(&mut self) -> Vec<Repeat> {
        self.group.repeats()
    }

    /// Errors that were in the files at this time have been returned by
    /// [`Follower::new_patterns`].
    pub fn read_until(&self) -> Option<Instant> {
        self.read_until
    }

    /// The remaining new kinds of errors, when nothing will be added anymore.
    pub fn finish(self) -> Vec<NewPattern> {
        self.group.finish(Instant::now())
    }

    /// Open the logs that are in the folders at the start, those that changed last first.
    pub fn open_folders(&mut self) {
        let (paths, mut left_out) = self.in_folders();
        let changed = |path: &PathBuf| fs::metadata(path).and_then(|meta| meta.modified());
        let mut paths: Vec<(SystemTime, PathBuf)> = (paths.into_iter())
            .map(|path| (changed(&path).unwrap_or(SystemTime::UNIX_EPOCH), path))
            .collect();
        paths.sort_by_key(|(changed, _)| Reverse(*changed));
        for (_, path) in paths {
            let Ok(file) = open_text(&path) else {
                left_out += 1;
                continue;
            };
            if self.has(&file) {
                continue;
            }
            if self.is_full() {
                break;
            }
            if self.add_old(&path, file, true).is_err() {
                left_out += 1;
            }
        }
        if left_out > 0 {
            let files = match left_out {
                1 => "1 file".to_string(),
                n => format!("{n} files"),
            };
            self.notices.push(format!(
                "Left out in folders: {files} that are compressed, old, not text or can't be read."
            ));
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
            self.notices.push(format!(
                "There are more than {MAX_FILES} logs. The others are not watched."
            ));
            self.is_full = true;
        }
        is_full
    }

    /// Is this one of the files, maybe renamed?
    fn has(&self, file: &Handle) -> bool {
        (self.files.iter()).any(|f| f.file == *file || f.previous.as_ref() == Some(file))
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
            tail: Vec::new(),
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
        file.tail = tail_before(file.file.as_file_mut(), file.position)?;
        Ok(())
    }

    /// Read what was added to the files. Returns whether there was anything.
    fn read(&mut self) -> io::Result<bool> {
        let mut found = false;
        for i in 0..self.files.len() {
            found |= self.read_file(i)?;
        }
        Ok(found)
    }

    fn read_file(&mut self, i: usize) -> io::Result<bool> {
        let file = &mut self.files[i];
        let path = file.path.display().to_string();
        let named = |e: io::Error| io::Error::new(e.kind(), format!("reading {path}: {e}"));
        let is_shorter = file.file.as_file().metadata().map_err(named)?.len() < file.position;
        // `copytruncate` and `>` write a file anew. It can be longer already than what was read.
        let is_other = is_shorter
            || tail_before(file.file.as_file_mut(), file.position).map_err(named)? != file.tail;
        if is_other {
            file.file.as_file_mut().rewind()?;
            file.position = 0;
            file.tail.clear();
            self.start_again(i);
            return Ok(true);
        }
        let mut bytes = Vec::new();
        let n = (file.file.as_file())
            .take(READ_BYTES as u64)
            .read_to_end(&mut bytes)
            .map_err(named)?;
        file.position += n as u64;
        file.tail.extend_from_slice(&bytes);
        let old = file.tail.len().saturating_sub(TAIL_BYTES);
        file.tail.drain(..old);
        self.group.log(file.log).add(&bytes, Instant::now());
        Ok(n > 0)
    }

    /// The log goes on at the start of its file, or in a new one.
    fn start_again(&mut self, i: usize) {
        let file = &self.files[i];
        let name = if self.are_named {
            file.path.display().to_string()
        } else {
            "The log".to_string()
        };
        self.notices.push(format!(
            "{name} was replaced or emptied. Reading it from its start."
        ));
        self.group.log(file.log).next_file(Instant::now());
    }

    /// Look for files that log rotation replaced, and for new ones in the folders. Returns whether
    /// there is more to read.
    fn scan(&mut self) -> io::Result<bool> {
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
                self.notices.push(format!("New log: {}", path.display()));
                self.add(&path, file, true);
                found = true;
            }
        }
        Ok(found)
    }

    /// Go on with the file that has the path of this log now, if it is another one. The program may
    /// write to the old one for a while, so an empty file doesn't count. Neither does a missing one,
    /// which is normal for a moment during log rotation.
    fn replace(&mut self, i: usize) -> io::Result<bool> {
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
        file.previous = Some(mem::replace(&mut file.file, new));
        file.position = 0;
        file.tail.clear();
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

/// The bytes of the file just before the position, where it is left afterwards.
fn tail_before(file: &mut File, position: u64) -> io::Result<Vec<u8>> {
    let mut tail = vec![0; position.min(TAIL_BYTES as u64) as usize];
    file.seek(SeekFrom::Start(position - tail.len() as u64))?;
    file.read_exact(&mut tail)?;
    Ok(tail)
}

fn invalid(problem: String) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, problem)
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

    #[test]
    fn new_files_are_found_while_another_file_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.log");
        fs::write(&path, "INFO started\n").unwrap();
        let mut logs = Follower::new(Config::default(), false, true);
        logs.add_path(dir.path()).unwrap();
        logs.open_folders();
        assert_eq!(logs.files(), 1);

        let mut log = fs::OpenOptions::new().append(true).open(&path).unwrap();
        io::Write::write_all(&mut log, b"INFO ready\n").unwrap();
        fs::write(dir.path().join("job.log"), "ERROR disk full\n").unwrap();
        logs.scanned = Instant::now().checked_sub(SCAN_INTERVAL).unwrap();
        assert!(logs.poll().unwrap());
        assert_eq!(logs.files(), 2);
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
