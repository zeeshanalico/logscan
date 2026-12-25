//! Reading a log in blocks of lines, so that it never has to fit in memory.
//!
//! logscan needs to go through a log more than once: grouping a line needs the header that the
//! *whole* log shares, and dividing a log into parts of time needs its last timestamp. So the
//! input must be seekable. [`Blocks::each`] is one pass over it. Small logs are kept in memory after
//! the first pass, because reading and decoding them again takes longer than most of the work.
//!
//! A block is the unit of parallel work. Where blocks end depends only on the log, not on the
//! number of cores, so the results don't depend on it either. They don't end inside a stack trace,
//! because its lines must be read together. Every file has its own blocks.

use std::io::{self, Read};
use std::mem;

use rayon::prelude::*;

use crate::decode::Encoding;
use crate::files::{Input, Logs};
use crate::trace;

/// A block ends after this many bytes, even if it has fewer lines than it may have.
const MAX_BLOCK_BYTES: usize = 16 << 20;
/// Blocks that wait to be worked on together hold about this many bytes at most.
const MAX_BATCH_BYTES: usize = 128 << 20;
/// How many lines at the end of a block to search for a stack trace that the block would cut.
const TAIL_LINES: usize = 2_000;
const MAX_TAIL_BYTES: usize = 4 << 20;
const READ_BYTES: usize = 1 << 20;
/// Logs that together have up to this size are read only once.
const MAX_KEPT_BYTES: u64 = 128 << 20;

/// Consecutive lines of a log.
pub(crate) struct Block {
    /// Position in [`Logs::files`] of the file that it is from.
    pub file: usize,
    /// 0-based position among the blocks of the file. The same in every pass.
    pub index: usize,
    /// 0-based position in the file of its first line.
    pub first_line: usize,
    pub text: String,
}

/// A block that is not decoded yet.
struct RawBlock {
    file: usize,
    index: usize,
    first_line: usize,
    bytes: Vec<u8>,
    encoding: Encoding,
}

impl RawBlock {
    fn decode(self) -> Block {
        Block {
            file: self.file,
            index: self.index,
            first_line: self.first_line,
            text: self.encoding.decode(self.bytes),
        }
    }
}

/// Logs that can be read several times.
pub(crate) struct Blocks<'a> {
    logs: Logs<'a>,
    max_lines: usize,
    max_bytes: usize,
    /// Size of every file, known after the first pass. Lines that are added to a log later must
    /// not appear in only some of the passes.
    lens: Option<Vec<u64>>,
    max_kept_bytes: u64,
    /// All blocks, if the logs are small and were read before.
    kept: Option<Vec<Block>>,
}

impl<'a> Blocks<'a> {
    pub fn new(logs: impl Into<Logs<'a>>, max_lines: usize) -> Self {
        Blocks {
            logs: logs.into(),
            max_lines: max_lines.max(1),
            max_bytes: MAX_BLOCK_BYTES,
            lens: None,
            max_kept_bytes: MAX_KEPT_BYTES,
            kept: None,
        }
    }

    /// Only the first `len` bytes of one log. A line must end there.
    pub fn start_of(log: impl Into<Logs<'a>>, len: u64, max_lines: usize) -> Self {
        Blocks {
            lens: Some(vec![len]),
            ..Blocks::new(log, max_lines)
        }
    }

    pub fn logs(&self) -> &Logs<'a> {
        &self.logs
    }

    /// Size of all files together, or 0 before the first pass.
    pub fn total_bytes(&self) -> u64 {
        self.lens.iter().flatten().sum()
    }

    /// Change the order of the files. `order` has the current position of every file.
    pub fn reorder(&mut self, order: &[usize]) {
        self.logs.files = in_order(mem::take(&mut self.logs.files), order);
        self.lens = self.lens.take().map(|lens| in_order(lens, order));
        if let Some(kept) = &mut self.kept {
            let mut positions = vec![0; order.len()];
            for (new, &old) in order.iter().enumerate() {
                positions[old] = new;
            }
            for block in kept.iter_mut() {
                block.file = positions[block.file];
            }
            kept.sort_by_key(|block| (block.file, block.index));
        }
    }

    /// Read all files once. `work` runs on many blocks at the same time, while the next ones
    /// are being read. `each` gets the results in the order of the files and their lines.
    pub fn each<T: Send>(
        &mut self,
        work: impl Fn(&Block) -> T + Sync,
        mut each: impl FnMut(T),
    ) -> io::Result<()> {
        if let Some(kept) = &self.kept {
            for batch in kept.chunks(max_batch_blocks()) {
                let results: Vec<T> = batch.par_iter().map(&work).collect();
                results.into_iter().for_each(&mut each);
            }
            return Ok(());
        }

        // A log can be larger than its file, if that is gzip, or grow while it is read.
        let min_size: u64 = self.logs.files.iter().map(|f| f.size).sum();
        let mut kept = (min_size <= self.max_kept_bytes).then(Vec::new);
        let lens = self.lens.as_deref();
        let mut pass = Pass {
            logs: &mut self.logs,
            max_lines: self.max_lines,
            max_bytes: self.max_bytes,
            lens,
            read: Vec::new(),
            total: 0,
            current: None,
        };
        let mut batch = pass.batch()?;
        while !batch.is_empty() {
            if pass.total > self.max_kept_bytes {
                kept = None;
            }
            let keep = kept.is_some();
            let work = |raw: RawBlock| {
                let block = raw.decode();
                (work(&block), keep.then_some(block))
            };
            let (next, results) = rayon::join(
                || pass.batch(),
                || batch.into_par_iter().map(work).collect::<Vec<_>>(),
            );
            for (result, block) in results {
                each(result);
                if let (Some(kept), Some(block)) = (&mut kept, block) {
                    kept.push(block);
                }
            }
            batch = next?;
        }
        let read = pass.read;
        self.lens = Some(read);
        self.kept = kept;
        Ok(())
    }
}

