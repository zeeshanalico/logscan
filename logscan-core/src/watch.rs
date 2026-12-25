//! Watching a log while it is being written, to say when a new kind of error appears, or a known
//! one becomes much more frequent.
//!
//! [`Watcher`] adds the lines to a [`Drain`] as they come. An entry that starts a new cluster is a
//! new kind of entry. [`WatchGroup`] does this for several logs. Two things make that harder than it sounds:
//!
//! - **The lines of a crash don't arrive all at once.** Lines wait for [`SETTLE`] before they are
//!   read, and those of a stack trace until its last line has waited that long.
//! - **The header is not known yet if the log has just started.** Without it, different errors can
//!   look alike, and the second one would be missed. So the first lines are kept, and grouped again
//!   whenever there are twice as many. An error that was missed is then reported late.
//!
//! [`Rate`] counts how often each kind was added in the last minute. Its average before that is over
//! the minutes in which anything was written, so that nights without traffic don't make every
//! morning look like a surge. What a file already has is part of it if the file has times. New
//! lines count when they arrive.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::mem;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::blocks::Blocks;
use crate::decode::{decode, Encoding};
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

/// A kind is more frequent if it has at least this many entries in the last minute,
const MIN_SURGE: u64 = 10;
/// and at least this many times as many as in an average minute before,
const MIN_RATIO: f64 = 5.0;
/// of which there must be this many.
const MIN_MINUTES: u64 = 5;
/// Report it again only after its rate was normal for this long.
const CALM: Duration = Duration::from_secs(600);
/// What comes this soon through a pipe, or in a new file, may be old lines, as from
/// `docker logs -f`.
const BACKLOG: Duration = Duration::from_secs(10);
/// The last minute is counted in this many parts.
const PARTS: usize = 6;
const PART: Duration = Duration::from_secs(10);

/// A kind of entry that the log didn't have before, or that is much more frequent now.
#[derive(Debug, Clone, Serialize)]
pub struct NewPattern {
    /// The log that it is in, if [`WatchGroup`] watches several.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// 1-based line number.
    pub line: usize,
    /// It contains an error-like word (error, panic, timeout, ...), or is a stack trace.
    pub flagged: bool,
    pub template: String,
    pub example: String,
    /// For a stack trace, the line of code that caused the error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    /// Set if this kind is not new, but became much more frequent. `line` and `example` are then its
    /// latest entry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub surge: Option<Surge>,
    /// Tells apart the kinds that were new. [`Repeat::kind`] refers to it. It means nothing for a
    /// surge.
    #[serde(skip)]
    pub kind: usize,
    #[serde(skip)]
    text: (String, Option<String>),
    /// The whole entry.
    #[serde(skip)]
    lines: Vec<String>,
}

/// How much more frequent a known kind of entry became.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Surge {
    /// Entries in the last minute.
    pub last_minute: u64,
    /// Entries in an average minute before, not counting minutes in which the log had no lines.
    pub per_minute_before: f64,
}

/// More entries of a kind that was reported as new.
#[derive(Debug, Clone, PartialEq)]
pub struct Repeat {
    /// The [`NewPattern::kind`] that these entries have.
    pub kind: usize,
    pub count: u64,
    /// The log and line of the latest one.
    pub file: Option<String>,
    pub line: usize,
}

impl NewPattern {
    fn new(c: &Cluster, entry: &Entry) -> Self {
        let example = c.examples.first().map_or("", String::as_str);
        NewPattern {
            file: None,
            line: c.first_line,
            flagged: c.flagged,
            template: truncate(&c.template_string(), max_chars(c)),
            example: short_example(c, example),
            location: c.location().map(str::to_string),
            surge: None,
            kind: 0,
            text: rare_text(c),
            lines: entry.lines.clone(),
        }
    }

    fn surge(c: &Cluster, latest: &Entry, surge: Surge) -> Self {
        let example = short_example(c, &latest.lines.join("\n"));
        NewPattern {
            line: latest.number,
            surge: Some(surge),
            text: (example.clone(), None),
            example,
            ..NewPattern::new(c, latest)
        }
    }

