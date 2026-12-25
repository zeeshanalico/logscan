//! The files that are analyzed together: finding them in folders, and unpacking gzip.
//!
//! Nothing is unpacked to disk. A gzip file is decompressed again in every pass over it, unless the
//! logs are small enough to be kept in memory.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use flate2::bufread::MultiGzDecoder;

use crate::decode::Encoding;

/// Give up on a folder with more files than this. It is not a log folder.
const MAX_FILES: usize = 10_000;
/// Keep this many files open between passes, so that log rotation can't replace them. Systems
/// limit how many can be open. On macOS it is 256.
const MAX_OPEN: usize = 100;
/// Look at this much of a file to find out what it is.
const HEAD_BYTES: u64 = 8 << 10;
/// Name this many files in a note about them.
const MAX_NAMES: usize = 3;

pub(crate) const GZIP: &[u8] = &[0x1f, 0x8b, 8];
const UNSUPPORTED: [(&[u8], &str); 5] = [
    (b"\xfd7zXZ\0", "compressed with xz"),
    (b"\x28\xb5\x2f\xfd", "compressed with zstd"),
    (b"BZh", "compressed with bzip2"),
    (b"PK\x03\x04", "a zip archive"),
    (b"7z\xbc\xaf\x27\x1c", "a 7z archive"),
];

/// A log that can be read more than once. The only seek is back to the start.
pub(crate) trait Input: Read + Seek + Send {}

impl<T: Read + Seek + Send> Input for T {}

/// One or more logs to analyze together.
///
/// Anything that implements `Read`, `Seek` and `Send` converts to a `Logs` with that one log,
/// which must not be compressed.
///
/// ```no_run
/// use logscan_core::{render_text, summarize_logs, Config, Logs, SummaryOptions};
///
/// let mut logs = Logs::default();
/// logs.add_path("/var/log/nginx")?;
/// logs.add_path("app.log.1.gz")?;
/// let summary = summarize_logs(logs, &Config::default(), &SummaryOptions::default())?;
/// println!("{}", render_text(&summary));
/// # Ok::<(), std::io::Error>(())
/// ```
#[derive(Default)]
pub struct Logs<'a> {
    pub(crate) files: Vec<LogFile<'a>>,
    /// Files were added by path or name, not converted from a reader.
    added: usize,
    has_folder: bool,
    /// Real paths of the files, to read each of them once.
    seen: HashSet<PathBuf>,
    /// Names of the files that were left out, by reason.
    skipped: BTreeMap<String, Vec<String>>,
}

pub(crate) struct LogFile<'a> {
    pub name: String,
    pub input: Box<dyn Input + 'a>,
    /// Bytes in the file, before unpacking. 0 if not known.
    pub size: u64,
    /// Set when gzip data turns out to be damaged. What comes after it can't be read.
    damaged: Arc<AtomicBool>,
}

impl<'a, T: Read + Seek + Send + 'a> From<T> for Logs<'a> {
    fn from(mut input: T) -> Self {
        let size = input.seek(SeekFrom::End(0)).unwrap_or(0);
        let _ = input.rewind(); // every pass does this again
        Logs {
            files: vec![LogFile {
                name: String::new(),
                input: Box::new(input),
                size,
                damaged: Arc::default(),
            }],
            ..Logs::default()
        }
    }
}

impl<'a> Logs<'a> {
    /// Add a log file, or all log files in a folder and the folders in it. Files that are gzip,
    /// whatever their name, are unpacked while they are read. A file is only added once.
    ///
    /// In a folder, hidden files, empty files and files that are not text are left out.
    pub fn add_path(&mut self, path: impl AsRef<Path>) -> io::Result<()> {
        let path = path.as_ref();
        let meta = fs::metadata(path)?;
        if !meta.is_dir() {
            // Reading a device or pipe could block forever or never end.
            if !meta.is_file() {
                return Err(invalid("not a regular file".into()));
            }
            if self.seen.insert(fs::canonicalize(path)?) {
                self.open(path)?;
            }
            self.added += 1;
            return Ok(());
        }

        let mut paths = Vec::new();
        self.find(path, &mut paths)?;
        if paths.len() > MAX_FILES {
            return Err(invalid(format!(
                "more than {MAX_FILES} files. Give a folder with fewer"
            )));
        }
        let before = self.files.len();
        let mut repeated = false;
        for path in paths {
            let real = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if !self.seen.insert(real) {
                repeated = true;
            } else if let Err(e) = self.open_in_folder(&path) {
                self.skip(&path, &e);
            }
        }
        if self.files.len() == before && !repeated {
            let mut message = "no log files in this folder".to_string();
            for note in self.notes() {
                message.push_str(&format!(". {note}"));
            }
            return Err(io::Error::new(io::ErrorKind::NotFound, message));
        }
        self.added += 1;
        self.has_folder = true;
        Ok(())
    }

