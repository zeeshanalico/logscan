//! Watching a log while it is being written, to say when a new kind of error appears.
//!
//! [`Watcher`] adds the lines to a [`Drain`] as they come. An entry that starts a new cluster is a
//! new kind of entry. Two things make that harder than it sounds:
//!
//! - **The lines of a crash don't arrive all at once.** Lines wait for [`SETTLE`] before they are
//!   read, and those of a stack trace until its last line has waited that long.
//! - **The header is not known yet if the log has just started.** Without it, different errors can
//!   look alike, and the second one would be missed. So the first lines are kept, and grouped again
//!   whenever there are twice as many. An error that was missed is then reported late.

use std::collections::VecDeque;
use std::io::{self, Read, Seek, SeekFrom};
use std::mem;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::blocks::Blocks;
use crate::decode::Encoding;
use crate::drain::{learn, Cluster, Config, Drain};
use crate::files::{unsupported, GZIP};
use crate::header::Header;
use crate::sample::Sample;
use crate::summary::{
    group_digits, looks_like_trouble, max_chars, rare_text, short_example, truncate, write_location,
};
use crate::trace;

/// How long a line waits for more lines of the same stack trace.
const SETTLE: Duration = Duration::from_secs(1);
/// Don't wait if there are more lines than this.
const MAX_WAITING: usize = 20_000;
/// Read a line that has no line break after this time, or if it gets this long. A program that
/// crashes may not write one.
const MAX_UNFINISHED: Duration = Duration::from_secs(5);
const MAX_LINE_BYTES: usize = 16 << 20;

/// Look for the header for the first time after this many entries,
const FIRST_LOOK: usize = 50;
/// and for the last time after this many, or this many bytes.
const LAST_LOOK: usize = 10_000;
const MAX_KEPT_BYTES: usize = 16 << 20;

/// Of a log larger than `SMALL_LOG`, everything before about the last `TAIL_BYTES` is read in
/// parallel. The rest is read like new lines, because it can end in the middle of a stack trace.
const SMALL_LOG: u64 = 1 << 20;
const TAIL_BYTES: u64 = 64 << 10;

/// A kind of entry that the log didn't have before.
#[derive(Debug, Clone, Serialize)]
pub struct NewPattern {
    /// 1-based line number.
    pub line: usize,
    /// It contains an error-like word (error, panic, timeout, ...), or is a stack trace.
    pub flagged: bool,
    pub template: String,
    pub example: String,
    /// For a stack trace, the line of code that caused the error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(skip)]
    text: (String, Option<String>),
}

impl NewPattern {
    fn new(c: &Cluster) -> Self {
        let example = c.examples.first().map_or("", String::as_str);
        NewPattern {
            line: c.first_line,
            flagged: c.flagged,
            template: truncate(&c.template_string(), max_chars(c)),
            example: short_example(c, example),
            location: c.location().map(str::to_string),
            text: rare_text(c),
        }
    }

    /// Plain text for terminals, with a line break at the end.
    pub fn render(&self) -> String {
        let (title, example) = &self.text;
        let mark = if self.flagged { "!! " } else { "" };
        let line = group_digits(self.line as u64);
        let mut out = format!("line {line}  {mark}{title}\n");
        write_location(&mut out, self.location.as_deref());
        if let Some(example) = example {
            out.push_str(&format!("      e.g. {example}\n"));
        }
        out
    }
}

/// Finds new kinds of errors in a log that is being written.
///
/// It doesn't read a clock. Every call gets the current time, which must never go back.
///
/// ```
/// use logscan_core::{Config, Watcher};
/// use std::time::{Duration, Instant};
///
/// let start = Instant::now();
/// let mut watcher = Watcher::new(Config::default(), false);
/// watcher.add(b"INFO started\nERROR disk full\nERROR disk full\n", start);
/// let new = watcher.new_patterns(start + Duration::from_secs(1));
/// assert_eq!(new.len(), 1);
/// assert_eq!(new[0].example, "ERROR disk full");
/// ```
pub struct Watcher {
    config: Config,
    /// Report every new pattern, not only errors and trouble.
    all: bool,
    input: Lines,
    /// The unfinished line was in the log before, and nothing was added to it.
    is_old: bool,
    /// Lines so far in the current file.
    line: usize,
    waiting: VecDeque<Line>,
    drain: Drain,
    /// All entries so far, until the header is certain.
    kept: Option<Kept>,
}

