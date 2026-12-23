//! Opens the log that a command reads.

use std::fs::File;
use std::io::{self, BufWriter, Read, Seek, Write};
use std::path::Path;

use anyhow::{Context, Result};

/// Keep this much of piped input in memory, and move it to a temporary file if there is more.
const MAX_PIPED_BYTES: usize = 64 << 20;

/// A log that can be read more than once.
pub trait Log: Read + Seek + Send {}

impl<T: Read + Seek + Send> Log for T {}

/// Open a log file, or stdin if the path is `-`.
pub fn open(path: &Path) -> Result<Box<dyn Log>> {
    if path.as_os_str() == "-" {
        return keep(io::stdin().lock(), MAX_PIPED_BYTES).context("reading stdin");
    }
    let reading = || format!("reading {}", path.display());
    let file = File::open(path).with_context(reading)?;
    if file.metadata().with_context(reading)?.is_file() {
        Ok(Box::new(file))
    } else {
        // Such as a named pipe, or `<(zcat app.log.gz)` in a shell.
        keep(file, MAX_PIPED_BYTES).with_context(reading)
    }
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