    /// Plain text for terminals, with a line break at the end.
    pub fn render(&self) -> String {
        let (title, example) = &self.text;
        let mark = if self.flagged { "!! " } else { "" };
        let line = group_digits(self.line as u64);
        let surge = self.surge.map_or(String::new(), |s| {
            let before = match s.per_minute_before {
                n if n < 0.1 => "less than 0.1".to_string(),
                n if n < 9.95 => format!("{n:.1}"),
                n => group_digits(n.round() as u64),
            };
            let now = group_digits(s.last_minute);
            format!("{now}x in the last minute, before {before} per minute  ")
        });
        let file = self
            .file
            .as_ref()
            .map_or(String::new(), |f| format!("{f} "));
        let mut out = format!("{file}line {line}  {surge}{mark}{title}\n");
        write_location(&mut out, self.location.as_deref());
        if let Some(example) = example {
            out.push_str(&format!("      e.g. {example}\n"));
        }
        out
    }
}

/// Finds new kinds of errors in a log that is being written, and known ones that surge.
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
    /// What the lines that were there before are, as long as some of them are waiting.
    old: Option<Drain>,
    /// All entries so far, until the header is certain.
    kept: Option<Kept>,
    /// How often the clusters of `drain` were added lately, by their position.
    rates: HashMap<usize, Rate>,
    /// When the first line was added.
    start: Option<Instant>,
    /// Minutes with lines in what the log had before, or 0 if that is not known.
    old_minutes: u64,
    /// Minutes with lines since then, and the latest of them, counted from `start`.
    minutes: u64,
    last_minute: Option<u64>,
    /// Until `BACKLOG` after this, what is added may have been written long before.
    backlog: Backlog,
    /// How many kinds were reported as new.
    kinds: usize,
    /// Those that the clusters of `drain` are, by their position.
    kind_of: HashMap<usize, usize>,
    /// For each of them, the entries after the first one that nobody asked for yet, and the line of
    /// the latest.
    repeats: HashMap<usize, (u64, usize)>,
    /// Lines that were added after what the log had before.
    added_lines: u64,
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
    added: Added,
    /// A surge was reported for its kind until then.
    surge: Option<Instant>,
    /// It was reported as the first entry of this kind.
    kind: Option<usize>,
}

/// When an entry was added to the log.
#[derive(Clone, Copy)]
enum Added {
    /// Before, in one of `Watcher::old_minutes`.
    Before,
    /// Before, but nobody knows when.
    Unknown,
    At {
        at: Instant,
        /// The [`PART`] since the start.
        part: u64,
        /// `Watcher::minutes` at that time.
        minute: u64,
    },
}

#[derive(Clone, Copy)]
enum Backlog {
    /// From the first line on.
    AtStart,
    Since(Instant),
    None,
}

/// How often a kind of entry was added lately.
#[derive(Default)]
struct Rate {
    /// Entries in the last few parts of a minute. A part is at its number modulo `PARTS`.
    counts: [u64; PARTS],
    last_part: u64,
    /// Entries that were added at an unknown time.
    ignored: u64,
    /// `Watcher::minutes` when it first appeared, unless that was before.
    first_minute: u64,
    /// When it was last more frequent than normal, if that was reported.
    surge: Option<Instant>,
}

impl Rate {
    fn add(&mut self, part: u64) {
        self.forget(part);
        // After the header is found, entries are added again, and not in order of time.
        if self.last_part < part + PARTS as u64 {
            self.counts[part as usize % PARTS] += 1;
        }
    }

    /// Leave out what is older than a minute in this part.
    fn forget(&mut self, part: u64) {
        let gone = part.saturating_sub(self.last_part).min(PARTS as u64);
        for i in 0..gone {
            self.counts[(part - i) as usize % PARTS] = 0;
        }
        self.last_part = self.last_part.max(part);
    }

    fn last_minute(&self) -> u64 {
        self.counts.iter().sum()
    }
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
            old: None,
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
            rates: HashMap::new(),
            start: None,
            old_minutes: 0,
            minutes: 0,
            last_minute: None,
            backlog: Backlog::AtStart,
            kinds: 0,
            kind_of: HashMap::new(),
            repeats: HashMap::new(),
            added_lines: 0,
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