struct Line {
    text: String,
    number: usize,
    at: Instant,
    known: bool,
}

struct Kept {
    entries: Vec<Entry>,
    bytes: usize,
    /// Look for the header when there are this many entries.
    next_look: usize,
}

/// A log line, or a stack trace.
struct Entry {
    lines: Vec<String>,
    number: usize,
    /// It was there before, or was reported. Nothing like it is new.
    known: bool,
}

impl Watcher {
    /// With `all`, every new pattern is reported, and not only those that look like errors or have
    /// a word such as `warn` or `cannot`.
    pub fn new(config: Config, all: bool) -> Self {
        let config = Config {
            max_examples: 1,
            ..config
        };
        Watcher {
            drain: Drain::new(config.clone()),
            config,
            all,
            input: Lines::default(),
            is_old: false,
            line: 0,
            waiting: VecDeque::new(),
            kept: Some(Kept {
                entries: Vec::new(),
                bytes: 0,
                next_look: FIRST_LOOK,
            }),
        }
    }

    /// Read what a log file already has, before anything else is added. Nothing in it is new.
    /// Afterwards, `file` is at the position from which to read what is added to it.
    pub fn learn(&mut self, mut file: impl Read + Seek + Send, now: Instant) -> io::Result<()> {
        let len = file.seek(SeekFrom::End(0))?;
        file.rewind()?;
        let mut head = Vec::new();
        file.by_ref().take(8).read_to_end(&mut head)?;
        let problem = if head.starts_with(GZIP) {
            Some("compressed with gzip")
        } else {
            unsupported(&head)
        };
        if let Some(problem) = problem {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("this is {problem}, so nothing will be added to it"),
            ));
        }

        let mut start = 0;
        if len > SMALL_LOG {
            let (encoding, bom) = Encoding::detect(&head);
            start = last_lines(&mut file, len, encoding, bom as u64)?;
            if start > 0 {
                let mut blocks = Blocks::start_of(&mut file, start, self.config.chunk_lines);
                (self.drain, self.line) = learn(&mut blocks, &self.config)?;
                self.kept = None;
                self.input.encoding = Some(encoding);
            }
        }
        file.seek(SeekFrom::Start(start))?;
        let mut rest = Vec::new();
        file.take(len - start).read_to_end(&mut rest)?;
        let lines = self.input.add(&rest, now);
        self.wait(lines, now, true);
        self.is_old = true;
        Ok(())
    }

    /// Add what was written to the log. It may end in the middle of a line.
    pub fn add(&mut self, bytes: &[u8], now: Instant) {
        self.is_old &= bytes.is_empty();
        let lines = self.input.add(bytes, now);
        self.wait(lines, now, false);
    }

    /// The log continues in a new file.
    pub fn next_file(&mut self, now: Instant) {
        self.end_line(now);
        self.input = Lines::default();
        self.line = 0;
    }

    /// Lines so far in the current file.
    pub fn lines(&self) -> usize {
        self.line
    }

    /// The new kinds of errors since the last call. An error is not in here before it is a second
    /// old, so call this often, also when nothing was added.
    pub fn new_patterns(&mut self, now: Instant) -> Vec<NewPattern> {
        if self.input.is_stuck(now) {
            self.end_line(now);
        }
        let mut cut = (self.waiting).partition_point(|line| now - line.at >= SETTLE);
        let is_full = self.waiting.len() > MAX_WAITING;
        if cut == 0 && !is_full {
            return Vec::new();
        }
        let lines: Vec<&str> = self.waiting.iter().map(|l| l.text.as_str()).collect();
        if is_full {
            cut = cut.max(trace::last_cut(&lines).unwrap_or(lines.len()));
        } else {
            for trace in trace::find(&lines).iter().rev() {
                let last = trace.lines[trace.lines.len() - 1];
                if trace.lines[0] < cut && last >= cut {
                    cut = trace.lines[0];
                }
            }
        }
        self.read(cut)
    }

    /// The remaining new kinds of errors, when nothing will be added anymore.
    pub fn finish(mut self, now: Instant) -> Vec<NewPattern> {
        self.end_line(now);
        self.read(self.waiting.len())
    }

    /// Read the last line although it has no end.
    fn end_line(&mut self, now: Instant) {
        let line = self.input.take_unfinished();
        self.wait(line, now, self.is_old);
    }

    fn wait(&mut self, lines: Vec<String>, at: Instant, known: bool) {
        for text in lines {
            self.line += 1;
            self.waiting.push_back(Line {
                text,
                number: self.line,
                at,
                known,
            });
        }
    }

    /// Read the first `n` lines that are waiting.
    fn read(&mut self, n: usize) -> Vec<NewPattern> {
        let lines: Vec<Line> = self.waiting.drain(..n).collect();
        let entries = entries(lines);
        let mut found = Vec::new();
        let Some(mut kept) = self.kept.take() else {
            for mut entry in entries {
                found.extend(self.check(&mut entry));
            }
            return found;
        };

        let start = kept.entries.len();
        for entry in entries {
            kept.bytes += entry.lines.iter().map(String::len).sum::<usize>();
            kept.entries.push(entry);
        }
        let is_last_look = kept.entries.len() >= LAST_LOOK || kept.bytes >= MAX_KEPT_BYTES;
        if kept.entries.len() < kept.next_look && !is_last_look {
            for entry in &mut kept.entries[start..] {
                found.extend(self.check(entry));
            }
            self.kept = Some(kept);
            return found;
        }

        let lines = kept.entries.iter().flat_map(|e| &e.lines);
        let text: String = lines.flat_map(|line| [line, "\n"]).collect();
        let header = Header::detect(&Sample::of(&text), self.config.prefix_depth);
        self.drain = Drain::with_header(self.config.clone(), Arc::new(header));
        for known in [true, false] {
            for entry in kept.entries.iter_mut().filter(|e| e.known == known) {
                found.extend(self.check(entry));
            }
        }
        if !is_last_look {
            kept.next_look = kept.entries.len() * 2;
            self.kept = Some(kept);
        }
        found.sort_by_key(|p| p.line);
        found
    }

    /// Add an entry, and report it if there was none like it.
    fn check(&mut self, entry: &mut Entry) -> Option<NewPattern> {
        let lines: Vec<&str> = entry.lines.iter().map(String::as_str).collect();
        let cluster = self.drain.add_and_check(&lines, entry.number)?;
        let wanted = self.all
            || cluster.flagged
            || cluster.warning
            || looks_like_trouble(&cluster.template_string());
        if entry.known || !wanted {
            return None;
        }
        entry.known = true;
        Some(NewPattern::new(cluster))
    }
}