    /// The real paths of all files that were added by path, and of those found in folders, also
    /// the ones that were left out. In no order.
    pub fn paths(&self) -> impl Iterator<Item = &Path> {
        self.seen.iter().map(PathBuf::as_path)
    }

    /// Add a log that is not a file, such as standard input. It may be gzip.
    pub fn add_reader(
        &mut self,
        name: impl Into<String>,
        input: impl Read + Seek + Send + 'a,
    ) -> io::Result<()> {
        let (file, _) = LogFile::open(name.into(), input)?;
        self.files.push(file);
        self.added += 1;
        Ok(())
    }

    /// Take out the log, if there is only one.
    pub fn into_single(mut self) -> Option<impl Read + Seek + Send + 'a> {
        self.files
            .pop()
            .filter(|_| self.files.is_empty())
            .map(|f| f.input)
    }

    /// Must the output say which files it is about?
    pub(crate) fn are_named(&self) -> bool {
        self.has_folder || self.added > 1
    }

    /// The `i`th file for error messages, unless there is only the one that the user named.
    pub(crate) fn error(&self, i: usize, e: io::Error) -> io::Error {
        if self.are_named() {
            io::Error::new(e.kind(), format!("{}: {e}", self.files[i].name))
        } else {
            e
        }
    }

    /// What the user should know about files that were not read, or not completely.
    pub(crate) fn notes(&self) -> Vec<String> {
        let mut notes: Vec<String> = self
            .skipped
            .iter()
            .map(|(reason, names)| format!("Left out ({reason}): {}", list(names)))
            .collect();
        let damaged: Vec<&str> = self
            .files
            .iter()
            .filter(|f| f.damaged.load(Ordering::Relaxed))
            .map(|f| {
                if f.name.is_empty() {
                    "this log"
                } else {
                    &f.name
                }
            })
            .collect();
        if !damaged.is_empty() {
            notes.push(format!(
                "Read only up to where the gzip data is damaged or cut off: {}",
                list(&damaged)
            ));
        }
        notes
    }

    fn open(&mut self, path: &Path) -> io::Result<()> {
        let (file, head) = LogFile::open(path.display().to_string(), self.disk_file(path)?)?;
        if let Some(problem) = unsupported(&head) {
            return Err(invalid(format!(
                "this is {problem}, which logscan can't read. Unpack it first"
            )));
        }
        self.files.push(file);
        Ok(())
    }

    fn open_in_folder(&mut self, path: &Path) -> io::Result<()> {
        let (file, head) = LogFile::open(path.display().to_string(), self.disk_file(path)?)?;
        if let Some(problem) = unsupported(&head) {
            return Err(invalid(problem.into()));
        }
        if Encoding::detect(&head).0 == Encoding::Utf8 && head.contains(&0) {
            return Err(invalid("not text".into()));
        }
        if !head.is_empty() {
            self.files.push(file);
        }
        Ok(())
    }

    fn disk_file(&self, path: &Path) -> io::Result<DiskFile> {
        Ok(DiskFile {
            path: path.to_path_buf(),
            file: Some(File::open(path)?),
            keep_open: self.files.len() < MAX_OPEN,
        })
    }

    /// Find the files in a folder, in alphabetical order. Stops when there are too many.
    fn find(&mut self, folder: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
        let mut entries: Vec<fs::DirEntry> = fs::read_dir(folder)?.collect::<Result<_, _>>()?;
        entries.sort_by_key(fs::DirEntry::file_name);
        for entry in entries {
            if entry.file_name().as_encoded_bytes().starts_with(b".") {
                continue;
            }
            let path = entry.path();
            // A link to a folder could lead back to this one, so only links to files are read.
            // Kubernetes has those in /var/log/containers.
            if entry.file_type()?.is_dir() {
                if let Err(e) = self.find(&path, out) {
                    self.skip(&path, &e);
                }
            } else if fs::metadata(&path).is_ok_and(|meta| meta.is_file()) {
                out.push(path);
            }
            if out.len() > MAX_FILES {
                break;
            }
        }
        Ok(())
    }

    fn skip(&mut self, path: &Path, reason: &io::Error) {
        let names = self.skipped.entry(reason.to_string()).or_default();
        names.push(path.display().to_string());
    }
}