        self.backlog = Backlog::None;
        let mut start = 0;
        if len > SMALL_LOG {
            let (encoding, bom) = Encoding::detect(&head);
            start = last_lines(&mut file, len, encoding, bom as u64)?;
            if start > 0 {
                let mut blocks = Blocks::start_of(&mut file, start, self.config.chunk_lines);
                let learned = learn(&mut blocks, &self.config)?;
                self.old_minutes = learned.minutes as u64;
                (self.drain, self.line) = (learned.drain, learned.lines);
                self.kept = None;
                self.input.encoding = Some(encoding);
            }
        }
        file.seek(SeekFrom::Start(start))?;
        let mut rest = Vec::new();
        file.take(len - start).read_to_end(&mut rest)?;
        if !rest.is_empty() {
            // The lines are also added below, but the times are only read here.
            let text = match self.input.encoding {
                Some(encoding) => encoding.decode(rest.clone()),
                None => decode(rest.clone()),
            };
            let mut blocks = Blocks::new(Cursor::new(text), self.config.chunk_lines);
            let learned = learn(&mut blocks, &self.config)?;
            self.old_minutes += learned.minutes as u64;
            self.old = Some(learned.drain);
        }
        if self.old_minutes == 0 {
            for (i, c) in self.drain.clusters().iter().enumerate() {
                self.rates.entry(i).or_default().ignored = c.count;
            }
        }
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
        self.backlog = Backlog::Since(now);
    }

    /// Lines so far in the current file.
    pub fn lines(&self) -> usize {
        self.line
    }

    /// Lines that were added after what the log had before, in all of its files.
    pub fn added_lines(&self) -> u64 {
        self.added_lines
    }

    /// When the oldest of the added lines came that [`Watcher::new_patterns`] has not read yet.
    pub fn unread_since(&self) -> Option<Instant> {
        let waiting = self.waiting.iter().find(|line| !line.known);
        let unfinished = (self.input.changed).filter(|_| !self.is_old && self.input.has_rest());
        waiting
            .map(|line| line.at)
            .into_iter()
            .chain(unfinished)
            .min()
    }

    /// Entries since the last call that are of a kind that was reported before, or their first one
    /// was reported since then.
    pub fn repeats(&mut self) -> Vec<Repeat> {
        let mut repeats: Vec<Repeat> = (self.repeats.drain())
            .map(|(kind, (count, line))| Repeat {
                kind,
                count,
                file: None,
                line,
            })
            .collect();
        repeats.sort_by_key(|r| r.kind);
        repeats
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
        self.read_all(now)
    }

    fn read_all(&mut self, now: Instant) -> Vec<NewPattern> {
        self.end_line(now);
        self.read(self.waiting.len())
    }

    /// Read the last line although it has no end.
    fn end_line(&mut self, now: Instant) {
        let line = self.input.take_unfinished();
        self.wait(line, now, self.is_old);
    }

    fn wait(&mut self, lines: Vec<String>, at: Instant, known: bool) {
        if !known {
            self.added_lines += lines.len() as u64;
        }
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
        if !self.waiting.front().is_some_and(|line| line.known) {
            self.old = None;
        }
        let mut new: Vec<Entry> = Vec::new();
        for (mut entry, line_at) in entries(lines) {
            entry.added = self.when(line_at);
            new.push(entry);
        }
        let mut found = Vec::new();
        let Some(mut kept) = self.kept.take() else {
            let added = self.add_all(&mut new, &mut found);
            self.count_repeats(&new, &added, 0);
            self.find_surges(&mut new, &added, &mut found);
            return found;
        };

        let start = kept.entries.len();
        for entry in new {
            kept.bytes += entry.lines.iter().map(String::len).sum::<usize>();
            kept.entries.push(entry);
        }
        let is_last_look = kept.entries.len() >= LAST_LOOK || kept.bytes >= MAX_KEPT_BYTES;
        let added = if kept.entries.len() < kept.next_look && !is_last_look {
            let added = self.add_all(&mut kept.entries[start..], &mut found);
            self.count_repeats(&kept.entries[start..], &added, 0);
            added
        } else {
            kept.next_look = kept.entries.len() * 2;
            let lines = kept.entries.iter().flat_map(|e| &e.lines);
            let text: String = lines.flat_map(|line| [line, "\n"]).collect();
            let header = Header::detect(&Sample::of(&text), self.config.prefix_depth);
            self.drain = Drain::with_header(self.config.clone(), Arc::new(header));
            self.rates.clear();
            self.kind_of.clear();
            let first_kind = self.kinds;
            let mut added = vec![None; kept.entries.len()];
            for known in [true, false] {
                for (i, entry) in kept.entries.iter_mut().enumerate() {
                    if entry.known == known && added[i].is_none() {
                        added[i] = self.add_entry(entry, &mut found);
                    }
                }
            }
            found.sort_by_key(|p| p.line);
            // Of a kind that was missed until now, all entries count.
            self.count_repeats(&kept.entries[..start], &added[..start], first_kind);
            let added = added.split_off(start);
            self.count_repeats(&kept.entries[start..], &added, 0);
            added
        };
        self.find_surges(&mut kept.entries[start..], &added, &mut found);
        if !is_last_look {
            self.kept = Some(kept);
        }
        found
    }

    /// When the entry with this first line was added.
    fn when(&mut self, line: Option<Instant>) -> Added {
        let Some(at) = line else {
            return if self.old_minutes > 0 {
                Added::Before
            } else {
                Added::Unknown
            };
        };
        let since = at - *self.start.get_or_insert(at);
        if let Backlog::AtStart = self.backlog {
            self.backlog = Backlog::Since(at);
        }
        if matches!(self.backlog, Backlog::Since(from) if at - from < BACKLOG) {
            return Added::Unknown;
        }
        let minute = since.as_secs() / 60;
        if self.last_minute != Some(minute) {
            self.last_minute = Some(minute);
            self.minutes += 1;
        }
        Added::At {
            at,
            part: since.as_secs() / PART.as_secs(),
            minute: self.minutes,
        }
    }

    /// Returns the position of the cluster of each entry.
    fn add_all(&mut self, new: &mut [Entry], found: &mut Vec<NewPattern>) -> Vec<Option<usize>> {
        new.iter_mut().map(|e| self.add_entry(e, found)).collect()
    }

    /// Add an entry, and report it if there was none like it.
    fn add_entry(&mut self, entry: &mut Entry, found: &mut Vec<NewPattern>) -> Option<usize> {
        let lines: Vec<&str> = entry.lines.iter().map(String::as_str).collect();
        let i = self.drain.add_entry(&lines, entry.number)?;
        let cluster = &self.drain.clusters()[i];
        let is_new = cluster.count == 1;
        let rate = self.rates.entry(i).or_default();
        match entry.added {
            Added::Before => {}
            Added::Unknown => rate.ignored += 1,
            Added::At { part, minute, .. } => {
                rate.add(part);
                if is_new {
                    rate.first_minute = minute;
                }
            }
        }
        rate.surge = rate.surge.max(entry.surge);
        if is_new && !entry.known && self.is_wanted(cluster) {
            entry.known = true;
            entry.kind = Some(self.kinds);
            found.push(NewPattern {
                kind: self.kinds,
                ..NewPattern::new(cluster, entry)
            });
            self.kinds += 1;
        }
        if let Some(kind) = entry.kind {
            self.kind_of.entry(i).or_insert(kind);
        }
        Some(i)
    }

    /// Count the entries of kinds from `first_kind` on, except the first one of each. `added` has
    /// the positions of their clusters.
    fn count_repeats(&mut self, entries: &[Entry], added: &[Option<usize>], first_kind: usize) {
        for (entry, i) in entries.iter().zip(added) {
            let kind = i.and_then(|i| self.kind_of.get(&i));
            if let Some(&kind) = kind.filter(|kind| **kind >= first_kind) {
                if entry.kind.is_none() {
                    let (count, line) = self.repeats.entry(kind).or_default();
                    *count += 1;
                    *line = entry.number;
                }
            }
        }
    }

    /// Does this log already have such an entry? It is from the log of `drain`.
    fn knows(&self, lines: &[&str], drain: &Drain) -> bool {
        let mut drains = [Some(&self.drain), self.old.as_ref()].into_iter().flatten();
        drains.any(|d| d.find_like(lines, drain).is_some())
    }

    /// The kind of such an entry, if it was reported as new in this log.
    fn kind_like(&self, lines: &[&str], drain: &Drain) -> Option<usize> {
        let i = self.drain.find_like(lines, drain)?;
        self.kind_of.get(&i).copied()
    }

    fn is_wanted(&self, c: &Cluster) -> bool {
        self.all || c.flagged || c.warning || looks_like_trouble(&c.template_string())
    }

    /// Report the kinds of these entries that are much more frequent than before. `added` has the
    /// positions of their clusters.
    fn find_surges(
        &mut self,
        entries: &mut [Entry],
        added: &[Option<usize>],
        found: &mut Vec<NewPattern>,
    ) {
        let mut seen = HashSet::new();
        let mut surges = Vec::new();
        for (entry, i) in entries.iter_mut().zip(added).rev() {
            let (Some(i), Added::At { at, part, minute }) = (*i, entry.added) else {
                continue;
            };
            if !seen.insert(i) {
                continue;
            }
            let cluster = &self.drain.clusters()[i];
            let Some(rate) = self.rates.get_mut(&i) else {
                continue;
            };
            rate.forget(part);
            let last_minute = rate.last_minute();
            if last_minute < MIN_SURGE {
                continue;
            }
            // If it appeared later than the first line, only the time since then says what is
            // normal. The minute that has just begun is not part of it.
            let minutes = match rate.first_minute {
                0 => self.old_minutes + minute - 1,
                first => minute - first,
            };
            let before = cluster.count.saturating_sub(last_minute + rate.ignored);
            let per_minute_before = before as f64 / minutes.max(1) as f64;
            if minutes < MIN_MINUTES || (last_minute as f64) < MIN_RATIO * per_minute_before {
                continue;
            }
            let is_reported = rate.surge.is_some_and(|last| at - last < CALM);
            rate.surge = Some(at);
            entry.surge = Some(at);
            let surge = Surge {
                last_minute,
                per_minute_before,
            };
            if !is_reported && self.is_wanted(cluster) {
                surges.push(NewPattern::surge(cluster, entry, surge));
            }
        }
        surges.reverse();
        found.extend(surges);
    }
}