/// Put the lines of each stack trace together.
fn entries(mut lines: Vec<Line>) -> Vec<Entry> {
    let texts: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
    let mut entry_of: Vec<usize> = (0..lines.len()).collect();
    for trace in trace::find(&texts) {
        for &i in &trace.lines {
            entry_of[i] = trace.lines[0];
        }
    }
    let mut entries: Vec<Entry> = Vec::new();
    let mut position = vec![0; lines.len()];
    for (i, line) in lines.iter_mut().enumerate() {
        let text = mem::take(&mut line.text);
        if entry_of[i] < i {
            // Lines of other containers may be between those of a trace.
            entries[position[entry_of[i]]].lines.push(text);
            continue;
        }
        position[i] = entries.len();
        entries.push(Entry {
            lines: vec![text],
            number: line.number,
            known: line.known,
        });
    }
    entries
}

/// Where the first line starts that is completely in about the last `TAIL_BYTES` of a file, or 0
/// if a line is so long that there is none.
fn last_lines(
    file: &mut (impl Read + Seek),
    len: u64,
    encoding: Encoding,
    bom: u64,
) -> io::Result<u64> {
    let mut size = TAIL_BYTES;
    while size < len - bom {
        // In UTF-16, every character starts an even number of bytes after the marker.
        let from = bom + (len - bom - size) / 2 * 2;
        file.seek(SeekFrom::Start(from))?;
        let mut bytes = Vec::new();
        file.by_ref().take(len - from).read_to_end(&mut bytes)?;
        if let Some(end) = encoding.line_ends(&bytes, 0).next() {
            return Ok(from + end as u64);
        }
        size *= 4;
    }
    Ok(0)
}