/// How many blocks to work on together. More than one for each thread, because some take longer
/// than others.
fn max_batch_blocks() -> usize {
    rayon::current_num_threads() * 2
}

pub(crate) fn in_order<T>(items: Vec<T>, order: &[usize]) -> Vec<T> {
    let mut items: Vec<Option<T>> = items.into_iter().map(Some).collect();
    let next = order.iter().filter_map(|&i| items[i].take());
    next.collect()
}

/// The log was cut off or replaced between two passes, for example by log rotation.
pub(crate) fn changed() -> io::Error {
    io::Error::other("the log changed while it was being read. Try again, or use a copy of it")
}

/// Goes through all files.
struct Pass<'p, 'a> {
    logs: &'p mut Logs<'a>,
    max_lines: usize,
    max_bytes: usize,
    /// Read no more than this of each file.
    lens: Option<&'p [u64]>,
    /// Bytes read of each file that is finished.
    read: Vec<u64>,
    /// Bytes in the blocks so far.
    total: u64,
    current: Option<FilePass>,
}

/// Goes through one file.
struct FilePass {
    max_len: u64,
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

impl Pass<'_, '_> {
    /// The next few blocks, or none after the last file.
    fn batch(&mut self) -> io::Result<Vec<RawBlock>> {
        let max_blocks = max_batch_blocks();
        let mut blocks = Vec::new();
        let mut bytes = 0;
        while blocks.len() < max_blocks && bytes < MAX_BATCH_BYTES {
            let file = self.read.len();
            if file == self.logs.files.len() {
                break;
            }
            match self.block(file).map_err(|e| self.logs.error(file, e))? {
                Some(block) => {
                    bytes += block.bytes.len();
                    self.total += block.bytes.len() as u64;
                    blocks.push(block);
                }
                None => self.current = None,
            }
        }
        Ok(blocks)
    }

    /// The next block of this file. At its end, there is none, and the next file is up.
    fn block(&mut self, file: usize) -> io::Result<Option<RawBlock>> {
        let input = &mut *self.logs.files[file].input;
        let max_len = self.lens.map(|lens| lens[file]);
        let current = match &mut self.current {
            Some(current) => current,
            None => {
                input.rewind()?;
                let max_len = max_len.unwrap_or(u64::MAX);
                self.current.insert(FilePass::start(input, max_len)?)
            }
        };
        let block = current.block(input, file, self.max_lines, self.max_bytes)?;
        if block.is_none() {
            if max_len.is_some_and(|before| before != current.len) {
                return Err(changed());
            }
            input.rewind()?; // may close the file
            self.read.push(current.len);
        }
        Ok(block)
    }
}

impl FilePass {
    fn start(input: &mut dyn Input, max_len: u64) -> io::Result<Self> {
        let mut pass = FilePass {
            max_len,
            encoding: Encoding::Utf8,
            buffer: Vec::new(),
            at_end: false,
            len: 0,
            index: 0,
            line: 0,
        };
        pass.fill(input)?;
        let (encoding, bom) = Encoding::detect(&pass.buffer);
        pass.encoding = encoding;
        pass.buffer.drain(..bom);
        Ok(pass)
    }