/// Several logs that are watched together. A kind of error is only new if none of them has it.
///
/// Every log has its own header, line numbers and rates, so they can be in different formats.
pub struct WatchGroup {
    config: Config,
    all: bool,
    logs: Vec<(Option<String>, Watcher)>,
    /// How many kinds were reported as new.
    kinds: usize,
    /// Which of them the kinds of each log are, by the position of the log and its own number.
    kind_of: HashMap<(usize, usize), usize>,
    /// Entries of a kind that was reported for another log.
    elsewhere: Vec<Repeat>,
}

impl WatchGroup {
    /// See [`Watcher::new`].
    pub fn new(config: Config, all: bool) -> Self {
        WatchGroup {
            config,
            all,
            logs: Vec::new(),
            kinds: 0,
            kind_of: HashMap::new(),
            elsewhere: Vec::new(),
        }
    }

    /// Add a log and return its position, for [`WatchGroup::log`]. The name is for
    /// [`NewPattern::file`].
    pub fn add_log(&mut self, name: Option<String>) -> usize {
        let watcher = Watcher::new(self.config.clone(), self.all);
        self.logs.push((name, watcher));
        self.logs.len() - 1
    }

    pub fn log(&mut self, position: usize) -> &mut Watcher {
        &mut self.logs[position].1
    }

