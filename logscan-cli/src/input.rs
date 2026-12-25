//! Opens the logs that a command reads.

use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Seek, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use logscan_core::Logs;

/// Keep this much of piped input in memory, and move it to a temporary file if there is more.
const MAX_PIPED_BYTES: usize = 64 << 20;

/// A log that can be read more than once.
trait Log: Read + Seek + Send {}

impl<T: Read + Seek + Send> Log for T {}

/// Open log files and folders of them. The path `-` is stdin.
pub fn open(paths: &[PathBuf]) -> Result<Logs<'static>> {
    stdin_once(paths)?;
    let mut logs = Logs::default();
    for path in paths {
        if path.as_os_str() == "-" {
            let input = keep(io::stdin().lock(), MAX_PIPED_BYTES).context("reading stdin")?;
            logs.add_reader("stdin", input).context("reading stdin")?;
        } else {
            add(&mut logs, path).with_context(|| format!("reading {}", path.display()))?;
        }
    }
    Ok(logs)
}

/// Stdin can be read only once, so `-` can be given only once.
pub fn stdin_once(paths: &[PathBuf]) -> Result<()> {
    if paths.iter().filter(|path| path.as_os_str() == "-").count() > 1 {
        bail!("stdin can be read only once. Don't give `-` more than once");
    }
    Ok(())
}

fn add(logs: &mut Logs, path: &Path) -> Result<()> {
    let meta = fs::metadata(path)?;
    if meta.is_file() || meta.is_dir() {
        logs.add_path(path)?;
    } else {
        // Such as a named pipe, or `<(zcat app.log.gz)` in a shell.
        check_pipe(&meta)?;
        let input = keep(File::open(path)?, MAX_PIPED_BYTES)?;
        logs.add_reader(path.display().to_string(), input)?;
    }
    Ok(())
}

/// Something that is not a file or folder is read only if it is a pipe. A device such as
/// `/dev/zero` never ends, and a terminal has no log.
#[cfg(unix)]
pub fn check_pipe(meta: &fs::Metadata) -> Result<()> {
    use std::os::unix::fs::FileTypeExt;
    if !meta.file_type().is_fifo() {
        bail!("this is a device or socket, not a file, folder or pipe. Give `-` to read stdin");
    }
    Ok(())
}

/// Other systems don't say what is a pipe.
#[cfg(not(unix))]
pub fn check_pipe(_meta: &fs::Metadata) -> Result<()> {
    Ok(())
}

/// Keep input that can be read only once. The operating system deletes the temporary file when
/// logscan ends, even if it is killed.
fn keep(mut input: impl Read, max_memory: usize) -> Result<Box<dyn Log>> {
    let mut kept = BufWriter::with_capacity(1 << 20, tempfile::spooled_tempfile(max_memory));
    let mut buffer = vec![0; 1 << 16];
    loop {
        let n = match input.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        kept.write_all(&buffer[..n]).with_context(no_room)?;
    }
    let mut kept = kept
        .into_inner()
        .map_err(io::IntoInnerError::into_error)
        .with_context(no_room)?;
    kept.rewind()?;
    Ok(Box::new(kept))
}

fn no_room() -> String {
    let variable = if cfg!(windows) { "TMP" } else { "TMPDIR" };
    format!(
        "large piped input is kept in a temporary file, which could not be written in {}. Save \
         the log to a file and give its path, or set {variable} to a folder with more space",
        std::env::temp_dir().display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn piped_input_can_be_read_again_from_memory_or_disk() {
        let text = "INFO started\n".repeat(200_000);
        for max_memory in [text.len(), 1_000] {
            let mut log = keep(text.as_bytes(), max_memory).unwrap();
            for _ in 0..2 {
                let mut read = String::new();
                log.read_to_string(&mut read).unwrap();
                assert!(read == text);
                log.rewind().unwrap();
            }
        }
    }
}
