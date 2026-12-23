//! Reading a log in blocks of lines, so that it never has to fit in memory.
//!
//! logscan needs to go through a log more than once: grouping a line needs the header that the
//! *whole* log shares, and dividing a log into parts of time needs its last timestamp. So the
//! input must be seekable. [`Blocks::each`] is one pass over it.
//!
//! A block is the unit of parallel work. Where blocks end depends only on the log, not on the
//! number of cores, so the results don't depend on it either. They don't end inside a stack trace,
//! because its lines must be read together.

use std::io::{self, Read, Seek, SeekFrom};
use std::mem;

use rayon::prelude::*;

use crate::decode::Encoding;
use crate::trace;

/// A block ends after this many bytes, even if it has fewer lines than it may have.
const MAX_BLOCK_BYTES: usize = 16 << 20;
/// Blocks that wait to be worked on together hold about this many bytes at most.
const MAX_BATCH_BYTES: usize = 128 << 20;
/// How many lines at the end of a block to search for a stack trace that the block would cut.
const TAIL_LINES: usize = 2_000;
const MAX_TAIL_BYTES: usize = 4 << 20;
const READ_BYTES: usize = 1 << 20;

/// Consecutive lines of a log.
pub(crate) struct Block {
    /// 0-based position among the blocks. The same in every pass.
    pub index: usize,
    /// 0-based position in the log of its first line.
    pub first_line: usize,
    bytes: Vec<u8>,
    encoding: Encoding,
}

impl Block {
    pub fn into_text(self) -> String {
        self.encoding.decode(self.bytes)
    }
}

/// A log that can be read several times.
pub(crate) struct Blocks<R> {
    input: R,
    max_lines: usize,
    max_bytes: usize,
    /// Size of the log, known after the first pass. Lines that are added to the log later must
    /// not appear in only some of the passes.
    len: Option<u64>,
}

impl<R: Read + Seek + Send> Blocks<R> {
    pub fn new(input: R, max_lines: usize) -> Self {
        Blocks {
            input,
            max_lines: max_lines.max(1),
            max_bytes: MAX_BLOCK_BYTES,
            len: None,
        }
    }

    /// Read the whole log once. `work` runs on many blocks at the same time, while the next ones
    /// are being read. `each` gets the results in the order of the log.
    pub fn each<T: Send>(
        &mut self,
        work: impl Fn(Block) -> T + Sync,
        mut each: impl FnMut(T),
    ) -> io::Result<()> {
        self.input.seek(SeekFrom::Start(0))?;
        let mut pass = Pass {
            input: (&mut self.input).take(self.len.unwrap_or(u64::MAX)),
            max_lines: self.max_lines,
            max_bytes: self.max_bytes,
            encoding: Encoding::Utf8,
            buffer: Vec::new(),
            at_end: false,
            len: 0,
            index: 0,
            line: 0,
        };
        pass.start()?;
        let mut batch = pass.batch()?;
        while !batch.is_empty() {
            let (next, results) = rayon::join(
                || pass.batch(),
                || batch.into_par_iter().map(&work).collect::<Vec<T>>(),
            );
            results.into_iter().for_each(&mut each);
            batch = next?;
        }

        let len = pass.len;
        if self.len.is_some_and(|before| before != len) {
            return Err(changed());
        }
        self.len = Some(len);
        Ok(())
    }
}

/// The log was cut off or replaced between two passes, for example by log rotation.
pub(crate) fn changed() -> io::Error {
    io::Error::other("the log changed while it was being read. Try again, or use a copy of it")
}

struct Pass<R> {
    input: io::Take<R>,
    max_lines: usize,
    max_bytes: usize,
    encoding: Encoding,
    /// What was read and is not in a block yet.
    buffer: Vec<u8>,
    at_end: bool,
    /// Bytes read so far.
    len: u64,
    /// Position of the next block and of its first line.
    index: usize,
    line: usize,
}

impl<R: Read> Pass<R> {
    fn start(&mut self) -> io::Result<()> {
        self.fill()?;
        let (encoding, bom) = Encoding::detect(&self.buffer);
        self.encoding = encoding;
        self.buffer.drain(..bom);
        Ok(())
    }