    /// Like [`Watcher::new_patterns`], for all logs.
    pub fn new_patterns(&mut self, now: Instant) -> Vec<NewPattern> {
        self.each(|watcher| watcher.new_patterns(now))
    }

    /// Like [`Watcher::repeats`], for all logs. One kind can be in here more than once.
    pub fn repeats(&mut self) -> Vec<Repeat> {
        let mut repeats = mem::take(&mut self.elsewhere);
        for (i, (name, watcher)) in self.logs.iter_mut().enumerate() {
            for mut repeat in watcher.repeats() {
                // Without a kind, another log had it from the start.
                if let Some(&kind) = self.kind_of.get(&(i, repeat.kind)) {
                    repeat.kind = kind;
                    repeat.file.clone_from(name);
                    repeats.push(repeat);
                }
            }
        }
        repeats
    }

    /// Like [`Watcher::added_lines`], for all logs.
    pub fn added_lines(&self) -> u64 {
        self.logs.iter().map(|(_, w)| w.added_lines()).sum()
    }

    /// Like [`Watcher::unread_since`], for all logs.
    pub fn unread_since(&self) -> Option<Instant> {
        self.logs.iter().filter_map(|(_, w)| w.unread_since()).min()
    }

    /// Like [`Watcher::finish`], for all logs.
    pub fn finish(mut self, now: Instant) -> Vec<NewPattern> {
        self.each(|watcher| watcher.read_all(now))
    }

    fn each(&mut self, read: impl Fn(&mut Watcher) -> Vec<NewPattern>) -> Vec<NewPattern> {
        let mut found = Vec::new();
        for i in 0..self.logs.len() {
            for mut pattern in read(&mut self.logs[i].1) {
                pattern.file.clone_from(&self.logs[i].0);
                if pattern.surge.is_none() && !self.is_new(i, &mut pattern) {
                    continue;
                }
                found.push(pattern);
            }
        }
        found
    }