/// Splits what is read from a log into lines.
#[derive(Default)]
struct Lines {
    /// Not known before the first few bytes.
    encoding: Option<Encoding>,
    /// The start of a line that has no end yet.
    bytes: Vec<u8>,
    /// Bytes in which there is no line break.
    searched: usize,
    /// When the last of `bytes` came.
    changed: Option<Instant>,
    /// The start of this line was taken already, so leave out the rest.
    skip_rest: bool,
}

impl Lines {
    /// Returns the lines that are complete now.
    fn add(&mut self, bytes: &[u8], now: Instant) -> Vec<String> {
        if bytes.is_empty() {
            return Vec::new();
        }
        self.bytes.extend_from_slice(bytes);
        self.changed = Some(now);
        if self.encoding.is_none() && self.bytes.len() < 3 {
            return Vec::new(); // may be the start of a marker
        }
        let encoding = self.detect();
        let Some(end) = encoding.line_ends(&self.bytes, self.searched).last() else {
            // The last byte may be the first half of a line break in UTF-16.
            self.searched = self.bytes.len().saturating_sub(1);
            return Vec::new();
        };
        let rest = self.bytes.split_off(end);
        let text = encoding.decode(mem::replace(&mut self.bytes, rest));
        self.searched = 0;
        let skip = usize::from(mem::take(&mut self.skip_rest));
        text.lines().skip(skip).map(str::to_string).collect()
    }

    fn detect(&mut self) -> Encoding {
        *self.encoding.get_or_insert_with(|| {
            let (encoding, bom) = Encoding::detect(&self.bytes);
            self.bytes.drain(..bom);
            encoding
        })
    }

    /// Has the last line been without an end for too long?
    fn is_stuck(&self, now: Instant) -> bool {
        self.bytes.len() > MAX_LINE_BYTES
            || !self.bytes.is_empty() && self.changed.is_some_and(|at| now - at >= MAX_UNFINISHED)
    }