    /// Read up to `READ_BYTES` more.
    fn fill(&mut self) -> io::Result<()> {
        let start = self.buffer.len();
        self.buffer.resize(start + READ_BYTES, 0);
        let mut end = start;
        while end < self.buffer.len() {
            match self.input.read(&mut self.buffer[end..]) {
                Ok(0) => {
                    self.at_end = true;
                    break;
                }
                Ok(n) => end += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        self.buffer.truncate(end);
        self.len += (end - start) as u64;
        Ok(())
    }

    /// The next few blocks, or none at the end of the log.
    fn batch(&mut self) -> io::Result<Vec<Block>> {
        // More than one for each thread, because some take longer than others.
        let max_blocks = rayon::current_num_threads() * 2;
        let mut blocks = Vec::new();
        let mut bytes = 0;
        while blocks.len() < max_blocks && bytes < MAX_BATCH_BYTES {
            let Some(block) = self.block()? else {
                break;
            };
            bytes += block.bytes.len();
            blocks.push(block);
        }
        Ok(blocks)
    }

    /// How many of the lines that end at `ends` to keep in the block. Leaves the last ones for
    /// the next block if they may belong to a stack trace that continues there.
    fn cut(&self, ends: &[usize]) -> usize {
        let skipped = ends.len().saturating_sub(TAIL_LINES);
        let start = if skipped > 0 { ends[skipped - 1] } else { 0 };
        let end = ends[ends.len() - 1];
        if end - start > MAX_TAIL_BYTES {
            return ends.len(); // such long lines are not a stack trace
        }
        let tail = self.encoding.decode(self.buffer[start..end].to_vec());
        let lines: Vec<&str> = tail.lines().collect();
        trace::last_cut(&lines).map_or(ends.len(), |cut| skipped + cut)
    }

    fn block(&mut self) -> io::Result<Option<Block>> {
        let (mut end, mut lines) = (0, 0);
        let mut ends = Vec::new();
        let mut searched = 0;
        loop {
            for line_end in self.encoding.line_ends(&self.buffer, searched) {
                end = line_end;
                lines += 1;
                ends.push(line_end);
                if lines == self.max_lines || end >= self.max_bytes {
                    break;
                }
            }
            if lines == self.max_lines || end >= self.max_bytes {
                if !self.at_end || end < self.buffer.len() {
                    lines = self.cut(&ends);
                    end = ends[lines - 1];
                }
                break;
            }
            if self.at_end {
                // The last line, if it has no line break.
                lines += usize::from(end < self.buffer.len());
                end = self.buffer.len();
                break;
            }
            // The last two bytes could be the first part of a line break.
            searched = self.buffer.len().saturating_sub(2).max(end);
            self.fill()?;
        }
        if end == 0 {
            return Ok(None);
        }

        let mut rest = Vec::with_capacity(end + 2 * READ_BYTES);
        rest.extend_from_slice(&self.buffer[end..]);
        self.buffer.truncate(end);
        let block = Block {
            index: self.index,
            first_line: self.line,
            bytes: mem::replace(&mut self.buffer, rest),
            encoding: self.encoding,
        };
        self.index += 1;
        self.line += lines;
        Ok(Some(block))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::decode;
    use std::io::Cursor;

    /// Position, first line and text of every block.
    fn read<R: Read + Seek + Send>(blocks: &mut Blocks<R>) -> io::Result<Vec<(usize, String)>> {
        let mut out = Vec::new();
        blocks.each(
            |b| (b.index, b.first_line, b.into_text()),
            |(index, first_line, text)| {
                assert_eq!(index, out.len());
                out.push((first_line, text));
            },
        )?;
        Ok(out)
    }

    fn utf16(text: &str, to_bytes: fn(u16) -> [u8; 2]) -> Vec<u8> {
        let units = std::iter::once(0xfeff).chain(text.encode_utf16());
        units.flat_map(to_bytes).collect()
    }

    #[test]
    fn blocks_have_the_same_text_as_the_whole_log() {
        // U+0A0A and U+0D0A have bytes that look like line breaks in UTF-16.
        let text = "INFO héllo 日本 🦀\r\n\n\u{0a0a}\u{0d0a}\n\u{0100}\nlast\r".repeat(3);
        let mut damaged = text.clone().into_bytes();
        damaged.extend(b"a\xff\nb\xe6\x97\n\xe6");
        let mut cut_off = utf16(&text, u16::to_le_bytes);
        cut_off.push(b'\n');
        for bytes in [
            Vec::new(),
            b"\n".to_vec(),
            b"\xef\xbb\xbf".to_vec(),
            text.clone().into_bytes(),
            format!("\u{feff}{text}").into_bytes(),
            damaged,
            utf16(&text, u16::to_le_bytes),
            utf16(&text, u16::to_be_bytes),
            cut_off,
        ] {
            let whole = decode(bytes.clone());
            for (max_lines, max_bytes) in [(1, 1_000), (2, 1_000), (1_000, 7), (1_000, 1_000)] {
                let mut blocks = Blocks::new(Cursor::new(&bytes), max_lines);
                blocks.max_bytes = max_bytes;
                let parts = read(&mut blocks).unwrap();
                assert_eq!(read(&mut blocks).unwrap(), parts, "second pass");

                let joined: String = parts.iter().map(|(_, text)| text.as_str()).collect();
                assert_eq!(joined, whole);
                let mut lines = 0;
                for (first_line, text) in &parts {
                    assert_eq!(*first_line, lines);
                    let n = text.lines().count();
                    assert!((1..=max_lines).contains(&n));
                    lines += n;
                }
                assert_eq!(lines, whole.lines().count());
            }
        }
    }

    #[test]
    fn lines_longer_than_one_read_stay_whole() {
        let long = "x".repeat(READ_BYTES + READ_BYTES / 2);
        let text = format!("a\n{long}\nb\n{long}");
        for bytes in [
            text.clone().into_bytes(),
            utf16(&text, u16::to_le_bytes),
            utf16(&text, u16::to_be_bytes),
        ] {
            let parts = read(&mut Blocks::new(Cursor::new(bytes), 1)).unwrap();
            let lines: Vec<&str> = parts.iter().map(|(_, text)| text.trim_end()).collect();
            assert!(lines == ["a", &long, "b", &long]);
        }
    }

    #[test]
    fn a_log_that_grows_or_shrinks_between_passes() {
        let mut blocks = Blocks::new(Cursor::new(b"a\nb\n".to_vec()), 10);
        let first = read(&mut blocks).unwrap();
        blocks.input.get_mut().extend(b"c\n");
        assert_eq!(read(&mut blocks).unwrap(), first);

        blocks.input.get_mut().truncate(2);
        let error = read(&mut blocks).unwrap_err().to_string();
        assert!(error.starts_with("the log changed"), "{error}");
    }
}