    /// Is what is new in the `i`th log new in all of them? Sets its kind.
    fn is_new(&mut self, i: usize, pattern: &mut NewPattern) -> bool {
        let lines: Vec<&str> = pattern.lines.iter().map(String::as_str).collect();
        let drain = &self.logs[i].1.drain;
        let known: Vec<(usize, &Watcher)> = (self.logs.iter().enumerate())
            .filter(|(j, (_, other))| *j != i && other.knows(&lines, drain))
            .map(|(j, (_, other))| (j, other))
            .collect();
        let own = (i, pattern.kind);
        if known.is_empty() {
            pattern.kind = self.kinds;
            self.kind_of.insert(own, self.kinds);
            self.kinds += 1;
            return true;
        }
        let kind = known.iter().find_map(|(j, other)| {
            let kind = other.kind_like(&lines, drain)?;
            self.kind_of.get(&(*j, kind)).copied()
        });
        if let Some(kind) = kind {
            self.kind_of.insert(own, kind);
            self.elsewhere.push(Repeat {
                kind,
                count: 1,
                file: pattern.file.clone(),
                line: pattern.line,
            });
        }
        false
    }
}

/// Put the lines of each stack trace together.
///
/// Also returns when each of them came, unless it was there before.
fn entries(mut lines: Vec<Line>) -> Vec<(Entry, Option<Instant>)> {
    let texts: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
    let mut entry_of: Vec<usize> = (0..lines.len()).collect();
    for trace in trace::find(&texts) {
        for &i in &trace.lines {
            entry_of[i] = trace.lines[0];
        }
    }
    let mut entries: Vec<(Entry, Option<Instant>)> = Vec::new();
    let mut position = vec![0; lines.len()];
    for (i, line) in lines.iter_mut().enumerate() {
        let text = mem::take(&mut line.text);
        if entry_of[i] < i {
            // Lines of other containers may be between those of a trace.
            entries[position[entry_of[i]]].0.lines.push(text);
            continue;
        }
        position[i] = entries.len();
        let entry = Entry {
            lines: vec![text],
            number: line.number,
            known: line.known,
            added: Added::Unknown,
            surge: None,
            kind: None,
        };
        entries.push((entry, (!line.known).then_some(line.at)));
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

    fn has_rest(&self) -> bool {
        !self.bytes.is_empty()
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

    /// Adds a healthy line and `errors` known ones in each of some minutes. Returns the surges.
    fn minutes(test: &mut Test, n: usize, errors: usize) -> Vec<Surge> {
        let mut found = Vec::new();
        for _ in 0..n * 6 {
            test.add("INFO GET /users/3 200\nINFO job done\n");
            test.now += Duration::from_secs(10);
            found.extend(test.watcher.new_patterns(test.now));
            test.add("ERROR db timeout after 30 ms\n".repeat(errors));
        }
        found.into_iter().filter_map(|p| p.surge).collect()
    }

    /// `n` minutes of a log with an error in each.
    fn history(n: usize) -> String {
        let line = |i: usize| {
            let time = format!("2026-12-04 {:02}:{:02}", 8 + i / 60, i % 60);
            format!("{time}:01 INFO job done\n{time}:07 ERROR db timeout after 9 ms\n")
        };
        (0..n).map(line).collect()
    }

    #[test]
    fn a_known_error_that_surges_is_reported_once() {
        // Large enough to be read in parallel, and small.
        for n in [100, 900] {
            let padding = "2026-12-04 08:00:00 INFO all is well here\n".repeat(if n > 100 {
                40_000
            } else {
                0
            });
            let mut test = Test::after(padding + &history(n));
            let error = "2026-12-04 23:30:00 ERROR db timeout after 8 ms\n";
            test.add(error.repeat(9));
            test.now += SETTLE;
            assert!(test.watcher.new_patterns(test.now).is_empty());
            test.add(error.repeat(20));
            test.now += SETTLE;
            let new = test.watcher.new_patterns(test.now);
            assert_eq!(new.len(), 1, "{new:?}");
            assert_eq!(new[0].surge.unwrap().last_minute, 29);
            assert!(
                (0.9..1.1).contains(&new[0].surge.unwrap().per_minute_before),
                "{new:?}"
            );
            let text = new[0].render();
            assert!(
                text.contains(
                    "  29x in the last minute, before 1.0 per minute  !! 2026-12-04 23:30:00 ERROR"
                ),
                "{text}"
            );
            assert!(test.new_after(error.repeat(50)).is_empty());
        }
    }

    #[test]
    fn without_times_only_what_was_watched_counts() {
        for mut test in [
            Test::new(false),
            Test::after("ERROR db timeout after 9 ms\n".repeat(5_000)),
        ] {
            assert_eq!(minutes(&mut test, 10, 1), []);
            let found = minutes(&mut test, 1, 20);
            assert_eq!(found.len(), 1, "{found:?}");
            assert!(
                (4.0..=7.0).contains(&found[0].per_minute_before),
                "{found:?}"
            );
        }
    }

    #[test]
    fn a_steady_error_does_not_surge() {
        let mut test = Test::new(false);
        assert_eq!(minutes(&mut test, 60, 5), []);
        // Also not if it began later.
        let mut test = Test::new(false);
        assert_eq!(minutes(&mut test, 20, 0), []);
        assert_eq!(minutes(&mut test, 40, 5), []);
        // Or if nothing at all was written for some time.
        test.now += Duration::from_secs(8 * 3600);
        assert_eq!(minutes(&mut test, 20, 5), []);
    }

    /// The first lines are grouped again several times in between.
    #[test]
    fn a_surge_is_reported_again_only_after_a_calm_time() {
        let mut test = Test::new(false);
        assert_eq!(minutes(&mut test, 30, 1), []);
        assert_eq!(minutes(&mut test, 3, 200).len(), 1);
        assert_eq!(minutes(&mut test, 5, 1), []);
        assert_eq!(minutes(&mut test, 1, 200), []);
        assert_eq!(minutes(&mut test, 60, 1), []);
        assert_eq!(minutes(&mut test, 1, 2_000).len(), 1);
    }

    #[test]
    fn old_lines_at_the_start_of_a_pipe_are_no_surge() {
        let mut test = Test::new(false);
        assert_eq!(
            test.new_after("ERROR db timeout after 9 ms\n".repeat(3_000))
                .len(),
            1
        );
        assert_eq!(minutes(&mut test, 10, 1), []);
        assert_eq!(minutes(&mut test, 1, 20).len(), 1);
    }

    /// A group of logs that already have these lines.
    fn group(logs: &[&str], now: Instant) -> WatchGroup {
        let mut group = WatchGroup::new(Config::default(), false);
        for (i, log) in logs.iter().enumerate() {
            let i = group.add_log(Some(format!("{i}.log")));
            group
                .log(i)
                .learn(Cursor::new(log.to_string()), now)
                .unwrap();
        }
        group
    }

    fn syslog(host: &str, lines: usize) -> String {
        let text = [
            "started",
            "job 7 done",
            "GET /users/3 200 ok",
            "error: lost the db host",
        ];
        let line = |i: usize| {
            format!(
                "Dec 10 06:55:{:02} {host} app[{i}]: {}\n",
                i % 60,
                text[i % 4]
            )
        };
        (0..lines).map(line).collect()
    }

    #[test]
    fn an_error_is_only_new_if_no_log_has_it() {
        let now = Instant::now();
        let json = "{\"level\":\"error\",\"msg\":\"no route to cache\"}\n".repeat(3);
        // Different hosts, another format, and a log that is still empty.
        let mut group = group(&[&syslog("web-a", 200), &syslog("db", 200), &json, ""], now);
        let add = |group: &mut WatchGroup, i: usize, text: &str| {
            group.log(i).add(text.as_bytes(), now);
        };
        add(
            &mut group,
            0,
            "Dec 10 07:00:01 web-a app[9]: error: disk is full now\n",
        );
        add(
            &mut group,
            1,
            "Dec 10 07:00:01 db app[9]: error: disk is full now\n",
        );
        add(
            &mut group,
            1,
            "Dec 10 07:00:01 db app[9]: error: lost the db host\n",
        );
        add(
            &mut group,
            3,
            "Dec 10 07:00:01 web-a app[9]: error: lost the db host\n",
        );
        add(
            &mut group,
            3,
            "Dec 10 07:00:01 web-a app[9]: error: cache is gone now\n",
        );
        let new = group.new_patterns(now + SETTLE);
        let new: Vec<String> = new.iter().map(NewPattern::render).collect();
        assert_eq!(new.len(), 2, "{new:?}");
        assert_eq!(
            new[0],
            "0.log line 201  !! Dec 10 07:00:01 web-a app[9]: error: disk is full now\n"
        );
        assert!(new[1].starts_with("3.log line 2  "), "{new:?}");
    }

    /// The level is part of the header there, but still tells errors apart.
    #[test]
    fn another_level_in_another_log_is_new() {
        let log = |host: &str, level: &str| -> String {
            let text = ["cache is slow", "started", "GET /users/3 200 ok"];
            let line = |i: usize| {
                let level = if i.is_multiple_of(3) { level } else { "INFO" };
                format!(
                    "2026-12-04 08:00:{:02} {level} [{host}] {}\n",
                    i % 60,
                    text[i % 3]
                )
            };
            (0..300).map(line).collect()
        };
        let now = Instant::now();
        let mut group = group(&[&log("a", "WARN"), &log("b", "INFO")], now);
        group
            .log(1)
            .add(b"2026-12-04 08:10:00 WARN [b] cache is slow\n", now);
        assert!(group.new_patterns(now + SETTLE).is_empty());
        group.log(1).add(
            b"2026-12-04 08:10:00 ERROR [b] cache is slow\n",
            now + SETTLE,
        );
        assert_eq!(group.new_patterns(now + SETTLE * 2).len(), 1);
    }

    /// Many lines are read at once, before the old ones of the other log have waited long enough.
    #[test]
    fn old_lines_count_before_they_are_read() {
        let now = Instant::now();
        let mut group = group(&["", "ERROR disk full\n"], now);
        let lines = "ERROR disk full\n".repeat(MAX_WAITING + 1);
        group.log(0).add(lines.as_bytes(), now);
        assert!(group.new_patterns(now).is_empty());
        group.log(0).add(b"ERROR lost\n", now);
        assert_eq!(group.new_patterns(now + SETTLE).len(), 1);
    }

    #[test]
    fn a_crash_in_two_logs_is_new_once() {
        let now = Instant::now();
        let mut group = group(&["", ""], now);
        group.log(0).add(CRASH.as_bytes(), now);
        group.log(1).add(CRASH.as_bytes(), now);
        assert_eq!(group.finish(now).len(), 1);
    }

    /// Log rotation can copy a whole log to a new file.
    #[test]
    fn old_lines_in_a_new_file_are_no_surge() {
        let mut test = Test::after(history(100));
        test.watcher.next_file(test.now);
        assert!(test.new_after(history(100).repeat(3)).is_empty());
    }

    #[test]
    fn entries_of_a_reported_kind_are_counted() {
        let mut test = Test::after("ERROR old 1\n");
        test.add("ERROR old 2\nERROR disk full\nERROR disk full\n");
        let new = test.watcher.new_patterns(test.now + SETTLE);
        assert_eq!(new.len(), 1);
        let count = |test: &mut Test| -> Vec<(usize, u64, usize)> {
            let repeats = test.watcher.repeats();
            repeats.iter().map(|r| (r.kind, r.count, r.line)).collect()
        };
        assert_eq!(count(&mut test), [(new[0].kind, 1, 4)]);
        assert_eq!(count(&mut test), []);

        // Everything is grouped again when there are more lines, but only new ones count.
        test.now += SETTLE;
        let more: String = (0..60).map(|i| format!("INFO job {i} done\n")).collect();
        assert!(test.new_after(more + "ERROR disk full\n").is_empty());
        assert_eq!(count(&mut test), [(new[0].kind, 1, 65)]);
    }

    #[test]
    fn a_reported_error_is_counted_in_all_logs() {
        let now = Instant::now();
        let mut group = group(&["", "", "ERROR lost\n"], now);
        group.log(0).add(b"ERROR disk full\n", now);
        let new = group.new_patterns(now + SETTLE);
        assert_eq!(new.len(), 1);
        assert!(group.repeats().is_empty());

        let now = now + SETTLE;
        group.log(1).add(b"ERROR disk full\nERROR disk full\n", now);
        // That one is old, so it is not a repeat.
        group.log(1).add(b"ERROR lost\nERROR lost\n", now);
        assert!(group.new_patterns(now + SETTLE).is_empty());
        let repeats = group.repeats();
        assert!(repeats.iter().all(|r| r.kind == new[0].kind));
        assert_eq!(repeats.iter().map(|r| r.count).sum::<u64>(), 2);
        assert_eq!(repeats[0].file.as_deref(), Some("1.log"));
    }

    #[test]
    fn lines_are_unread_until_they_are_settled() {
        let mut test = Test::after("INFO started");
        assert_eq!(test.watcher.unread_since(), None);
        let start = test.now;
        test.add("\nERROR lost\n");
        assert_eq!(test.watcher.unread_since(), Some(start));
        assert_eq!(test.wait(1_000).len(), 1);
        assert_eq!(test.watcher.unread_since(), None);
        test.add("ERROR half a li");
        assert_eq!(test.watcher.unread_since(), Some(test.now));
    }
}
