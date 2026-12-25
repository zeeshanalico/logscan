//! Log template mining with the Drain algorithm.
//!
//! Drain (He et al., ICWS 2017) groups log lines into templates in one pass:
//!
//! 1. Lines are bucketed by **token count** and their **first `prefix_depth` tokens**.
//!    Lines of different shapes never compete, so each bucket stays small.
//! 2. Inside a bucket, the line joins the most similar template if
//!    `matching tokens / length >= similarity`.
//! 3. When a line joins a template, positions that differ become `<*>`.
//!
//! Two kinds of lines are kept apart although Drain would put them together. Lines with an
//! error-like word, or with `warn`, never share a template with lines without one. And one
//! different word can change the meaning (`link up`, `link down`), so a bucket starts out with a
//! template for each. When it has more than a few, or for longer messages, that is only done for
//! plain words, and not where a name is expected, as in `session opened for user bob`. If there are
//! still more than a few, it turns into a normal bucket.
//!
//! A bucket keeps a limited number of templates. In a log whose lines are all unlike, every line
//! would otherwise be compared with all lines before it. Lines that are like none of the
//! templates of a full bucket share one more, which is mostly `<*>`.
//!
//! Drain assumes that the header (timestamp, host, process, ...) was cut off beforehand.
//! Here [`parse`] and [`parse_parallel`] find the header that most lines share, and steps 1
//! and 2 look only at the tokens after it. Templates still contain it.
//!
//! A stack trace counts as one line. Traces with different types of errors, or caused by different
//! lines of code, never share a template.
//!
//! ## Parallelism
//!
//! Drain is sequential: each line depends on the templates built so far. To use all
//! cores, [`parse_parallel`] splits the input into chunks, runs an independent Drain
//! on each chunk with rayon, then feeds every chunk's templates (with their counts)
//! into one final Drain. Masking and matching, the expensive parts, run in parallel;
//! the merge step only sees a few templates per chunk.
//!
//! ## Memory
//!
//! [`parse_reader`] does the same without loading a large log. It goes through it twice, first to find
//! the header, and keeps only a few chunks in memory at a time.
//!
//! ## Several files
//!
//! Every file is split into its own chunks. Chunks of files with the same kind of header are
//! merged in one final Drain, and the others in one each. Templates that turn out the same are
//! then added up, which mostly happens for JSON logs.

use std::borrow::Cow;
use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Cursor, Read, Seek};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

use crate::blocks::{Block, Blocks};
use crate::filter::Filter;
use crate::fnv::Fnv;
use crate::header::{Formats, Header};
use crate::json::read_json;
use crate::mask::{mask_token, strip_colours, tokenize, tokenize_plain};
use crate::sample::Sample;
use crate::stamp::MINUTE;
use crate::summary::Severity;
use crate::timeline::{read_samples, LogError, Moment, Slots, Tally, Timeline};
use crate::trace::{self, Trace};

/// Placeholder for template positions that vary between lines.
pub const WILDCARD: &str = "<*>";

/// In messages of at most this many tokens, one word is a large part of what they say.
const SHORT_MESSAGE: usize = 4;
/// Messages with this many variants or fewer keep them all: `link up` and `link down`.
/// More variants than that are more likely to be values, such as user names.
const MAX_VARIANTS: usize = 8;
/// The word after one of these is more likely a name than part of what a message says.
const BEFORE_NAMES: &[&str] = &[
    "account", "as", "at", "by", "file", "for", "from", "group", "host", "in", "name", "named",
    "of", "on", "user", "via", "with",
];

/// Whatever the similarity, lines that share a template must have this share of their words in
/// common, not counting values. A lower similarity lowers it.
const MIN_WORDS: f64 = 0.5;

/// Try a message behind at most this many headers of another log.
const MAX_HEADERS: usize = 50;

/// A bucket keeps at most this many templates. Lines that are like none of them share one more.
const MAX_CLUSTERS: usize = 256;

#[derive(Debug, Clone)]
pub struct Config {
    /// Minimum fraction of matching tokens for a line to join a template (0.0–1.0).
    pub similarity: f64,
    /// How many leading tokens are used to bucket lines, after the header they share.
    pub prefix_depth: usize,
    /// How many raw example lines to keep per template.
    pub max_examples: usize,
    /// Lines per chunk in [`parse_parallel`] and [`parse_reader`]. A chunk of very long lines
    /// ends earlier, to save memory.
    pub chunk_lines: usize,
    /// Keep as examples only what comes after this place in the logs: a line number, or
    /// `file:line` if there are several files, as [`Shown::next`](crate::Shown::next) gives it.
    /// That is how to see the lines of a pattern that come after its first ones.
    pub examples_after: Option<String>,
    /// Which lines are read. All of them, if nothing is set.
    pub filter: Filter,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            similarity: 0.5,
            prefix_depth: 2,
            max_examples: 3,
            chunk_lines: 50_000,
            examples_after: None,
            filter: Filter::default(),
        }
    }
}

/// One group of similar lines.
#[derive(Debug, Clone)]
pub struct Cluster {
    pub template: Vec<String>,
    pub count: u64,
    /// Lines that matched. More than `count` for stack traces: each is counted once, but has
    /// many lines.
    pub lines: u64,
    /// 1-based line number where this pattern first appeared, in its file.
    pub first_line: usize,
    /// The first few raw lines that matched, or whole stack traces.
    pub examples: Vec<String>,
    /// The lines contain an error-like word (error, panic, timeout, ...). Lines that do never
    /// share a pattern with lines that don't.
    pub flagged: bool,
    /// The same for `warn`.
    pub(crate) warning: bool,
    /// What its bucket kept apart.
    pub(crate) apart: Apart,
    /// These lines are like no template of their bucket, which was full: see [`MAX_CLUSTERS`].
    pub(crate) rest: bool,
    /// When the lines were written, if that was asked for.
    pub(crate) tally: Option<Tally>,
    /// Set for stack traces.
    pub(crate) trace: Option<TraceKind>,
    pub(crate) places: Places,
}

/// The files that the lines of a cluster are from, as positions in [`Logs::files`]. It is empty
/// while a file is being parsed.
///
/// [`Logs::files`]: crate::files::Logs::files
#[derive(Debug, Clone, Default)]
pub(crate) struct Places {
    pub counts: BTreeMap<usize, FileTally>,
    /// The file that `Cluster::first_line` is in.
    pub first: usize,
    /// The file of each of `Cluster::examples`.
    pub examples: Vec<usize>,
    /// The line of each of `Cluster::examples` in its file, also while the file is being parsed.
    pub lines: Vec<usize>,
}

/// `Cluster::count` and `Cluster::lines` of one file.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct FileTally {
    pub count: u64,
    pub lines: u64,
}

/// What stack traces must have in common to share a pattern.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct TraceKind {
    /// The types of the error and its cause.
    pub types: String,
    /// The line of code that caused the error.
    pub location: Option<String>,
}

impl Cluster {
    /// Say that everything in this cluster is from this file.
    fn set_file(&mut self, file: usize) {
        let tally = FileTally {
            count: self.count,
            lines: self.lines,
        };
        self.places = Places {
            counts: BTreeMap::from([(file, tally)]),
            first: file,
            examples: vec![file; self.examples.len()],
            lines: std::mem::take(&mut self.places.lines),
        };
    }

    /// Add the times and files of lines that were added to this cluster, and where they start.
    /// Their examples must be added already.
    fn add_origin(&mut self, first_line: usize, tally: Option<Tally>, places: Places) {
        let time = |t: &Option<Tally>| t.as_ref().map(|t| t.first.instant());
        let by_time = match (time(&self.tally), time(&tally)) {
            (Some(mine), Some(theirs)) if self.places.first != places.first => theirs.cmp(&mine),
            _ => Ordering::Equal,
        };
        let is_earlier = by_time
            .then(places.first.cmp(&self.places.first))
            .then(first_line.cmp(&self.first_line))
            .is_lt();
        if is_earlier {
            self.first_line = first_line;
            self.places.first = places.first;
        }
        for (file, more) in places.counts {
            let mine = self.places.counts.entry(file).or_default();
            mine.count += more.count;
            mine.lines += more.lines;
        }
        let new_examples = (self.examples.len()).saturating_sub(self.places.examples.len());
        let examples = places.examples.into_iter().take(new_examples);
        self.places.examples.extend(examples);
        let new_lines = (self.examples.len()).saturating_sub(self.places.lines.len());
        (self.places.lines).extend(places.lines.into_iter().take(new_lines));
        match (&mut self.tally, tally) {
            (Some(tally), Some(more)) => tally.merge(&more),
            (None, more) => self.tally = more,
            (Some(_), None) => {}
        }
    }