impl<'a> LogFile<'a> {
    /// Also returns the start of the log, unpacked.
    fn open(name: String, mut input: impl Input + 'a) -> io::Result<(Self, Vec<u8>)> {
        let damaged = Arc::new(AtomicBool::new(false));
        let (mut start, size) = head(&mut input)?;
        let input: Box<dyn Input + 'a> = if start.starts_with(GZIP) {
            let mut gzip = Gzip {
                decoder: Some(MultiGzDecoder::new(BufReader::new(input))),
                at_damage: false,
                damaged: damaged.clone(),
            };
            (start, _) = head(&mut gzip)?;
            Box::new(gzip)
        } else {
            Box::new(input)
        };
        let file = LogFile {
            name,
            input,
            size,
            damaged,
        };
        Ok((file, start))
    }
}

/// Read the start of a log, and go back. Also returns its size, or 0 if it is not known.
fn head(input: &mut impl Input) -> io::Result<(Vec<u8>, u64)> {
    let mut head = Vec::new();
    input.take(HEAD_BYTES).read_to_end(&mut head)?;
    let size = input.seek(SeekFrom::End(0)).unwrap_or(0);
    input.rewind()?;
    Ok((head, size))
}

pub(crate) fn unsupported(head: &[u8]) -> Option<&'static str> {
    if head.get(257..262) == Some(b"ustar") {
        return Some("a tar archive");
    }
    let (_, name) = UNSUPPORTED.iter().find(|(m, _)| head.starts_with(m))?;
    Some(name)
}

fn invalid(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

/// `a, b, c and 7 more`
pub(crate) fn list(names: &[impl AsRef<str>]) -> String {
    let shown: Vec<&str> = names.iter().take(MAX_NAMES).map(AsRef::as_ref).collect();
    let mut out = shown.join(", ");
    if names.len() > shown.len() {
        out.push_str(&format!(" and {} more", names.len() - shown.len()));
    }
    out
}

/// A file that may be closed between two passes.
struct DiskFile {
    path: PathBuf,
    file: Option<File>,
    keep_open: bool,
}

impl Read for DiskFile {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.file.is_none() {
            self.file = Some(File::open(&self.path)?);
        }
        self.file.as_mut().map_or(Ok(0), |file| file.read(buffer))
    }
}

impl Seek for DiskFile {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        match &mut self.file {
            Some(file) if self.keep_open || to != SeekFrom::Start(0) => file.seek(to),
            _ => only_rewind(to).map(|()| {
                self.file = None;
                0
            }),
        }
    }
}

/// Unpacks gzip, which may have several parts, as `cat a.gz b.gz` writes.
struct Gzip<R> {
    /// Always there, except while it is being replaced.
    decoder: Option<MultiGzDecoder<BufReader<R>>>,
    /// This pass has reached the damaged part.
    at_damage: bool,
    damaged: Arc<AtomicBool>,
}

impl<R: Read> Read for Gzip<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let Some(decoder) = self.decoder.as_mut().filter(|_| !self.at_damage) else {
            return Ok(0);
        };
        use io::ErrorKind::{InvalidData, InvalidInput, UnexpectedEof};
        match decoder.read(buffer) {
            Err(e) if matches!(e.kind(), InvalidData | InvalidInput | UnexpectedEof) => {
                self.at_damage = true;
                self.damaged.store(true, Ordering::Relaxed);
                Ok(0)
            }
            result => result,
        }
    }
}

impl<R: Read + Seek> Seek for Gzip<R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        only_rewind(to)?;
        self.at_damage = false;
        if let Some(decoder) = self.decoder.take() {
            let mut input = decoder.into_inner().into_inner();
            input.rewind()?;
            self.decoder = Some(MultiGzDecoder::new(BufReader::new(input)));
        }
        Ok(0)
    }
}