    /// Take the last line although it has no end. If more of it comes, that is left out.
    fn take_unfinished(&mut self) -> Vec<String> {
        let encoding = self.detect();
        let half = match encoding {
            Encoding::Utf8 => 0,
            Encoding::Utf16Le | Encoding::Utf16Be => self.bytes.len() % 2,
        };
        let rest = self.bytes.split_off(self.bytes.len() - half);
        let text = encoding.decode(mem::replace(&mut self.bytes, rest));
        self.searched = 0;
        if text.is_empty() || mem::replace(&mut self.skip_rest, true) {
            return Vec::new();
        }
        text.lines().map(str::to_string).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const CRASH: &str = "\
Exception in thread \"main\" java.lang.IllegalStateException: no order 7
\tat com.acme.Orders.load(Orders.java:42)
\tat com.acme.Main.main(Main.java:9)
";

    /// A watcher and a clock that only moves when told to.
    struct Test {
        watcher: Watcher,
        now: Instant,
    }

    impl Test {
        fn new(all: bool) -> Self {
            Test {
                watcher: Watcher::new(Config::default(), all),
                now: Instant::now(),
            }
        }

        fn after(log: impl AsRef<[u8]>) -> Self {
            let mut test = Test::new(false);
            let log = Cursor::new(log.as_ref().to_vec());
            test.watcher.learn(log, test.now).unwrap();
            test
        }

        fn add(&mut self, text: impl AsRef<[u8]>) {
            self.watcher.add(text.as_ref(), self.now);
        }

        /// The examples of what is new after this many milliseconds.
        fn wait(&mut self, ms: u64) -> Vec<String> {
            self.now += Duration::from_millis(ms);
            let new = self.watcher.new_patterns(self.now);
            new.into_iter().map(|p| p.example).collect()
        }

        fn new_after(&mut self, text: impl AsRef<[u8]>) -> Vec<String> {
            self.add(text);
            self.wait(1_000)
        }
    }

    fn utf16(text: &str) -> Vec<u8> {
        text.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    #[test]
    fn each_kind_of_error_is_reported_once() {
        let mut test = Test::new(false);
        assert_eq!(
            test.new_after("INFO job 1 done\nERROR job 2 failed\nERROR job 3 failed\n"),
            ["ERROR job 2 failed"]
        );
        assert!(test.new_after("ERROR job 4 failed\n").is_empty());
        let new = "INFO user bob\nWARN disk almost full\nINFO cannot open cache\n";
        assert_eq!(
            test.new_after(new),
            ["WARN disk almost full", "INFO cannot open cache"]
        );
        assert_eq!(
            Test::new(true).new_after("INFO started\n"),
            ["INFO started"]
        );
    }

    #[test]
    fn what_a_log_already_has_is_not_new() {
        let small = "INFO started\nERROR job 1 failed\n".to_string();
        let large = small.repeat(50_000);
        for (log, line) in [(small, 4), (large, 100_002)] {
            for log in [
                log.clone().into_bytes(),
                [vec![0xff, 0xfe], utf16(&log)].concat(),
            ] {
                let is_utf16 = log.starts_with(&[0xff]);
                let mut test = Test::after(log);
                let text = "ERROR job 2 failed\nERROR disk full\n";
                test.add(if is_utf16 { utf16(text) } else { text.into() });
                test.now += SETTLE;
                let new = test.watcher.new_patterns(test.now);
                assert_eq!(new.len(), 1, "{new:?}");
                assert_eq!((new[0].line, &*new[0].example), (line, "ERROR disk full"));
            }
        }
    }

    #[test]
    fn a_crash_is_reported_once_it_is_complete() {
        let mut test = Test::new(false);
        let (start, end) = CRASH.split_at(CRASH.len() - 40);
        test.add(start);
        assert!(test.wait(700).is_empty());
        test.add(end);
        assert!(test.wait(700).is_empty());
        test.now += Duration::from_millis(300);
        let new = test.watcher.new_patterns(test.now);
        assert_eq!(new.len(), 1, "{new:?}");
        assert_eq!(
            new[0].render(),
            "line 1  !! Exception in thread \"main\" java.lang.IllegalStateException: no order 7\n      \
             caused at com.acme.Orders.load(Orders.java:42)\n"
        );
        assert!(test.new_after(CRASH).is_empty());
    }

    /// Otherwise its last lines would look like a crash of their own.
    #[test]
    fn a_crash_may_be_half_written_at_the_start() {
        let (start, end) = CRASH.split_at(CRASH.len() - 40);
        for before in [0, 60_000] {
            let log = "INFO all is well here\n".repeat(before) + start;
            assert!(Test::after(log).new_after(end).is_empty());
        }
    }

    /// Without the header, these two errors look alike.
    #[test]
    fn an_error_that_is_hidden_at_first_is_reported_when_the_header_is_known() {
        let line =
            |i: usize, text: &str| format!("Dec 10 06:55:{:02} web app[{i}]: {text}\n", i % 60);
        let mut test = Test::new(false);
        let mut found = test.new_after(line(1, "error db.gone"));
        found.extend(test.new_after(line(2, "error disk.full")));
        assert_eq!(found.len(), 1, "{found:?}");
        for i in 3..500 {
            let text = [
                "started",
                "job 7 done",
                "GET /users/3 200 ok",
                "error db.gone",
            ][i % 4];
            found.extend(test.new_after(line(i, text)));
        }
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found[1].ends_with("error disk.full"));
    }

    #[test]
    fn errors_that_differ_in_one_word_are_both_new() {
        let mut test = Test::new(false);
        let error =
            |i: usize, state: &str| format!("ERROR [instance: {i}] VM {state} by the host\n");
        assert_eq!(test.new_after(error(1, "stopped")).len(), 1);
        assert_eq!(test.new_after(error(2, "destroyed")).len(), 1);
        assert!(test.new_after(error(3, "stopped")).is_empty());
        assert!(test.new_after(error(4, "destroyed")).is_empty());
    }

    #[test]
    fn a_stack_below_an_info_line_is_not_reported() {
        let stack =
            "Stack (most recent call last):\n  File \"/app/main.py\", line 9, in load\n    x()\n";
        let mut test = Test::new(false);
        test.add("INFO cache miss\n");
        assert!(test.wait(700).is_empty());
        assert!(test.new_after(stack).is_empty());
        assert_eq!(test.new_after(format!("ERROR lost\n{stack}")).len(), 1);
    }

    #[test]
    fn a_line_without_an_end_is_read_after_a_while() {
        let mut test = Test::new(false);
        test.add("FATAL out of memory");
        assert!(test.wait(4_000).is_empty());
        assert!(test.wait(1_000).is_empty()); // it is a line now, and waits like any other
        assert_eq!(test.wait(1_000), ["FATAL out of memory"]);
        assert_eq!(
            test.new_after(" error at the end\nERROR disk full\n"),
            ["ERROR disk full"]
        );

        let mut test = Test::after("INFO started\nFATAL out of memory");
        assert!(test.wait(5_000).is_empty());
        assert!(test.wait(1_000).is_empty());
    }

    #[test]
    fn a_new_file_starts_at_line_1() {
        let mut test = Test::after("INFO started\nERROR job 1 failed\n");
        test.add("FATAL lost");
        test.watcher.next_file(test.now);
        test.add(
            [
                vec![0xff, 0xfe],
                utf16("ERROR job 2 failed\nERROR disk full\n"),
            ]
            .concat(),
        );
        test.now += SETTLE;
        let new = test.watcher.new_patterns(test.now);
        let new: Vec<_> = new.iter().map(|p| (p.line, p.example.as_str())).collect();
        assert_eq!(new, [(3, "FATAL lost"), (2, "ERROR disk full")]);
    }

    /// Whatever the pieces in which a log arrives, the same errors are found.
    #[test]
    fn pieces_do_not_matter() {
        let text = format!("INFO ä\r\n{CRASH}ERROR disk full\r\nERROR job 5 failed\r\nFATAL é");
        for bytes in [
            text.clone().into_bytes(),
            [vec![0xff, 0xfe], utf16(&text)].concat(),
        ] {
            for size in [1, 2, 3, 7, 1_000] {
                let mut test = Test::new(false);
                bytes.chunks(size).for_each(|piece| test.add(piece));
                let new = test.watcher.finish(test.now);
                let new: Vec<_> = new.iter().map(|p| (p.line, p.example.as_str())).collect();
                assert_eq!(new.len(), 4, "{size}: {new:?}");
                assert_eq!(
                    new[1..],
                    [
                        (5, "ERROR disk full"),
                        (6, "ERROR job 5 failed"),
                        (7, "FATAL é")
                    ]
                );
            }
        }
    }

    #[test]
    fn a_compressed_log_is_rejected() {
        let mut watcher = Watcher::new(Config::default(), false);
        let log = Cursor::new(b"\x1f\x8b\x08\0\0".to_vec());
        let error = watcher.learn(log, Instant::now()).unwrap_err();
        assert!(error.to_string().contains("compressed with gzip"));
    }
}