    /// Add up two clusters with the same template.
    /// The same with only the first examples.
    pub(crate) fn with_examples(&self, count: usize) -> Cluster {
        let mut c = self.clone();
        c.examples.truncate(count);
        c.places.examples.truncate(count);
        c.places.lines.truncate(count);
        c
    }

    /// Roughly how much memory the cluster takes, in bytes.
    pub(crate) fn memory(&self) -> usize {
        let texts = self.template.iter().chain(&self.examples);
        size_of::<Cluster>()
            + texts
                .map(|text| text.len() + size_of::<String>())
                .sum::<usize>()
    }

    fn merge(&mut self, other: Cluster, max_examples: usize) {
        self.count += other.count;
        self.lines += other.lines;
        self.examples.extend(other.examples);
        self.add_origin(other.first_line, other.tally, other.places);
        self.keep_first_examples(max_examples);
    }

    /// Keep the examples that come first in the logs. Those of clusters that were added up are
    /// not in that order, and the ones that are shown must be the first, or what is shown after
    /// them would leave lines out.
    fn keep_first_examples(&mut self, max_examples: usize) {
        let Places {
            examples: files,
            lines,
            ..
        } = &mut self.places;
        let count = self.examples.len();
        if lines.len() == count {
            // Without files, all are from the file that is being parsed.
            let place = |i: usize| (files.get(i).copied().unwrap_or_default(), lines[i]);
            if (1..count).any(|i| place(i - 1) > place(i)) {
                let mut order: Vec<usize> = (0..count).collect();
                order.sort_by_key(|&i| place(i));
                let examples = &mut self.examples;
                *examples = (order.iter().map(|&i| std::mem::take(&mut examples[i]))).collect();
                if files.len() == count {
                    *files = order.iter().map(|&i| files[i]).collect();
                }
                *lines = order.iter().map(|&i| lines[i]).collect();
            }
        }
        self.examples.truncate(max_examples);
        files.truncate(max_examples);
        lines.truncate(max_examples);
    }

    pub fn template_string(&self) -> String {
        self.template.join(" ")
    }

    /// The line of code that caused the error, if this is a stack trace: of the frames that
    /// aren't in a library, the one closest to the error.
    pub fn location(&self) -> Option<&str> {
        self.trace.as_ref()?.location.as_deref()
    }

    /// Short id that stays the same across runs for the same template.
    pub fn id(&self) -> String {
        let mut h = Fnv::new();
        for (i, t) in self.template.iter().enumerate() {
            if i > 0 {
                h.write(b" ");
            }
            h.write(t.as_bytes());
        }
        if let Some(trace) = &self.trace {
            match &trace.location {
                Some(location) => {
                    h.write(b" at ");
                    h.write(location.as_bytes());
                }
                // The same text can also be a line of its own.
                None => h.write(b" trace"),
            }
            // Traces with different types of errors are different patterns.
            let is_shown = |name: &str| self.template.iter().any(|t| t.contains(name));
            if !trace.types.split(' ').all(is_shown) {
                h.write(b" of ");
                h.write(trace.types.as_bytes());
            }
        }
        // `job fail7 done` and `job x7 done` are different patterns with the same template,
        // `job <ID> done`. If the template doesn't show the error, only the id tells them apart.
        let shown = Severity::of(&self.template.join(" "));
        for (is_hidden, mark) in [
            (self.flagged && !shown.flagged, b" !!"),
            (self.warning && !shown.warning, b" !w"),
        ] {
            if is_hidden {
                h.write(mark);
            }
        }
        let h = h.finish();
        format!("{:08x}", (h ^ (h >> 32)) as u32)
    }
}

/// Groups lines one at a time. It can't know the header that later lines will share, so it
/// compares whole lines. [`parse`] and [`parse_parallel`] skip the header.
pub struct Drain {
    config: Config,
    header: Arc<Header>,
    /// Bucket key (token count + prefix tokens) -> bucket.
    groups: std::collections::HashMap<u64, Bucket>,
    clusters: Vec<Cluster>,
}

#[derive(Default)]
struct Bucket {
    /// Indices into `clusters`.
    clusters: Vec<usize>,
    apart: Apart,
    /// The cluster of the lines that are like none of `clusters`, once there are
    /// [`MAX_CLUSTERS`] of those. Without it, every line of a log whose lines are all unlike
    /// would be compared with all lines before it.
    rest: Option<usize>,
}

impl Bucket {
    /// The cluster that an entry joins: the most similar one, or the one for the rest if the
    /// bucket is full.
    fn place(
        &self,
        clusters: &[Cluster],
        entry: &Entry,
        skip: usize,
        config: &Config,
    ) -> Option<usize> {
        let fits = |idx: &usize| {
            let c = &clusters[*idx];
            c.template.len() == entry.tokens.len() && c.trace == entry.trace
        };
        let rest = || self.rest.filter(fits);
        if entry.rest {
            return rest(); // found by another `Drain`
        }
        let is_full = self.clusters.len() >= MAX_CLUSTERS;
        best_match(self, clusters, entry, skip, config).or_else(|| rest().filter(|_| is_full))
    }
}

/// Which lines a bucket keeps apart, however similar they are. With too many variants, it goes on
/// to the next of these.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Apart {
    /// Those that differ in more than the kind of a value. Only for short messages.
    #[default]
    Words,
    /// Those with different plain words, except where a name is expected.
    PlainWords,
    /// None.
    Nothing,
}

impl Apart {
    fn next(self) -> Self {
        match self {
            Apart::Words => Apart::PlainWords,
            Apart::PlainWords | Apart::Nothing => Apart::Nothing,
        }
    }

    /// May these two share a template, if they are similar?
    fn allows(self, template: &[String], tokens: &[Cow<str>]) -> bool {
        match self {
            Apart::Words => same_words(template, tokens),
            Apart::PlainWords => same_plain_words(template, tokens),
            Apart::Nothing => true,
        }
    }
}

impl Drain {
    pub fn new(config: Config) -> Self {
        Drain::with_header(config, Arc::default())
    }

    pub(crate) fn with_header(config: Config, header: Arc<Header>) -> Self {
        Drain {
            config,
            header,
            groups: Default::default(),
            clusters: Vec::new(),
        }
    }

    /// Add one raw log line, plain text or JSON. `line_no` is 1-based.
    ///
    /// The lines of a stack trace must be added together, with [`Drain::add_lines`].
    pub fn add_line(&mut self, line: &str, line_no: usize) {
        self.add(Entry::read(line, line_no), &[line]);
    }

    /// Add consecutive raw log lines. A stack trace among them counts as one.
    /// `first_line_no` is 1-based.
    pub fn add_lines(&mut self, lines: &[&str], first_line_no: usize) {
        self.add_lines_from(lines, first_line_no, 0);
    }

    /// Like [`Drain::add_lines`], with only the lines from this number on as examples.
    fn add_lines_from(&mut self, lines: &[&str], first_line_no: usize, from: usize) {
        self.add_entries(lines, first_line_no, |entry, _| {
            Some(entry.first_line >= from)
        });
    }

    /// Like [`Drain::add_lines`], and also count the lines in their slots of time. `moments` is
    /// `None` if the file has no times. Lines that the timeline doesn't keep are not read.
    fn add_timed_lines(
        &mut self,
        lines: &[&str],
        first_line_no: usize,
        moments: Option<&[Moment]>,
        (timeline, slots): (&Timeline, &Slots),
        from: usize,
    ) {
        self.add_entries(lines, first_line_no, |entry, i| {
            let Some(moment) = moments.map(|moments| moments[i]) else {
                // It can't be said when a line without a time was written.
                let read = !timeline.is_limited();
                return read.then_some(slots.examples_from == 0 && entry.first_line >= from);
            };
            if !timeline.keeps(moment) {
                return None;
            }
            let slot = slots.of(moment);
            let mut tally = Tally::new(moment, slots.len());
            tally.add(moment, slot, entry.lines);
            entry.tally = Some(tally);
            Some(slot >= slots.examples_from && entry.first_line >= from)
        });
    }