    /// Read up to `READ_BYTES` more.
    fn fill(&mut self, input: &mut dyn Input) -> io::Result<()> {
        let mut input = input.take(self.max_len - self.len);
        let start = self.buffer.len();
        self.buffer.resize(start + READ_BYTES, 0);
        let mut end = start;
        while end < self.buffer.len() {
            match input.read(&mut self.buffer[end..]) {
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

    fn block(
        &mut self,
        input: &mut dyn Input,
        file: usize,
        max_lines: usize,
        max_bytes: usize,
    ) -> io::Result<Option<RawBlock>> {
        let (mut end, mut lines) = (0, 0);
        let mut ends = Vec::new();
        let mut searched = 0;
        loop {
            let line_ends = (self.encoding).line_ends_of(&self.buffer, searched, self.at_end);
            for line_end in line_ends {
                end = line_end;
                lines += 1;
                ends.push(line_end);
                if lines == max_lines || end >= max_bytes {
                    break;
                }
            }
            if lines == max_lines || end >= max_bytes {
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
            // The last bytes could be the first part of a line break, or a carriage return
            // before a line feed that was not read yet.
            searched = self.buffer.len().saturating_sub(4).max(end);
            self.fill(input)?;
        }
        if end == 0 {
            return Ok(None);
        }

        let mut rest = Vec::with_capacity(end + 2 * READ_BYTES);
        rest.extend_from_slice(&self.buffer[end..]);
        self.buffer.truncate(end);
        let block = RawBlock {
            file,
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
    use std::io::{Cursor, Seek, SeekFrom};
    use std::sync::{Arc, Mutex};

    /// Position, first line and text of every block.
    fn read(blocks: &mut Blocks) -> io::Result<Vec<(usize, String)>> {
        let mut out = Vec::new();
        blocks.each(
            |b| (b.index, b.first_line, b.text.clone()),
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
                assert!(blocks.kept.is_some());
                assert_eq!(
                    read(&mut blocks).unwrap(),
                    parts,
                    "second pass, from memory"
                );

                let mut blocks = Blocks::new(Cursor::new(&bytes), max_lines);
                blocks.max_bytes = max_bytes;
                blocks.max_kept_bytes = 0;
                assert_eq!(read(&mut blocks).unwrap(), parts, "not kept");
                assert!(blocks.kept.is_none() || parts.is_empty());
                assert_eq!(read(&mut blocks).unwrap(), parts, "second pass, read again");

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
    fn lines_that_end_with_a_carriage_return_are_separate() {
        let text = "INFO up\rERROR disk full\rINFO bye\r";
        let without_bom = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        for bytes in [
            text.as_bytes().to_vec(),
            utf16(text, u16::to_be_bytes),
            without_bom,
        ] {
            let parts = read(&mut Blocks::new(Cursor::new(bytes), 1)).unwrap();
            let lines: Vec<(usize, &str)> = parts
                .iter()
                .map(|(n, text)| (*n, text.trim_end()))
                .collect();
            assert_eq!(
                lines,
                [(0, "INFO up"), (1, "ERROR disk full"), (2, "INFO bye")]
            );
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

    /// A log that others can change while it is being read.
    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Cursor<Vec<u8>>>>);

    impl Read for Shared {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.0.lock().unwrap().read(buffer)
        }
    }

    impl Seek for Shared {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.0.lock().unwrap().seek(to)
        }
    }

    #[test]
    fn a_log_that_grows_or_shrinks_between_passes() {
        let log = Shared::default();
        let change = |f: fn(&mut Vec<u8>)| f(log.0.lock().unwrap().get_mut());
        change(|bytes| bytes.extend(b"a\nb\n"));
        let mut blocks = Blocks::new(log.clone(), 10);
        blocks.max_kept_bytes = 0;
        let first = read(&mut blocks).unwrap();
        change(|bytes| bytes.extend(b"c\n"));
        assert_eq!(read(&mut blocks).unwrap(), first);

        change(|bytes| bytes.truncate(2));
        let error = read(&mut blocks).unwrap_err().to_string();
        assert!(error.starts_with("the log changed"), "{error}");
    }

    #[test]
    fn files_have_their_own_blocks_and_encoding() {
        check_files(0);
        check_files(MAX_KEPT_BYTES);
    }

    fn check_files(max_kept_bytes: u64) {
        let mut logs = Logs::default();
        let files = ["a\nb\nlast", "", "é\n", "c\nd\ne\n"];
        for (i, text) in files.iter().enumerate() {
            let bytes = if i == 2 {
                utf16(text, u16::to_le_bytes)
            } else {
                text.as_bytes().to_vec()
            };
            logs.add_reader(i.to_string(), Cursor::new(bytes)).unwrap();
        }
        let mut blocks = Blocks::new(logs, 2);
        blocks.max_kept_bytes = max_kept_bytes;
        let mut read = |expected: &[(usize, usize, usize, &str)]| {
            let mut out = Vec::new();
            blocks
                .each(
                    |b| (b.file, b.index, b.first_line, b.text.clone()),
                    |block| out.push(block),
                )
                .unwrap();
            let out: Vec<_> = out.iter().map(|b| (b.0, b.1, b.2, b.3.as_str())).collect();
            assert_eq!(out, expected);
            blocks.reorder(&[3, 2, 1, 0]);
        };
        read(&[
            (0, 0, 0, "a\nb\n"),
            (0, 1, 2, "last"),
            (2, 0, 0, "é\n"),
            (3, 0, 0, "c\nd\n"),
            (3, 1, 2, "e\n"),
        ]);
        read(&[
            (0, 0, 0, "c\nd\n"),
            (0, 1, 2, "e\n"),
            (1, 0, 0, "é\n"),
            (3, 0, 0, "a\nb\n"),
            (3, 1, 2, "last"),
        ]);
    }
}