fn only_rewind(to: SeekFrom) -> io::Result<()> {
    if to == SeekFrom::Start(0) {
        return Ok(());
    }
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};

    use flate2::write::GzEncoder;
    use flate2::Compression;

    fn gzip(text: &str) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(text.as_bytes()).unwrap();
        encoder.finish().unwrap()
    }

    fn read(input: &mut impl Read) -> String {
        let mut bytes = Vec::new();
        input.read_to_end(&mut bytes).unwrap();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// The names of the files relative to `folder`, and their text.
    fn contents(mut logs: Logs, folder: &Path) -> Vec<(String, String)> {
        let folder = folder.display().to_string();
        let files = logs.files.iter_mut().map(|file| {
            let name = file.name.strip_prefix(&folder).unwrap()[1..].replace('\\', "/");
            (name, read(&mut file.input))
        });
        files.collect()
    }

    #[test]
    fn a_folder_is_searched_for_logs() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, bytes: &[u8]| {
            let path = dir.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        };
        write("web.log", b"web");
        write("app.log.1", &gzip("packed, whatever the name"));
        write("api/api.log", b"api");
        write("utf16.log", b"\xff\xfea\0\n\0");
        write("empty.log", b"");
        write(".hidden/x.log", b"x");
        write(".x.log", b"x");
        write("data.db", b"a\0b");
        write("old.log.xz", b"\xfd7zXZ\0...");
        let mut tar = vec![b'x'; 600];
        tar[257..262].copy_from_slice(b"ustar");
        write("logs.tar", &tar);

        let mut logs = Logs::default();
        logs.add_path(dir.path()).unwrap();
        // They are in there already.
        logs.add_path(dir.path().join("api")).unwrap();
        logs.add_path(dir.path().join("web.log")).unwrap();
        assert!(logs.are_named());

        let notes = logs.notes().join("\n");
        for (reason, name) in [
            ("a tar archive", "logs.tar"),
            ("compressed with xz", "old.log.xz"),
            ("not text", "data.db"),
        ] {
            let path = dir.path().join(name);
            let note = format!("Left out ({reason}): {}", path.display());
            assert!(notes.contains(&note), "{note:?} not in\n{notes}");
        }
        let contents = contents(logs, dir.path());
        assert_eq!(contents[1].1, "packed, whatever the name");
        let names: Vec<&str> = contents.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["api/api.log", "app.log.1", "utf16.log", "web.log"]);
    }

    #[test]
    fn paths_that_are_not_logs_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        let error = |path: &Path| Logs::default().add_path(path).unwrap_err().to_string();
        assert_eq!(error(dir.path()), "no log files in this folder");

        let path = dir.path().join("app.log.zst");
        fs::write(&path, b"\x28\xb5\x2f\xfd...").unwrap();
        assert!(error(&path).starts_with("this is compressed with zstd"));
        let error = error(dir.path());
        assert!(error.starts_with("no log files in this folder. Left out (compressed with zstd)"));
    }

    /// Links to files are followed, and links to folders could go in circles.
    #[cfg(unix)]
    #[test]
    fn links_are_read_once() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        fs::write(outside.path(), "outside").unwrap();
        fs::write(dir.path().join("a.log"), "a").unwrap();
        symlink(dir.path(), dir.path().join("circle")).unwrap();
        symlink(dir.path().join("a.log"), dir.path().join("b.log")).unwrap();
        symlink(outside.path(), dir.path().join("c.log")).unwrap();
        symlink("/nowhere", dir.path().join("d.log")).unwrap();

        let mut logs = Logs::default();
        logs.add_path(dir.path()).unwrap();
        let contents = contents(logs, dir.path());
        let expected = [("a.log", "a"), ("c.log", "outside")];
        assert_eq!(contents, expected.map(|(a, b)| (a.into(), b.into())));
    }

    #[test]
    fn gzip_with_several_parts_is_read_in_every_pass() {
        let bytes = [gzip("one\n"), gzip("two\n")].concat();
        let mut logs = Logs::default();
        logs.add_reader("stdin", Cursor::new(bytes)).unwrap();
        for _ in 0..2 {
            assert_eq!(read(&mut logs.files[0].input), "one\ntwo\n");
            logs.files[0].input.rewind().unwrap();
        }
        assert!(logs.notes().is_empty());
        assert!(!logs.are_named());
    }

    #[test]
    fn damaged_gzip_is_read_up_to_the_damage_in_every_pass() {
        let text: String = (0..50_000).map(|i| format!("line {i}\n")).collect();
        let mut bytes = gzip(&text);
        bytes.truncate(bytes.len() / 2);
        let mut logs = Logs::default();
        logs.add_reader("a.gz", Cursor::new(bytes)).unwrap();
        let first = read(&mut logs.files[0].input);
        assert!(first.len() > 10_000 && text.starts_with(&first));
        logs.files[0].input.rewind().unwrap();
        assert!(read(&mut logs.files[0].input) == first);
        assert_eq!(
            logs.notes(),
            ["Read only up to where the gzip data is damaged or cut off: a.gz"]
        );
    }

    #[test]
    fn files_that_are_closed_between_passes_are_opened_again() {
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(file.path(), "text").unwrap();
        for keep_open in [true, false] {
            let mut file = DiskFile {
                path: file.path().into(),
                file: Some(File::open(file.path()).unwrap()),
                keep_open,
            };
            for _ in 0..2 {
                assert_eq!(read(&mut file), "text");
                file.rewind().unwrap();
                assert_eq!(file.file.is_some(), keep_open);
            }
        }
    }

    #[test]
    fn long_lists_are_cut() {
        assert_eq!(list(&["a", "b", "c"]), "a, b, c");
        assert_eq!(list(&["a", "b", "c", "d", "e"]), "a, b, c and 2 more");
    }
}