    /// `prepare` gets every entry and the position of its first line, and returns whether it may
    /// be an example, or `None` if it is not read at all.
    fn add_entries(
        &mut self,
        lines: &[&str],
        first_line_no: usize,
        prepare: impl Fn(&mut Entry, usize) -> Option<bool>,
    ) {
        let filter = self.config.filter.clone();
        let mut traces = trace::find(lines).into_iter().peekable();
        // Lines of other containers may be between those of a trace.
        let mut in_trace = vec![
            false;
            if traces.peek().is_some() {
                lines.len()
            } else {
                0
            }
        ];
        for (i, line) in lines.iter().enumerate() {
            if let Some(trace) = traces.next_if(|t| t.lines[0] == i) {
                let mut entry = Entry::from_trace(&trace, lines, first_line_no + i);
                let raw: Vec<&str> = trace.lines.iter().map(|&i| lines[i]).collect();
                for &i in &trace.lines {
                    in_trace[i] = true;
                }
                if !filter.is_empty() && !filter.keeps(entry.severity, raw.iter().copied()) {
                    continue;
                }
                match prepare(&mut entry, i) {
                    Some(true) => self.add(entry, &[&raw.join("\n")]),
                    Some(false) => self.add(entry, &[]),
                    None => continue,
                };
            } else if !in_trace.get(i).is_some_and(|t| *t) {
                let mut entry = Entry::read(line, first_line_no + i);
                if !filter.is_empty() && !filter.keeps(entry.severity, [*line].into_iter()) {
                    continue;
                }
                let examples = [*line];
                let Some(example) = prepare(&mut entry, i) else {
                    continue;
                };
                self.add(entry, &examples[..usize::from(example)]);
            }
        }
    }

    /// Add the lines of one entry: a log line, or a whole stack trace. Returns the position of its
    /// cluster in [`Drain::clusters`], which is new if it has only this entry.
    pub(crate) fn add_entry(&mut self, lines: &[&str], line_no: usize) -> Option<usize> {
        self.add(Entry::of(lines, line_no)?, &[&lines.join("\n")])
    }

    /// The cluster of this log that these lines of one entry, from the log of `other`, would join.
    pub(crate) fn find_like(&self, lines: &[&str], other: &Drain) -> Option<usize> {
        let mut entry = Entry::of(lines, 1)?;
        if let Some(i) = self.find(&entry) {
            return Some(i);
        }
        // The headers may differ, such as in the name of the host. Try the message behind the
        // headers of this log that have the same level.
        let level = |header: &Header, tokens: &[Cow<str>], skip: usize| -> Vec<String> {
            header.levels(tokens, skip).map(str::to_string).collect()
        };
        let tokens = std::mem::take(&mut entry.tokens);
        let own = Some((&*other.header, other.header.skip(&tokens)));
        let similar = self.header.skip_similar(&tokens);
        let messages: Vec<(Vec<String>, &[Cow<str>])> = (own.into_iter())
            .chain(similar.map(|skip| (&*self.header, skip)))
            .map(|(header, skip)| (level(header, &tokens, skip), &tokens[skip..]))
            .collect();
        let mut tried: HashSet<&[String]> = HashSet::new();
        for c in self.clusters.iter().filter(|c| c.count > 0) {
            let skip = self.header.skip(&c.template);
            let header = &c.template[..skip];
            if tried.len() >= MAX_HEADERS || !tried.insert(header) {
                continue;
            }
            let header: Vec<Cow<str>> = header.iter().map(|t| t.as_str().into()).collect();
            let levels = level(&self.header, &header, skip);
            for (_, message) in messages.iter().filter(|(l, _)| *l == levels) {
                entry.tokens = header.iter().chain(*message).cloned().collect();
                if let Some(i) = self.find(&entry) {
                    return Some(i);
                }
            }
        }
        None
    }

    /// The cluster that this entry would join.
    fn find(&self, entry: &Entry) -> Option<usize> {
        let skip = self.header.skip(&entry.tokens);
        let key = group_key(entry, &self.header, skip, self.config.prefix_depth);
        let bucket = self.groups.get(&key)?;
        bucket.place(&self.clusters, entry, skip, &self.config)
    }

    /// The clusters so far. One whose lines were moved to another has a count of 0.
    pub(crate) fn clusters(&self) -> &[Cluster] {
        &self.clusters
    }

    /// Merge a template produced by another `Drain` (used by [`parse_parallel`]).
    pub fn add_cluster(&mut self, c: Cluster) {
        self.merge_cluster(c);
    }

    fn merge_cluster(&mut self, c: Cluster) -> Option<usize> {
        let examples: Vec<&str> = c.examples.iter().map(String::as_str).collect();
        let entry = Entry {
            severity: Severity {
                flagged: c.flagged,
                warning: c.warning,
            },
            tokens: c.template.iter().map(|t| t.as_str().into()).collect(),
            count: c.count,
            lines: c.lines,
            first_line: c.first_line,
            apart: c.apart,
            rest: c.rest,
            tally: c.tally,
            trace: c.trace,
            places: c.places,
        };
        self.add(entry, &examples)
    }

    /// Finish and return clusters, most frequent first.
    pub fn into_clusters(mut self) -> Vec<Cluster> {
        self.clusters.retain(|c| c.count > 0); // see `merge_variants`
        sort(&mut self.clusters);
        self.clusters
    }

    /// Returns the position of the cluster that the entry is in now. Blank lines have none.
    fn add(&mut self, entry: Entry, examples: &[&str]) -> Option<usize> {
        let tokens = &entry.tokens;
        if tokens.is_empty() {
            return None;
        }
        let skip = self.header.skip(tokens);
        let key = group_key(&entry, &self.header, skip, self.config.prefix_depth);
        let bucket = self.groups.entry(key).or_default();
        // Traces in one bucket have the same cause, so their messages differ only in values.
        let at_least = if entry.trace.is_some() {
            Apart::Nothing
        } else if tokens.len() - skip > SHORT_MESSAGE {
            Apart::PlainWords
        } else {
            Apart::Words
        };
        // Another `Drain` may have found too many variants of this message.
        let at_least = at_least.max(entry.apart);
        if bucket.apart < at_least {
            self.merge_variants(key, at_least);
            return self.add(entry, examples);
        }
        let apart = bucket.apart;
        let Drain {
            config, clusters, ..
        } = self;

        match bucket.place(clusters, &entry, skip, config) {
            Some(idx) => {
                let c = &mut clusters[idx];
                for (i, (slot, tok)) in c.template.iter_mut().zip(tokens).enumerate() {
                    let tok: &str = tok.as_ref();
                    if apart == Apart::Words && i >= skip {
                        break; // only the kind of value differs, so the first one will do
                    }
                    if slot.as_str() != WILDCARD && slot.as_str() != tok {
                        *slot = WILDCARD.to_string();
                    }
                }
                c.count += entry.count;
                c.lines += entry.lines;
                if !examples.is_empty() && entry.places.lines.len() == examples.len() {
                    // A cluster, whose examples can be from before those that are here.
                    c.examples
                        .extend(examples.iter().map(|ex| (*ex).to_string()));
                    c.add_origin(entry.first_line, entry.tally, entry.places);
                    c.keep_first_examples(config.max_examples);
                } else {
                    // A line of the log, which comes after all that were added.
                    for ex in examples {
                        if c.examples.len() >= config.max_examples {
                            break;
                        }
                        c.examples.push((*ex).to_string());
                        c.places.lines.push(entry.first_line);
                    }
                    c.add_origin(entry.first_line, entry.tally, entry.places);
                }
                Some(idx)
            }
            None => {
                let idx = clusters.len();
                // A collision between buckets can leave the one for the rest unused.
                let rest =
                    bucket.rest.is_none() && (entry.rest || bucket.clusters.len() >= MAX_CLUSTERS);
                if rest {
                    bucket.rest = Some(idx);
                } else {
                    bucket.clusters.push(idx);
                }
                let too_many = apart != Apart::Nothing && bucket.clusters.len() > MAX_VARIANTS;
                let kept = examples.len().min(config.max_examples);
                let mut places = entry.places;
                if places.lines.len() != examples.len() {
                    places.lines = vec![entry.first_line; examples.len()];
                }
                places.lines.truncate(kept);
                places.examples.truncate(kept);
                clusters.push(Cluster {
                    template: tokens.iter().map(|t| t.to_string()).collect(),
                    count: entry.count,
                    lines: entry.lines,
                    first_line: entry.first_line,
                    flagged: entry.severity.flagged,
                    warning: entry.severity.warning,
                    apart,
                    rest,
                    examples: examples
                        .iter()
                        .take(config.max_examples)
                        .map(|s| (*s).to_string())
                        .collect(),
                    tally: entry.tally,
                    trace: entry.trace,
                    places,
                });
                if too_many {
                    return self.merge_variants(key, apart.next());
                }
                Some(idx)
            }
        }
    }

    /// Keep only these variants apart in a bucket from now on, as if it had always been so. Returns
    /// where the newest of its clusters is now.
    fn merge_variants(&mut self, key: u64, apart: Apart) -> Option<usize> {
        let bucket = self.groups.entry(key).or_default();
        bucket.apart = apart;
        let mut newest = None;
        for idx in std::mem::take(&mut bucket.clusters) {
            let old = &mut self.clusters[idx];
            let c = Cluster {
                template: std::mem::take(&mut old.template),
                examples: std::mem::take(&mut old.examples),
                tally: old.tally.take(),
                trace: old.trace.take(),
                places: std::mem::take(&mut old.places),
                ..*old
            };
            old.count = 0; // left out by `into_clusters`
            newest = self.merge_cluster(c);
        }
        newest
    }
}

/// Find the most similar template in this bucket.
fn best_match(
    bucket: &Bucket,
    clusters: &[Cluster],
    entry: &Entry,
    skip: usize,
    config: &Config,
) -> Option<usize> {
    let tokens = &entry.tokens;
    let words_needed = config.similarity.min(MIN_WORDS);
    let mut best: Option<(usize, f64)> = None;
    for &idx in &bucket.clusters {
        let template = &clusters[idx].template;
        if template.len() != tokens.len() || clusters[idx].trace != entry.trace {
            continue; // hash collision between buckets
        }
        if !bucket.apart.allows(&template[skip..], &tokens[skip..]) {
            continue;
        }
        let sim = similarity(&template[skip..], &tokens[skip..]);
        if sim >= config.similarity
            && best.is_none_or(|(_, b)| sim > b)
            && share_words(&template[skip..], &tokens[skip..], words_needed)
        {
            best = Some((idx, sim));
        }
    }
    best.map(|(idx, _)| idx)
}

/// A log line, a stack trace, or a template that stands for many of either.
struct Entry<'a> {
    tokens: Vec<Cow<'a, str>>,
    severity: Severity,
    count: u64,
    lines: u64,
    first_line: usize,
    /// See [`Cluster::apart`].
    apart: Apart,
    /// See [`Cluster::rest`].
    rest: bool,
    tally: Option<Tally>,
    trace: Option<TraceKind>,
    places: Places,
}

impl<'a> Entry<'a> {
    /// The lines of one entry: a log line, or a whole stack trace.
    fn of(lines: &[&'a str], line_no: usize) -> Option<Self> {
        Some(match trace::find(lines).first() {
            Some(trace) => Entry::from_trace(trace, lines, line_no),
            None => Entry::read(lines.first()?, line_no),
        })
    }

    fn read(line: &'a str, line_no: usize) -> Self {
        let (tokens, severity, trace) = match read_json(line) {
            // Field names can contain such words too, so only look at what is kept.
            Some(json) => {
                let mut severity = Severity::of(&json.tokens.join(" "));
                severity.flagged |= json.trace.is_some();
                (json.tokens, severity, json.trace)
            }
            // Colour codes are looked for only once.
            None => match strip_colours(line) {
                Cow::Borrowed(line) => (tokenize_plain(line), Severity::of(line), None),
                Cow::Owned(line) => (own(tokenize_plain(&line)), Severity::of(&line), None),
            },
        };
        Entry {
            tokens,
            severity,
            count: 1,
            lines: 1,
            first_line: line_no,
            apart: Apart::default(),
            rest: false,
            tally: None,
            trace,
            places: Places::default(),
        }
    }

    /// `lines` are those in which the trace was found.
    fn from_trace(trace: &Trace, lines: &[&'a str], line_no: usize) -> Self {
        let mut entry = Entry::read(trace.head.map_or("", |i| lines[i]), line_no);
        if trace.head.is_none() {
            entry.tokens = own(tokenize(&trace.prefix));
        }
        let words = trace.details.split_whitespace();
        entry
            .tokens
            .extend(words.map(|w| Cow::Owned(mask_token(w).into_owned())));
        if entry.tokens.is_empty() {
            entry.tokens = tokenize(trace::NO_MESSAGE);
        }
        entry.severity.flagged |= trace.is_error;
        let is_blank = |i: &&usize| lines[**i].trim().is_empty();
        entry.lines = trace.lines.iter().filter(|i| !is_blank(i)).count() as u64;
        entry.trace = Some(TraceKind {
            types: trace.types.clone(),
            location: trace.location.clone(),
        });
        entry
    }
}

/// Most frequent first.
fn sort(clusters: &mut [Cluster]) {
    clusters.sort_by_key(|c| (Reverse(c.count), c.places.first, c.first_line));
}

fn own(tokens: Vec<Cow<str>>) -> Vec<Cow<'static, str>> {
    let own = |t: Cow<str>| Cow::Owned(t.into_owned());
    tokens.into_iter().map(own).collect()
}

fn group_key(entry: &Entry, header: &Header, skip: usize, depth: usize) -> u64 {
    let (tokens, severity) = (&entry.tokens, entry.severity);
    let mut h = Fnv::new();
    h.write(&[u8::from(severity.flagged), u8::from(severity.warning)]);
    for level in header.levels(tokens, skip) {
        h.write(level.as_bytes());
        h.write(&[0xff]);
    }
    h.write(&(tokens.len() as u64).to_le_bytes());
    if let Some(trace) = &entry.trace {
        // This says more than the first words, such as the name of the thread that crashed.
        for part in [&trace.types, trace.location.as_deref().unwrap_or("")] {
            h.write(part.as_bytes());
            h.write(&[0xff]);
        }
        return h.finish();
    }
    h.write(&header.path(tokens, skip, depth).to_le_bytes());
    h.finish()
}

/// Do the lines differ only in values, such as `key=<HEX>` and `key=<NUM>`? Not `user=<NUM>` and
/// `key=<NUM>`: what is around the values must be the same.
fn same_words(template: &[String], tokens: &[Cow<str>]) -> bool {
    template.iter().zip(tokens).all(|(t, tok)| {
        t == tok
            || (t.contains('<') && tok.contains('<') && around_values(t).eq(around_values(tok)))
    })
}

/// The characters of a token that are not in a placeholder: `key=` of `key=<NUM>`.
fn around_values(token: &str) -> impl Iterator<Item = char> + '_ {
    let mut inside = false;
    token.chars().filter(move |&c| {
        let was_inside = inside;
        inside = c == '<' || inside && c != '>';
        !inside && !was_inside
    })
}

/// Do the lines have the same plain words, except where a name is expected?
/// `VM Started (Lifecycle Event)` and `VM Paused (Lifecycle Event)` don't, but
/// `opened for user bob` and `opened for user eve` do.
fn same_plain_words(template: &[String], tokens: &[Cow<str>]) -> bool {
    (0..template.len()).all(|i| {
        let (t, token) = (template[i].as_str(), tokens[i].as_ref());
        t == token
            || !is_plain_word(t)
            || !is_plain_word(token)
            || i > 0 && is_before_name(&tokens[i - 1])
    })
}

/// Only letters, apart from punctuation around them and hyphens, as in `half-open`. Not `eth0`, `db.example.com` or `user=bob`.
fn is_plain_word(token: &str) -> bool {
    let word = token.trim_matches(|c: char| c.is_ascii_punctuation() && c != '<' && c != '>');
    !word.is_empty() && word.chars().all(|c| c.is_alphabetic() || c == '-')
}

fn is_before_name(token: &str) -> bool {
    BEFORE_NAMES.iter().any(|w| w.eq_ignore_ascii_case(token))
}

/// Fraction of positions where the template matches the tokens.
/// Wildcards in the template count as matches.
fn similarity<T: AsRef<str>>(template: &[String], tokens: &[T]) -> f64 {
    if template.is_empty() {
        return 1.0; // the lines are all header
    }
    let matched = template
        .iter()
        .zip(tokens)
        .filter(|(t, tok)| {
            let tok: &str = tok.as_ref();
            t.as_str() == WILDCARD || t.as_str() == tok
        })
        .count();
    matched as f64 / template.len() as f64
}

/// Do the template and the tokens share enough words, not counting values? Values that match say
/// little: `memory limit: <NUM> MB, free: <NUM> MB` and `Total memory: <NUM> MB, used: <NUM> MB`
/// are different messages.
///
/// More than `minimum` must be the same. Of one or two words, exactly that much will do: `user bob`
/// and `user eve` are alike, but not two sentences that share every other word.
fn share_words<T: AsRef<str>>(template: &[String], tokens: &[T], minimum: f64) -> bool {
    let (mut same, mut all) = (0, 0);
    for (t, token) in template.iter().zip(tokens) {
        let token: &str = token.as_ref();
        if t == token && !is_value(token) {
            same += 1;
            all += 1;
        } else if t != token && t != WILDCARD {
            all += 1;
        }
    }
    let needed = minimum * all as f64;
    same == all || same as f64 > needed || all <= 2 && same as f64 == needed
}

/// Is the token only placeholders and punctuation, such as `<IP>:<NUM>` or `-`?
pub(crate) fn is_value(token: &str) -> bool {
    let mut inside = false;
    token.chars().all(|c| {
        inside = c == '<' || inside && c != '>';
        inside || !c.is_alphanumeric()
    })
}

/// Parse on a single thread. Useful as a baseline for benchmarks.
///
/// It does the same as [`parse_parallel`], chunks included. Without them, some templates would be
/// different, and so would their ids.
pub fn parse(text: &str, config: &Config) -> Vec<Cluster> {
    let pool = rayon::ThreadPoolBuilder::new().num_threads(1).build();
    pool.expect("one more thread can be started")
        .install(|| parse_parallel(text, config))
}

/// Parse using all CPU cores (see the module docs for how chunks are merged).
pub fn parse_parallel(text: &str, config: &Config) -> Vec<Cluster> {
    parse_reader(Cursor::new(text), config).expect("text in memory can always be read")
}

/// Like [`parse_parallel`], for the raw bytes of a log that may be larger than memory. They are
/// decoded like [`decode`](crate::decode()) does.
pub fn parse_reader(input: impl Read + Seek + Send, config: &Config) -> io::Result<Vec<Cluster>> {
    parse_logs(&mut Blocks::new(input, config.chunk_lines), config)
}

pub(crate) fn parse_logs(blocks: &mut Blocks, config: &Config) -> io::Result<Vec<Cluster>> {
    Ok(parse_noted(blocks, config)?.0)
}

/// Like [`parse_logs`], with what the reader should know about the times that were read, if the
/// filter leaves some out.
pub(crate) fn parse_noted(
    blocks: &mut Blocks,
    config: &Config,
) -> io::Result<(Vec<Cluster>, Vec<String>)> {
    let samples = read_samples(blocks)?;
    if config.filter.has_times() {
        let mut timed = || -> Result<_, LogError> {
            let mut timeline = Timeline::read(blocks, &samples)?;
            timeline.limit(&config.filter)?;
            let slots = Slots::buckets(&timeline.buckets());
            let clusters = parse_timed(blocks, &samples, config, &timeline, &slots)?;
            Ok((clusters, timeline.notes))
        };
        return timed().map_err(|e| match e {
            LogError::Read(e) => e,
            other => io::Error::new(io::ErrorKind::InvalidInput, other.to_string()),
        });
    }
    let after = place_after(config, blocks)?;
    let clusters = parse_blocks(blocks, &samples, config, |drain, block| {
        let lines: Vec<&str> = block.text.lines().collect();
        drain.add_lines_from(&lines, block.first_line + 1, first_example(after, block));
    })?;
    Ok((clusters, Vec::new()))
}

/// The file and line that [`Config::examples_after`] means. The files must be in the order in
/// which they are read.
fn place_after(config: &Config, blocks: &Blocks) -> io::Result<Option<(usize, usize)>> {
    let Some(after) = &config.examples_after else {
        return Ok(None);
    };
    let wrong = |problem: &str| {
        let message = format!("can't go on after {after:?}: {problem}");
        io::Error::new(io::ErrorKind::InvalidInput, message)
    };
    let logs = blocks.logs();
    let (name, line) = match after.rsplit_once(':') {
        Some((name, line)) => (Some(name), line),
        None => (None, after.as_str()),
    };
    let line = line.trim().parse().ok().filter(|&line| line > 0);
    let line = line.ok_or_else(|| wrong("it must end with the number of a line"))?;
    let named = |name: &str| logs.files.iter().position(|file| file.name == name);
    let file = match name {
        Some(name) => named(name).ok_or_else(|| wrong("none of the logs has that name"))?,
        None if logs.are_named() => return Err(wrong("it must say which file, as `file:line`")),
        None => 0,
    };
    Ok(Some((file, line)))
}

/// The number of the first line of the block's file that can be an example.
fn first_example(after: Option<(usize, usize)>, block: &Block) -> usize {
    match after {
        None => 0,
        Some((file, line)) => match block.file.cmp(&file) {
            Ordering::Less => usize::MAX,
            Ordering::Equal => line + 1,
            Ordering::Greater => 0,
        },
    }
}

/// Like [`parse_logs`], with a [`Tally`] for every cluster with lines from a file with times.
/// The samples and the timeline must come from the same blocks.
pub(crate) fn parse_timed(
    blocks: &mut Blocks,
    samples: &[Sample],
    config: &Config,
    timeline: &Timeline,
    slots: &Slots,
) -> io::Result<Vec<Cluster>> {
    let after = place_after(config, blocks)?;
    parse_blocks(blocks, samples, config, |drain, block| {
        let mut clock = timeline.clock(block.file, block.index);
        let lines: Vec<&str> = block.text.lines().collect();
        let moments: Option<Vec<Moment>> = clock
            .as_mut()
            .map(|clock| lines.iter().map(|line| clock.read(line)).collect());
        let from = first_example(after, block);
        let times = (timeline, slots);
        drain.add_timed_lines(
            &lines,
            block.first_line + 1,
            moments.as_deref(),
            times,
            from,
        );
    })
}

/// What is known about a log that more lines will be added to.
pub(crate) struct Learned {
    pub drain: Drain,
    pub lines: usize,
    /// Minutes in which something was written. 0 if the log has no times.
    pub minutes: usize,
}

/// Read one log into a `Drain` that more lines can be added to.
pub(crate) fn learn(blocks: &mut Blocks, config: &Config) -> io::Result<Learned> {
    let samples = read_samples(blocks)?;
    let timeline = Timeline::read(blocks, &samples).ok();
    let total = AtomicUsize::new(0);
    let minutes = Mutex::new(HashSet::new());
    let mut drains = drain_blocks(blocks, &samples, config, |drain, block| {
        let lines: Vec<&str> = block.text.lines().collect();
        drain.add_lines(&lines, block.first_line + 1);
        total.fetch_max(block.first_line + lines.len(), Relaxed);
        let clock = timeline
            .as_ref()
            .and_then(|t| t.clock(block.file, block.index));
        if let Some(mut clock) = clock {
            let minute = |line: &&str| clock.read(line).instant().div_euclid(MINUTE);
            let mut found: Vec<i64> = lines.iter().map(minute).collect();
            found.dedup();
            minutes.lock().expect("no thread panicked").extend(found);
        }
    })?;
    Ok(Learned {
        drain: drains.pop().expect("one log has one format"),
        lines: total.into_inner(),
        minutes: minutes.into_inner().expect("no thread panicked").len(),
    })
}

fn parse_blocks(
    blocks: &mut Blocks,
    samples: &[Sample],
    config: &Config,
    add_block: impl Fn(&mut Drain, &Block) + Sync,
) -> io::Result<Vec<Cluster>> {
    let drains = drain_blocks(blocks, samples, config, add_block)?;
    let parts = drains.into_iter().map(Drain::into_clusters).collect();
    Ok(combine(parts, config.max_examples))
}

/// One `Drain` for each format of the files.
fn drain_blocks(
    blocks: &mut Blocks,
    samples: &[Sample],
    config: &Config,
    add_block: impl Fn(&mut Drain, &Block) + Sync,
) -> io::Result<Vec<Drain>> {
    let formats = Formats::detect(samples, config.prefix_depth);
    let drain = |format: usize| Drain::with_header(config.clone(), formats.headers[format].clone());
    let mut merged: Vec<Drain> = (0..formats.headers.len()).map(drain).collect();
    blocks.each(
        |block| {
            let file = block.file;
            let format = formats.of_file[file];
            let mut drain = drain(format);
            add_block(&mut drain, block);
            let mut clusters = drain.into_clusters();
            clusters.iter_mut().for_each(|c| c.set_file(file));
            (format, clusters)
        },
        // Chunks arrive in file order, so earliest examples and line numbers win.
        |(format, clusters)| {
            for cluster in clusters {
                merged[format].add_cluster(cluster);
            }
        },
    )?;
    Ok(merged)
}

/// Add up clusters from different formats that have the same template, so the same id.
fn combine(mut parts: Vec<Vec<Cluster>>, max_examples: usize) -> Vec<Cluster> {
    if parts.len() < 2 {
        return parts.pop().unwrap_or_default();
    }
    let mut clusters: Vec<Cluster> = Vec::new();
    let key = |c: &Cluster| {
        let severity = (c.flagged, c.warning);
        (c.template.clone(), severity, c.trace.clone())
    };
    let mut known: HashMap<_, usize> = HashMap::new();
    for part in parts {
        let mut new = Vec::new();
        for c in part {
            match known.get(&key(&c)) {
                Some(&i) => clusters[i].merge(c, max_examples),
                None => new.push(c),
            }
        }
        for c in new {
            known.entry(key(&c)).or_insert(clusters.len());
            clusters.push(c);
        }
    }
    sort(&mut clusters);
    clusters
}

#[cfg(test)]
mod tests {
    use super::*;

    fn templates(clusters: &[Cluster]) -> Vec<String> {
        let mut t: Vec<String> = clusters.iter().map(Cluster::template_string).collect();
        t.sort();
        t
    }

    #[test]
    fn lines_differing_only_in_numbers_group_together() {
        let text = "INFO GET /users/1 200 12ms\nINFO GET /users/22 200 7ms\nINFO GET /users/333 200 91ms\n";
        let clusters = parse(text, &Config::default());
        assert_eq!(clusters.len(), 1);
        assert_eq!(clusters[0].count, 3);
        assert_eq!(
            clusters[0].template_string(),
            "INFO GET /users/<NUM> <NUM> <NUM>"
        );
        assert_eq!(clusters[0].first_line, 1);
    }

    /// log4j's `%d` and Python's `logging` write the milliseconds after a comma.
    #[test]
    fn comma_milliseconds_do_not_split_patterns() {
        let mut text = String::new();
        for i in 0..600 {
            let msg = match i % 3 {
                0 => format!("INFO main: job {i} finished"),
                1 => "WARN pool: slow query on replica".to_string(),
                _ => "INFO main: heartbeat".to_string(),
            };
            text.push_str(&format!(
                "2026-12-04 18:{:02}:{:02},{:03} {msg}\n",
                i / 60,
                i % 60,
                i * 37 % 1_000
            ));
        }
        for clusters in [
            parse(&text, &Config::default()),
            parse_parallel(&text, &Config::default()),
        ] {
            let time = "<HEX> <NUM>:<NUM>:<NUM>";
            assert_eq!(
                templates(&clusters),
                [
                    format!("{time} INFO main: heartbeat"),
                    format!("{time} INFO main: job <NUM> finished"),
                    format!("{time} WARN pool: slow query on replica"),
                ]
            );
        }
    }

    #[test]
    fn differing_words_become_wildcards() {
        let text = "INFO auth user alice logged in\nINFO auth user bob logged in\n";
        let clusters = parse(text, &Config::default());
        assert_eq!(clusters.len(), 1);
        assert_eq!(
            clusters[0].template_string(),
            "INFO auth user <*> logged in"
        );
    }

    #[test]
    fn different_messages_stay_separate() {
        let text =
            "INFO cache hit key 1\nERROR db connection refused by host\nINFO cache hit key 2\n";
        let clusters = parse(text, &Config::default());
        assert_eq!(clusters.len(), 2);
        assert_eq!(clusters[0].count, 2); // most frequent first
    }

    #[test]
    fn blank_lines_are_ignored() {
        let clusters = parse("\n\n   \nINFO ok\n", &Config::default());
        assert_eq!(clusters.len(), 1);
        assert_eq!(clusters[0].first_line, 4);
    }

    #[test]
    fn parallel_matches_sequential() {
        let mut text = String::new();
        for i in 0..1_000 {
            match i % 3 {
                0 => text.push_str(&format!("t{i} INFO GET /users/{i} 200 {}ms\n", i % 97)),
                1 => text.push_str(&format!("t{i} WARN slow query took {}ms\n", i * 3)),
                _ => text.push_str(&format!("t{i} INFO job {i} done\n")),
            }
        }
        text.push_str("t9 FATAL panic at src/main.rs:42\n");

        let config = Config {
            chunk_lines: 64, // force many chunks
            ..Config::default()
        };
        let seq = parse(&text, &config);
        let par = parse_parallel(&text, &config);

        assert_eq!(templates(&seq), templates(&par));
        let total: u64 = par.iter().map(|c| c.count).sum();
        assert_eq!(total, 1_001);
        let panic = par
            .iter()
            .find(|c| c.template_string().contains("panic"))
            .unwrap();
        assert_eq!(panic.first_line, 1_001);
    }

    /// 20,000 routine JSON lines and one panic. Python's `json.dumps` writes a space after
    /// `:` and `,`; most other loggers don't.
    fn json_log(colon: &str, comma: &str) -> String {
        let line = |i: usize, level: &str, msg: &str| {
            format!(
                "{{\"time\"{colon}\"2026-12-04T14:02:{:02}Z\"{comma}\"level\"{colon}\"{level}\"{comma}\"msg\"{colon}\"{msg}\"{comma}\"id\"{colon}{i}}}\n",
                i % 60
            )
        };
        let mut text = String::new();
        for i in 0..20_000 {
            if i == 12_345 {
                text.push_str(&line(i, "fatal", "worker panic"));
            }
            text.push_str(&match i % 4 {
                0 => line(i, "info", "request completed"),
                1 => line(i, "info", "job finished"),
                2 => line(i, "debug", "cache hit"),
                _ => line(i, "warn", "slow query"),
            });
        }
        text
    }

    #[test]
    fn json_errors_are_not_merged_into_routine_lines() {
        let config = Config {
            chunk_lines: 1_000,
            ..Config::default()
        };
        for text in [json_log(": ", ", "), json_log(":", ",")] {
            for clusters in [parse(&text, &config), parse_parallel(&text, &config)] {
                assert_eq!(
                    templates(&clusters),
                    [
                        "debug cache hit",
                        "fatal worker panic",
                        "info job finished",
                        "info request completed",
                        "warn slow query",
                    ]
                );
                let panic = clusters.last().unwrap();
                assert_eq!((panic.count, panic.first_line), (1, 12_346));
                // Examples stay raw, so no field is lost.
                assert!(panic.examples[0].contains("12345"));
            }
        }
    }

    #[test]
    fn json_error_field_keeps_a_line_out_of_a_similar_pattern() {
        let mut text = "{\"level\": \"info\", \"msg\": \"request done in 5ms\"}\n".repeat(100);
        text.push_str(
            "{\"level\": \"info\", \"msg\": \"request done\", \"error\": \"connection reset\"}\n",
        );
        let clusters = parse(&text, &Config::default());
        assert_eq!(
            templates(&clusters),
            [
                "info request done in <NUM>",
                "info+error request done error=connection reset",
            ]
        );
    }

    /// Shapes and proportions of the OpenSSH sample in Loghub: every line starts with the
    /// same six tokens, and one login succeeds among hundreds that fail.
    fn ssh_log() -> String {
        let mut text = String::new();
        for i in 0..2_000 {
            let (min, sec, pid) = (i / 60 % 60, i % 60, 24_200 + i);
            let msg = match i % 5 {
                _ if i == 957 => "Accepted password for fztu from 119.137.62.142 port 49116 ssh2",
                0 => "Failed password for root from 183.62.140.253 port 5049 ssh2",
                1 => "Received disconnect from 183.62.140.253: 11: Bye Bye [preauth]",
                2 => "pam_unix(sshd:auth): check pass; user unknown",
                3 => "Invalid user webmaster from 173.234.31.186",
                _ => "Connection closed by 173.234.31.186 [preauth]",
            };
            text.push_str(&format!(
                "Dec 10 09:{min:02}:{sec:02} LabSZ sshd[{pid}]: {msg}\n"
            ));
        }
        text
    }

    #[test]
    fn shared_header_does_not_hide_the_only_successful_login() {
        let text = ssh_log();
        let config = Config {
            chunk_lines: 300,
            ..Config::default()
        };
        for clusters in [parse(&text, &config), parse_parallel(&text, &config)] {
            let header = "<MONTH> <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]:";
            assert_eq!(
                templates(&clusters),
                [
                    "Accepted password for fztu from <IP> port <NUM> <ID>",
                    "Connection closed by <IP> [preauth]",
                    "Failed password for root from <IP> port <NUM> <ID>",
                    "Invalid user webmaster from <IP>",
                    "Received disconnect from <IP>: <NUM>: Bye Bye [preauth]",
                    "pam_unix(sshd:auth): check pass; user unknown",
                ]
                .map(|message| format!("{header} {message}"))
            );
            let login = clusters.last().unwrap();
            assert_eq!((login.count, login.first_line), (1, 958));
        }
    }

    #[test]
    fn names_right_after_the_header_do_not_split_patterns() {
        let mut text = String::new();
        for a in ["al", "bo", "cy", "da", "ed", "fi", "gu"] {
            for b in ["ax", "by", "co", "de", "fu", "gi", "ho"] {
                for action in ["logged in", "logged out", "was locked by admin", "left"] {
                    text.push_str(&format!("09:15:02 INFO user {a}{b} {action}\n"));
                }
            }
        }
        let clusters = parse(&text, &Config::default());
        assert_eq!(
            templates(&clusters),
            [
                "<NUM>:<NUM>:<NUM> INFO user <*> left",
                "<NUM>:<NUM>:<NUM> INFO user <*> logged <*>",
                "<NUM>:<NUM>:<NUM> INFO user <*> was locked by admin",
            ]
        );
    }

    /// 600 lines that start with one of 60 names, each written by `line`.
    fn logins(line: impl Fn(&str) -> String) -> String {
        let names: Vec<String> = (0..60u8)
            .map(|i| {
                format!(
                    "{}{}",
                    char::from(b'a' + i / 8),
                    ["al", "bo", "cy", "da", "ed", "fi", "gu", "ho"][usize::from(i % 8)]
                )
            })
            .collect();
        (0..600).map(|i| line(&names[i * 7 % 60]) + "\n").collect()
    }

    #[test]
    fn names_at_the_start_of_lines_without_a_header_do_not_split_patterns() {
        let text = logins(|name| format!("{name} logged in from web"));
        assert_eq!(both(&text), [("<*> logged in from web".to_string(), 600)]);
    }

    #[test]
    fn rows_without_spaces_group_by_their_fields() {
        let mut rows = logins(|name| format!("2026-12-04T10:00:01,INFO,{name},login"));
        rows += &"2026-12-04T10:00:02,ERROR,payment,card,declined\n".repeat(3);
        assert_eq!(
            both(&rows),
            [
                (
                    "<ID>:<NUM>:<NUM>, ERROR, payment, card, declined".to_string(),
                    3
                ),
                ("<ID>:<NUM>:<NUM>, INFO, <*> login".to_string(), 600),
            ]
        );
    }

    #[test]
    fn names_at_the_start_of_json_messages_do_not_split_patterns() {
        let text =
            logins(|name| format!(r#"{{"level":"info","msg":"{name} logged in from web"}}"#));
        assert_eq!(
            both(&text),
            [("info <*> logged in from web".to_string(), 600)]
        );
    }

    /// Templates and counts, after checking that both parsers agree.
    fn both(text: &str) -> Vec<(String, u64)> {
        let config = Config {
            chunk_lines: 50,
            ..Config::default()
        };
        let sorted = |clusters: Vec<Cluster>| {
            let mut t: Vec<_> = clusters
                .iter()
                .map(|c| (c.template_string(), c.count))
                .collect();
            t.sort();
            t
        };
        let seq = sorted(parse(text, &config));
        assert_eq!(seq, sorted(parse_parallel(text, &config)));
        seq
    }

    #[test]
    fn hosts_and_threads_do_not_split_patterns() {
        let mut syslog = String::new();
        let mut threads = String::new();
        for i in 0..400 {
            let host = ["alpha", "beta", "gamma"][i / 3 % 3];
            let thread = ["main", "IPC Server handler 4 on 80", "Event Handler"][i / 3 % 3];
            let (level, msg) = [
                ("INFO", "job finished"),
                ("WARN", "slow query on replica"),
                ("INFO", "cache is warm again now"),
            ][i % 3];
            syslog += &format!("Dec {} 09:15:02 {host} app[{i}]: {msg}\n", i % 28 + 1);
            threads += &format!("09:15:02 {level} [{thread}] {msg}\n");
        }
        assert_eq!(both(&syslog).len(), 3);
        assert_eq!(both(&threads).len(), 3);
    }

    #[test]
    fn services_that_start_and_stop_are_not_hosts() {
        let mut text = String::new();
        for i in 0..300 {
            let service = ["nginx", "the login service", "all kernel modules now"][i % 3];
            let action = ["Starting", "Stopping"][i / 3 % 2];
            text += &format!("Dec 10 09:15:02 web systemd[1]: {action} {service}\n");
        }
        assert_eq!(both(&text).len(), 6);
    }

    #[test]
    fn lines_of_different_severity_do_not_share_a_pattern() {
        let mut text = String::new();
        for i in 0..90 {
            let state = ["normal", "warning", "critical"][i % 3];
            text += &format!("{i} node-{i} sensor reports that the fan speed is {state}\n");
        }
        let patterns = both(&text);
        assert_eq!(patterns.len(), 3);
        assert!(patterns.iter().all(|(_, count)| *count == 30));
    }

    #[test]
    fn an_error_word_in_a_wildcard_still_flags_the_pattern() {
        let text =
            "INFO moved to pool for failures by hand\nINFO moved to pool for timeouts by hand\n";
        let clusters = parse(text, &Config::default());
        assert_eq!(templates(&clusters), ["INFO moved to pool for <*> by hand"]);
        assert!(clusters[0].flagged);
    }

    #[test]
    fn short_messages_keep_a_few_variants_apart_but_not_many() {
        let mut text = String::new();
        for i in 0..200 {
            text += &format!("port {i} is {}\n", ["up", "down"][i % 2]);
            let name: String = format!("{i:03}")
                .bytes()
                .map(|b| char::from(b - b'0' + b'a'))
                .collect();
            text += &format!("hello there {name}\n");
        }
        assert_eq!(
            both(&text),
            [
                ("hello there <*>".to_string(), 200),
                ("port <NUM> is down".to_string(), 100),
                ("port <NUM> is up".to_string(), 100),
            ]
        );
    }

    /// Lines that share two words and nothing else. Every tenth is the same message.
    fn unlike_lines(n: usize) -> String {
        // Without vowels, so that no word looks like an error.
        let letters = b"bcdfghjkmnpqrstv";
        let word = |i: usize| -> String {
            let hash = (i as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 40;
            let letter = |k| char::from(letters[(hash >> (4 * k)) as usize % 16]);
            (0..5).map(letter).collect()
        };
        let line = |i: usize| {
            if i.is_multiple_of(10) {
                return "svc event cache was warmed up\n".to_string();
            }
            let words: Vec<String> = (0..4).map(|k| word(4 * i + k)).collect();
            format!("svc event {}\n", words.join(" "))
        };
        (0..n).map(line).collect()
    }

    #[test]
    fn lines_that_are_all_unlike_do_not_get_a_pattern_each() {
        let text = unlike_lines(4_000);
        let config = Config {
            chunk_lines: 1_500,
            ..Config::default()
        };
        let sequential = parse(&text, &config);
        let parallel = parse_parallel(&text, &config);
        assert_eq!(templates(&sequential), templates(&parallel));
        // Each line is compared with the patterns of its bucket, so they must stay few.
        assert!(
            sequential.len() <= MAX_CLUSTERS + 1,
            "{} patterns",
            sequential.len()
        );
        assert_eq!(sequential.iter().map(|c| c.count).sum::<u64>(), 4_000);
        let count = |template: &str| {
            let found = sequential.iter().find(|c| c.template_string() == template);
            found.map(|c| c.count)
        };
        assert_eq!(count("svc event cache was warmed up"), Some(400));
        let rest = 3_600 - (MAX_CLUSTERS as u64 - 1);
        assert_eq!(count("svc event <*> <*> <*> <*>"), Some(rest));
    }

    #[test]
    fn a_bucket_with_fewer_patterns_than_the_limit_keeps_them_all() {
        let text = unlike_lines(250);
        assert_eq!(parse(&text, &Config::default()).len(), 226);
    }

    #[test]
    fn coloured_levels_keep_lines_apart() {
        let mut text = String::new();
        for i in 0..20 {
            text += &format!("\x1b[32mINFO\x1b[0m job {i} done\n");
            text += &format!("\x1b[36mDEBUG\x1b[0m job {i} done\n");
            text += &format!("\x1b[31mERROR\x1b[0m job {i} was not done in time\n");
        }
        let clusters = parse(&text, &Config::default());
        assert_eq!(
            templates(&clusters),
            [
                "DEBUG job <NUM> done",
                "ERROR job <NUM> was not done in time",
                "INFO job <NUM> done"
            ]
        );
        let flagged: Vec<bool> = clusters.iter().map(|c| c.flagged).collect();
        assert_eq!(flagged.iter().filter(|f| **f).count(), 1);
    }

    #[test]
    fn short_messages_with_different_keys_are_different_patterns() {
        let text = "conn closed user=5\nconn closed key=7\nconn closed key=9\n\
                    request ok id=5\nrequest ok took=5ms\n\
                    cache miss key=0x7ffee4a1\ncache miss key=12\n";
        assert_eq!(
            both(text),
            [
                ("cache miss key=<HEX>".to_string(), 2),
                ("conn closed key=<NUM>".to_string(), 2),
                ("conn closed user=<NUM>".to_string(), 1),
                ("request ok id=<NUM>".to_string(), 1),
                ("request ok took=<NUM>".to_string(), 1),
            ]
        );
    }

    #[test]
    fn one_different_word_keeps_a_few_long_messages_apart() {
        let mut text = String::new();
        for i in 0..200 {
            let state = ["Started", "Paused", "Resumed"][i % 3];
            text += &format!("[instance: {i}] VM {state} (Lifecycle Event)\n");
            let user = ["alice", "bob", "eve"][i / 3 % 3];
            text += &format!("session number {i} was opened for user {user} just now\n");
            let host = ["db", "web"][i % 2];
            text += &format!("connection {i} to {host}.example.com port 80 was closed\n");
        }
        assert_eq!(
            both(&text),
            [
                ("[instance: <NUM>] VM Paused (Lifecycle Event)".into(), 67),
                ("[instance: <NUM>] VM Resumed (Lifecycle Event)".into(), 66),
                ("[instance: <NUM>] VM Started (Lifecycle Event)".into(), 67),
                ("connection <NUM> to <*> port <NUM> was closed".into(), 200),
                (
                    "session number <NUM> was opened for user <*> just now".into(),
                    200
                ),
            ]
        );
    }

    #[test]
    fn many_names_do_not_hide_a_different_word() {
        let mut text = String::new();
        for i in 0..200 {
            let state = ["installed", "unpacked", "half-removed"][i % 3];
            let package = [
                "zip", "tree", "jq", "less", "bc", "curl", "file", "vim", "nginx", "git",
            ][i % 10];
            text += &format!("status {state} {package}.deb 1.{i}\n");
        }
        let patterns: Vec<String> = both(&text).into_iter().map(|(t, _)| t).collect();
        assert_eq!(
            patterns,
            [
                "status half-removed <*> <NUM>",
                "status installed <*> <NUM>",
                "status unpacked <*> <NUM>",
            ]
        );
    }

    /// Templates that chunks agree on can still change when they are merged, even with one chunk.
    #[test]
    fn ids_are_the_same_in_both_modes() {
        // The second line is unlike the first, but not unlike what the first one's template becomes.
        let text = "go now then a.x b.x c.x d.x\n\
                    go now then e.x f.x g.x h.x\n\
                    go now then a.x b.x c.x h.x\n\
                    go now then a.x b.x z.x h.x\n";
        for chunk_lines in [2, 50_000] {
            let config = Config {
                chunk_lines,
                ..Config::default()
            };
            let ids = |c: Vec<Cluster>| c.iter().map(|c| (c.id(), c.count)).collect::<Vec<_>>();
            assert_eq!(
                ids(parse(text, &config)),
                ids(parse_parallel(text, &config))
            );
        }
    }

    #[test]
    fn a_line_that_is_all_header_is_one_pattern() {
        let text = "09:15:02 INFO\n09:15:03 INFO\n09:15:04 INFO up\n09:15:05 INFO job done\n";
        let clusters = parse(text, &Config::default());
        assert_eq!(clusters.len(), 3);
        assert_eq!(clusters[0].template_string(), "<NUM>:<NUM>:<NUM> INFO");
        assert_eq!(clusters[0].count, 2);
    }

    #[test]
    fn a_hidden_error_word_gives_another_id() {
        let mut text = String::new();
        for i in 0..20 {
            text.push_str(&format!("INFO job task{i} finished ok\n"));
        }
        text.push_str("INFO job warn1 finished ok\n");
        text.push_str("INFO job fail1 finished ok\nINFO job timeout2 finished ok\n");
        let clusters = parse(&text, &Config::default());
        let template = "INFO job <ID> finished ok";
        assert_eq!(templates(&clusters), [template; 3]);
        assert!(clusters[1].flagged && !clusters[0].flagged);
        let ids: Vec<String> = clusters.iter().map(Cluster::id).collect();
        assert!(ids[0] != ids[1] && ids[1] != ids[2] && ids[0] != ids[2]);
        // An error that can be seen doesn't change the id.
        let visible = |flagged| Cluster {
            template: vec!["ERROR".into(), "x".into()],
            flagged,
            ..clusters[0].clone()
        };
        assert_eq!(visible(true).id(), visible(false).id());
    }

    #[test]
    fn a_line_and_a_stack_trace_with_the_same_text_have_different_ids() {
        let text = "ERROR parse failed\nINFO started\n\
                    ERROR parse failed\n\tat java.util.List.get(List.java:9)\n";
        let clusters = parse(text, &Config::default());
        let errors: Vec<&Cluster> = clusters.iter().filter(|c| c.flagged).collect();
        assert_eq!(errors.len(), 2);
        assert_eq!(errors[0].template, errors[1].template);
        assert_ne!(errors[0].id(), errors[1].id());
    }

    #[test]
    fn ids_are_stable() {
        let a = parse("INFO GET /x 1\n", &Config::default());
        let b = parse("INFO GET /x 2\n", &Config::default());
        assert_eq!(a[0].id(), b[0].id());
        assert_eq!(a[0].id().len(), 8);
    }

    /// Requests, with a crash after every few of them.
    fn log_with_crashes(crashes: usize) -> String {
        let mut text = String::new();
        for i in 0..crashes {
            for j in 0..i % 7 {
                text.push_str(&format!("12:00:00 INFO GET /orders/{j} 200\n"));
            }
            text.push_str(&format!("12:00:00 ERROR order {i} failed\n"));
            text.push_str(&format!("com.acme.OrderException: no order {i}\n"));
            text.push_str("\tat java.util.Map.get(Map.java:7)\n");
            // The rest of the stack depends on who called.
            for j in 0..i % 40 {
                text.push_str(&format!("\tat com.acme.Orders.step{j}(Orders.java:42)\n"));
            }
            text.push_str(&format!(
                "Caused by: com.acme.DbException: timeout after {i} ms\n"
            ));
            text.push_str("\tat com.acme.Db.query(Db.java:88)\n\t... 9 more\n");
        }
        text
    }

    #[test]
    fn a_crash_is_one_entry() {
        let text = log_with_crashes(300);
        // Small blocks, so that many of them would end inside a trace.
        for chunk_lines in [100, 257, 1_000, 50_000] {
            let config = Config {
                chunk_lines,
                ..Config::default()
            };
            for clusters in [parse(&text, &config), parse_parallel(&text, &config)] {
                assert_eq!(clusters.len(), 2, "{:#?}", templates(&clusters));
                let crash = clusters.iter().find(|c| c.flagged).unwrap();
                assert_eq!(
                    crash.template_string(),
                    "<NUM>:<NUM>:<NUM> ERROR order <NUM> failed com.acme.OrderException: no \
                     order <NUM> Caused by: com.acme.DbException: timeout after <NUM> ms"
                );
                assert_eq!(crash.location(), Some("com.acme.Db.query(Db.java:88)"));
                assert_eq!((crash.count, crash.first_line), (300, 1));
                assert_eq!(crash.examples[0].lines().count(), 6);
                let lines: u64 = clusters.iter().map(|c| c.lines).sum();
                assert_eq!(lines, text.lines().count() as u64);
            }
        }
    }

    #[test]
    fn values_do_not_make_messages_alike() {
        let mut text = String::new();
        for i in 1..=20 {
            text.push_str(&format!(
                "INFO Total memory: {i} MB, used: {i}.5 MB\n\
                 INFO memory limit: {i} MB, free: {i}.5 MB\n\
                 INFO started\nINFO cache is warm\n"
            ));
        }
        let templates = templates(&parse(&text, &Config::default()));
        for expected in [
            "INFO Total memory: <NUM> MB, used: <NUM> MB",
            "INFO memory limit: <NUM> MB, free: <NUM> MB",
        ] {
            assert!(templates.iter().any(|t| t == expected), "{templates:?}");
        }
    }

    #[test]
    fn crashes_at_different_places_stay_apart() {
        let crash = |line: usize, word: &str| {
            format!(
                "ValueError: {word}\n    at check (/app/a.js:{line}:1)\n    at run (/app/b.js:1:1)\n"
            )
        };
        let text = [crash(1, "x"), crash(2, "x"), crash(1, "y")].concat();
        let mut found: Vec<_> = parse(&text, &Config::default())
            .iter()
            .map(|c| (c.location().unwrap().to_string(), c.count, c.id()))
            .collect();
        found.sort();
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(
            (found[0].0.as_str(), found[0].1),
            ("check (/app/a.js:1:1)", 2)
        );
        assert_ne!(found[0].2, found[1].2);
    }
}
