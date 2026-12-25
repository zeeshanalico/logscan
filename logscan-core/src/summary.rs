//! Token-budgeted summaries.
//!
//! An AI agent can only read so much. Given all clusters, [`summarize`] picks what to
//! show within `max_tokens`:
//!
//! 1. Up to 40% of the budget goes to the **most frequent** patterns (what the system
//!    normally does).
//! 2. The rest goes to patterns that look like errors, **rare** ones first.
//! 3. Then come those with a word such as "cannot" or "lost" (see [`TROUBLE_WORDS`]). At least a
//!    tenth of the budget is kept for them, because a log can have many errors that always occur.
//! 4. Then come the other rare patterns. Rare ones are printed with a raw example line, or as
//!    just that line if there is only one. Of a burst of rare lines, such as when a program
//!    starts, only the first come before those from the rest of the log.
//! 5. Any budget left over goes back to frequent patterns.
//!
//! A long header of times, hosts and other values that vary is mostly left out of the text, but
//! not out of the JSON.
//!
//! Rare lines are where incidents hide, but there can be more of them than fit. The summary
//! says how many patterns it left out.
//!
//! Token cost is estimated as characters / 2.5. The usual rule of thumb, 4, is for English text.
//! Summaries are full of numbers, ids and punctuation, and take 2.3 to 2.9 characters per token
//! with the tokenizers of GPT-4, GPT-4o and Claude 2.

use std::borrow::Cow;
use std::cmp::Reverse;
use std::io;
use std::ops::Range;

use serde::Serialize;

use crate::blocks::Blocks;
use crate::drain::{is_value, parse_noted, parse_timed, Cluster, Config};
use crate::files::Logs;
use crate::json::is_json;
use crate::places::{render_files, Files, Names, PatternFiles};
use crate::stamp::SECOND;
use crate::timeline::{read_samples, LogError, Slots, Timeline};
use crate::trace;

const ERROR_WORDS: &[&str] = &[
    "error",
    "fatal",
    "panic",
    "exception",
    "fail",
    "timeout",
    "refused",
    "denied",
    "critical",
    "abort",
];

/// Names of levels that mean an error but have none of `ERROR_WORDS`. Only in capitals and on
/// their own, because `alert` and `err` are also on healthy lines.
const ERROR_LEVELS: &[&str] = &["ERR", "CRIT", "SEVERE", "EMERG", "ALERT"];

/// Kept apart from other lines, but not flagged as an error.
const WARNING_WORD: &str = "warn";

/// Words that often say that something went wrong, but are also on many healthy lines. They only
/// decide what goes into a summary first. Matched at the start of a word, in lowercase.
const TROUBLE_WORDS: &[&str] = &[
    // Refusals, as the C library and most programs word them.
    "bad",
    "can not",
    "can't",
    "cannot",
    "could not",
    "couldn't",
    "did not",
    "didn't",
    "disallowed",
    "forbidden",
    "illegal",
    "incompatible",
    "incorrect",
    "invalid",
    "malformed",
    "mismatch",
    "missing",
    "no route",
    "no space",
    "no such",
    "not allowed",
    "not available",
    "not enough",
    "not found",
    "not permitted",
    "not responding",
    "not supported",
    "rejected",
    "unable",
    "unauthorized",
    "unavailable",
    "unexpected",
    "unreachable",
    "unrecognized",
    "unresolved",
    "unsupported",
    "wrong",
    // Limits.
    "exceed",
    "exhausted",
    "expired",
    "insufficient",
    "out of",
    "overflow",
    "overload",
    "timed out",
    "too many",
    "too large",
    "too long",
    // Endings.
    "broken",
    "bug",
    "conflict",
    "core dump",
    "corrupt",
    "crash",
    "deadlock",
    "dead",
    "died",
    "disconnected",
    "dropped",
    "fault",
    "hung",
    "interrupted",
    "kill",
    "leak",
    "lockup",
    "lost",
    "prematurely",
    "problem",
    "reset by",
    "segfault",
    "signal",
    "stall",
    "stuck",
    "terminated",
    "violat",
    "warn",
];

/// Does the text contain one of `TROUBLE_WORDS`?
pub(crate) fn looks_like_trouble(text: &str) -> bool {
    let text = text.to_lowercase();
    TROUBLE_WORDS.iter().any(|word| {
        text.match_indices(word)
            .any(|(i, _)| !text[..i].ends_with(|c: char| c.is_alphanumeric()))
    })
}

/// `PREFIX[n][b]` has bit i set if byte n of word i is the letter `b`, in either case. The words
/// are `ERROR_WORDS`, then `ERROR_LEVELS`, then `WARNING_WORD`.
const PREFIX: [[u32; 256]; 3] = {
    let mut table = [[0; 256]; 3];
    let mut i = 0;
    while i <= WARNING_BIT {
        let word = if i < ERROR_WORDS.len() {
            ERROR_WORDS[i]
        } else if i < WARNING_BIT {
            ERROR_LEVELS[i - ERROR_WORDS.len()]
        } else {
            WARNING_WORD
        }
        .as_bytes();
        let mut n = 0;
        while n < 3 {
            table[n][word[n].to_ascii_lowercase() as usize] |= 1 << i;
            table[n][word[n].to_ascii_uppercase() as usize] |= 1 << i;
            n += 1;
        }
        i += 1;
    }
    // `E/Tag` and `F/Tag`, the errors of Android.
    table[0][b'E' as usize] |= ANDROID;
    table[0][b'F' as usize] |= ANDROID;
    table[1][b'/' as usize] |= ANDROID;
    let mut b = 0;
    while b < 256 {
        if (b as u8).is_ascii_alphanumeric() {
            table[2][b] |= ANDROID;
        }
        b += 1;
    }
    table
};

const WARNING_BIT: usize = ERROR_WORDS.len() + ERROR_LEVELS.len();
const ANDROID: u32 = 1 << (WARNING_BIT + 1);

/// What a line's words say about how bad it is.
#[derive(Clone, Copy, Default)]
pub(crate) struct Severity {
    /// It has one of `ERROR_WORDS` or `ERROR_LEVELS`, see [`is_error_at`].
    pub flagged: bool,
    /// It contains `WARNING_WORD`, in any case.
    pub warning: bool,
}

impl Severity {
    /// This runs on every line, so it looks up three letters at a time before comparing words.
    pub fn of(text: &str) -> Self {
        static TABLE: [[u32; 256]; 3] = PREFIX;
        let bytes = text.as_bytes();
        let mut found = Severity::default();
        for (i, w) in bytes.windows(3).enumerate() {
            let words = TABLE[0][w[0] as usize] & TABLE[1][w[1] as usize] & TABLE[2][w[2] as usize];
            if words == 0 {
                continue;
            }
            found.warning |= has_word(bytes, i, WARNING_WORD);
            found.flagged = found.flagged || is_error_at(bytes, i, words);
        }
        found
    }
}

/// Is the word here, in any case?
fn has_word(bytes: &[u8], i: usize, word: &str) -> bool {
    bytes[i..]
        .get(..word.len())
        .is_some_and(|b| b.eq_ignore_ascii_case(word.as_bytes()))
}

/// Does something at `i` say that the line is an error? `words` are the bits of `PREFIX` there.
///
/// - One of `ERROR_WORDS`, in any case, at the start of a word. A capital starts a word too, so
///   `IOException` and `ECONNREFUSED` count, but `nonfatal` doesn't. Neither do `failover`, a
///   count of none (`0 errors`, `errors=0`, `no error`) or a setting (`timeout=30s`).
/// - One of `ERROR_LEVELS`, in capitals and on its own.
/// - `E/` or `F/` before the tag of an Android line.
fn is_error_at(bytes: &[u8], i: usize, words: u32) -> bool {
    let before = &bytes[..i];
    let is_alphanumeric = |b: Option<&u8>| b.is_some_and(u8::is_ascii_alphanumeric);
    if words & ANDROID != 0 && before.last().is_none_or(u8::is_ascii_whitespace) {
        return true;
    }
    let is_level = |(n, level): (usize, &&str)| {
        words & (1 << (ERROR_WORDS.len() + n)) != 0
            && bytes[i..].starts_with(level.as_bytes())
            && !is_alphanumeric(before.last())
            && !is_alphanumeric(bytes.get(i + level.len()))
    };
    if ERROR_LEVELS.iter().enumerate().any(is_level) {
        return true;
    }
    ERROR_WORDS.iter().enumerate().any(|(n, word)| {
        if words & (1 << n) == 0 || !has_word(bytes, i, word) {
            return false;
        }
        let after = &bytes[i + word.len()..];
        let small = bytes[i].is_ascii_lowercase();
        let inside_a_word = small && before.last().is_some_and(u8::is_ascii_alphabetic);
        let is_none = small && follows_none(before);
        !(inside_a_word
            || is_none
            || *word == "fail" && is_failover(after)
            || names_a_value(word, after))
    })
}

/// A number that a template shows instead of the lines' own. It may be 0.
const ANY_NUMBER: &[u8] = b"<NUM>";

/// Does this end with `0` or `no`, as in `0 errors` and `no error found`?
fn follows_none(before: &[u8]) -> bool {
    let before = before.trim_ascii_end();
    [&b"0"[..], b"no", ANY_NUMBER].iter().any(|none| {
        let Some(start) = before.len().checked_sub(none.len()) else {
            return false;
        };
        // `10 errors` and `14:02:00 error` are not none.
        before[start..].eq_ignore_ascii_case(none)
            && before[..start]
                .last()
                .is_none_or(|b| b.is_ascii_whitespace() || b",;(".contains(b))
    })
}

/// `failover`, `fail-safe` and `failback` are what a system does so that it doesn't fail.
fn is_failover(after: &[u8]) -> bool {
    let after = match after {
        [b'-' | b'_', rest @ ..] => rest,
        _ => after,
    };
    [&b"over"[..], b"safe", b"back"].iter().any(|end| {
        after
            .get(..end.len())
            .is_some_and(|a| a.eq_ignore_ascii_case(end))
    })
}

/// Is the word the name of a count of none, as in `errors=0` and `error_count=0`, or of a
/// setting, as in `timeout=30s`?
fn names_a_value(word: &str, after: &[u8]) -> bool {
    let name = after
        .iter()
        .take_while(|b| b.is_ascii_alphanumeric() || **b == b'_');
    let Some(value) = after[name.count()..].strip_prefix(b"=") else {
        return false;
    };
    let is_zero = match value {
        [b'0', b'.', digit, ..] => !digit.is_ascii_digit(),
        [b'0', next, ..] => !next.is_ascii_alphanumeric(),
        _ => value == b"0",
    };
    let is_setting = word == "timeout" && value.first().is_some_and(u8::is_ascii_digit);
    is_zero || is_setting || value.starts_with(ANY_NUMBER)
}

/// Does the text say that something is an error? See [`is_error_at`].
pub(crate) fn looks_like_error(s: &str) -> bool {
    Severity::of(s).flagged
}

/// Longest template and example in JSON and in comparisons, in characters.
pub(crate) const MAX_CHARS: usize = 200;

/// The same in the text of a summary if not everything fits, to leave room for more patterns.
/// What a pattern is about is almost always at its start.
const FREQUENT_CHARS: usize = 120;
const RARE_CHARS: usize = 160;

/// Rare patterns that first appear at most this many lines apart belong to one burst.
const BURST_GAP: usize = 10;

/// Shares of the budget: how much may be spent after listing the most frequent patterns, then the
/// rare errors, then what looks like trouble. Whatever didn't fit gets another chance afterwards.
const FREQUENT_SHARE: f64 = 0.4;
const ERRORS_SHARE: f64 = 0.85;
const TROUBLE_SHARE: f64 = 0.95;

#[derive(Debug, Clone)]
pub struct SummaryOptions {
    pub max_tokens: usize,
    /// Patterns below this share of all lines (in percent) count as rare. So does a single line.
    pub rare_percent: f64,
}

impl Default for SummaryOptions {
    fn default() -> Self {
        SummaryOptions {
            max_tokens: 3_400,
            rare_percent: 0.1,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Pattern {
    pub id: String,
    pub template: String,
    pub count: u64,
    pub percent: f64,
    /// 1-based line number where the pattern first appeared, in the file `files.first`.
    pub first_line: usize,
    /// Set if several files were read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<PatternFiles>,
    /// The lines contain an error-like word (error, panic, timeout, ...), or a stack trace.
    pub flagged: bool,
    /// For a stack trace, the line of code that caused the error: of the frames that aren't in a
    /// library, the one closest to the error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub example: Option<String>,
    /// Set by [`summarize_with_times`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub times: Option<PatternTimes>,
    #[serde(skip)]
    text: PatternText,
    /// To print instead of `text` if not everything fits.
    #[serde(skip)]
    short_text: PatternText,
}

/// When the lines of one pattern were written.
#[derive(Debug, Clone, Serialize)]
pub struct PatternTimes {
    pub first: String,
    pub last: String,
    /// Lines in each of the equal parts of the log that [`LogTimes`] describes.
    pub counts: Vec<u64>,
}

/// The time span of a log. Times are written as the log's own clock showed them.
#[derive(Debug, Clone, Serialize)]
pub struct LogTimes {
    pub first: String,
    pub last: String,
    /// When the first of [`PatternTimes::counts`] starts, and how long each one is.
    pub counts_from: String,
    pub counts_seconds: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    pub total_lines: u64,
    pub total_patterns: usize,
    pub frequent: Vec<Pattern>,
    pub rare: Vec<Pattern>,
    pub omitted_patterns: usize,
    pub estimated_tokens: usize,
    /// Set by [`summarize_with_times`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub times: Option<LogTimes>,
    /// Set if several files were read, or a folder.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<Files>,
    /// What the reader should know about how the log was read, such as files that were left out.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// Size of the log, unpacked. 0 if it was summarized with [`summarize`].
    #[serde(skip)]
    pub total_bytes: u64,
}

/// How [`render_text`] prints a pattern.
#[derive(Debug, Clone)]
struct PatternText {
    template: String,
    rare: RareText,
}

/// The same in the list of rare patterns, where there is room for more.
#[derive(Debug, Clone)]
struct RareText {
    title: String,
    example: Option<String>,
}

impl PatternText {
    fn new(c: &Cluster, short: bool) -> Self {
        let header = long_header(&c.template);
        // A stack trace also has the message of its cause to show.
        let (frequent_chars, rare_chars) = match c.trace {
            None if short => (FREQUENT_CHARS, RARE_CHARS),
            _ => (max_chars(c), max_chars(c)),
        };
        let template = without_header(&c.template, &header, 0);
        let shorten = |line: &str| {
            let line = &*one_line(line);
            let words: Vec<&str> = line.split_whitespace().collect();
            // Otherwise the tokens are not the words, so the header can't be found.
            let short = (!header.is_empty() && words.len() == c.template.len())
                .then(|| without_header(&words, &header, HEADER_CHARS));
            truncate(short.as_deref().unwrap_or(line), rare_chars)
        };
        let rare = match c.examples.first() {
            // The only line says all that the template does. The template of a JSON line is much
            // easier to read than the line.
            Some(line) if c.count == 1 && !is_json(line.lines().next().unwrap_or_default()) => {
                RareText {
                    title: shorten(line),
                    example: None,
                }
            }
            example => RareText {
                title: truncate(&template, rare_chars),
                example: example.map(|line| shorten(line)),
            },
        };
        PatternText {
            template: truncate(&template, frequent_chars),
            rare,
        }
    }
}

/// A header with fewer varying tokens than this is printed in full.
const LONG_HEADER: usize = 4;
/// Print about this much of a long header in real lines: enough for a time and a name.
const HEADER_CHARS: usize = 40;

/// The tokens that vary at the start of the lines, if there are many: times, hosts, threads.
fn long_header(template: &[String]) -> Range<usize> {
    let varies = |token: &String| token.contains('<') && is_value(token);
    // Some logs put a fixed word first.
    let start = template.iter().take(2).position(varies).unwrap_or(0);
    let len = template[start..].iter().take_while(|t| varies(t)).count();
    if len < LONG_HEADER {
        return 0..0;
    }
    start..start + len
}

/// Join the tokens, but replace those in `header` after the first `keep` characters with `…`.
fn without_header<T: AsRef<str>>(tokens: &[T], header: &Range<usize>, keep: usize) -> String {
    let mut out = String::new();
    let mut left_out = false;
    for (i, token) in tokens.iter().enumerate() {
        let token = token.as_ref();
        if header.contains(&i) && (left_out || out.len() + token.len() > keep) {
            if !left_out {
                out.push_str("… ");
            }
            left_out = true;
            continue;
        }
        out.push_str(token);
        out.push(' ');
    }
    out.pop();
    out
}

pub fn summarize(clusters: &[Cluster], opts: &SummaryOptions) -> Summary {
    let total: u64 = clusters.iter().map(|c| c.lines).sum();
    let patterns = clusters
        .iter()
        .map(|c| to_pattern(c, total, None))
        .collect();
    pick(patterns, total, Source::default(), opts)
}

/// Parse one or more logs and summarize them together. The logs are never loaded into memory.
pub fn summarize_logs<'a>(
    logs: impl Into<Logs<'a>>,
    config: &Config,
    opts: &SummaryOptions,
) -> io::Result<Summary> {
    Ok(ParsedLogs::read(logs, config)?.summarize(opts))
}

/// Lines of a pattern, and where to go on after them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shown {
    pub text: String,
    /// How many lines the text has of the pattern, with a whole stack trace as one.
    pub lines: usize,
    /// The place of the last of them, if the pattern has more after it: what to set
    /// [`Config::examples_after`] to for the next ones. It is only known if more lines were kept
    /// than are shown.
    pub next: Option<String>,
}

impl Shown {
    /// The first `count` examples of the cluster, below `head`.
    pub(crate) fn of(head: String, c: &Cluster, count: usize, names: Option<&Names>) -> Self {
        let shown = c.with_examples(count);
        let mut text = head;
        match names {
            Some(names) => names.write_examples(&mut text, &shown),
            None => write_raw(&mut text, &shown.examples),
        }
        let last = count.checked_sub(1).filter(|_| c.examples.len() > count);
        let next = last.and_then(|last| {
            let line = c.places.lines.get(last)?;
            Some(match names {
                Some(names) => format!("{}:{line}", names.path(*c.places.examples.get(last)?)),
                None => line.to_string(),
            })
        });
        Shown {
            text,
            lines: shown.examples.len(),
            next,
        }
    }
}

/// Logs that were parsed. They can be summarized, and the lines of their patterns shown, without
/// reading them again.
pub struct ParsedLogs {
    clusters: Vec<Cluster>,
    about: About,
    max_examples: usize,
}

/// What a summary needs to know of the logs apart from their patterns.
struct About {
    names: Option<Names>,
    notes: Vec<String>,
    total_bytes: u64,
}

impl About {
    fn of(blocks: &Blocks) -> Self {
        About {
            names: Names::of(blocks.logs()),
            notes: blocks.logs().notes(),
            total_bytes: blocks.total_bytes(),
        }
    }
}

impl ParsedLogs {
    /// Parse the logs, which are never loaded into memory. `config.max_examples` is the most
    /// lines that [`examples`](Self::examples) can give.
    pub fn read<'a>(logs: impl Into<Logs<'a>>, config: &Config) -> io::Result<Self> {
        let mut blocks = Blocks::new(logs, config.chunk_lines);
        let (clusters, notes) = parse_noted(&mut blocks, config)?;
        let mut about = About::of(&blocks);
        about.notes.extend(notes);
        about.notes.extend(config.filter.note());
        Ok(ParsedLogs {
            about,
            clusters,
            max_examples: config.max_examples,
        })
    }

    /// The most lines of a pattern that were kept.
    pub fn max_examples(&self) -> usize {
        self.max_examples
    }

    /// Roughly how much memory this takes, in bytes.
    pub fn memory(&self) -> usize {
        self.clusters.iter().map(Cluster::memory).sum()
    }

    pub fn summarize(&self, opts: &SummaryOptions) -> Summary {
        summarize_blocks(&self.about, &self.clusters, None, opts)
    }

    /// Raw lines of one pattern, `count` of them at most and no more than were kept. `None` if
    /// no pattern has that id.
    pub fn examples(&self, id: &str, count: usize) -> Option<Shown> {
        let c = self.clusters.iter().find(|c| c.id() == id)?;
        let names = self.about.names.as_ref();
        let mut head = format!("[{id}] {}x  {}\n", c.count, c.template_string());
        write_location(&mut head, c.location());
        match names {
            Some(names) => head.push_str(&format!(
                "first seen at line {} of {}\n{}\n\n",
                c.first_line,
                names.pattern(c).first,
                names.render_counts(c)
            )),
            None => head.push_str(&format!("first seen at line {}\n\n", c.first_line)),
        }
        Some(Shown::of(head, c, count, names))
    }
}

/// Parse a log and summarize it, with the times at which each pattern was written.
/// The log is the raw bytes of a file, which may be larger than memory, as for
/// [`parse_reader`](crate::parse_reader).
///
/// Fails if the log has no timestamps that can be read. If there are several logs, one of them
/// must have some.
pub fn summarize_with_times<'a>(
    logs: impl Into<Logs<'a>>,
    config: &Config,
    opts: &SummaryOptions,
) -> Result<Summary, LogError> {
    let mut blocks = Blocks::new(logs, config.chunk_lines);
    let samples = read_samples(&mut blocks)?;
    let mut timeline = Timeline::read(&mut blocks, &samples)?;
    timeline.limit(&config.filter)?;
    let buckets = timeline.buckets();
    let slots = Slots::buckets(&buckets);
    let clusters = parse_timed(&mut blocks, &samples, config, &timeline, &slots)?;
    let log_times = LogTimes {
        first: timeline.format(timeline.first),
        last: timeline.format(timeline.last),
        counts_from: timeline.format(buckets.start),
        counts_seconds: buckets.width / SECOND,
    };
    let times = Some((log_times, &timeline));
    let mut about = About::of(&blocks);
    about.notes.extend(config.filter.note());
    Ok(summarize_blocks(&about, &clusters, times, opts))
}

fn summarize_blocks(
    about: &About,
    clusters: &[Cluster],
    times: Option<(LogTimes, &Timeline)>,
    opts: &SummaryOptions,
) -> Summary {
    let names = about.names.as_ref();
    let total: u64 = clusters.iter().map(|c| c.lines).sum();
    let patterns = clusters
        .iter()
        .map(|c| Pattern {
            times: times
                .as_ref()
                .zip(c.tally.as_ref())
                .map(|((_, timeline), t)| PatternTimes {
                    first: timeline.format(t.first),
                    last: timeline.format(t.last),
                    counts: t.counts(),
                }),
            ..to_pattern(c, total, names)
        })
        .collect();
    let mut notes = about.notes.clone();
    if let Some((_, timeline)) = &times {
        notes.extend(timeline.notes.iter().cloned());
    }
    let source = Source {
        times: times.map(|(log_times, _)| log_times),
        files: names.map(|names| names.files(clusters, opts.max_tokens)),
        notes,
    };
    Summary {
        total_bytes: about.total_bytes,
        ..pick(patterns, total, source, opts)
    }
}

/// What a summary says about the logs it is from.
#[derive(Default)]
struct Source {
    times: Option<LogTimes>,
    files: Option<Files>,
    notes: Vec<String>,
}

/// Order rare patterns so that each part of the log is heard: the first one of every burst, then
/// the second ones, and so on. A program that starts writes many lines only once, and in line order
/// those would take the place of a single odd line later on.
fn spread(mut order: Vec<usize>, patterns: &[Pattern]) -> Vec<usize> {
    // Lines of different files are not near each other, whatever their numbers.
    let file = |i: usize| patterns[i].files.as_ref().map(|f| f.first.as_str());
    order.sort_by_key(|&i| (file(i), patterns[i].first_line));
    let mut place = 0;
    let mut last = 0;
    let mut last_file = None;
    let mut ranked: Vec<(usize, usize)> = Vec::with_capacity(order.len());
    for i in order {
        let line = patterns[i].first_line;
        if file(i) != last_file {
            // The first lines of a log are part of a burst too: a program is starting.
            (last, last_file, place) = (0, file(i), 0);
        }
        place = if line - last <= BURST_GAP {
            place + 1
        } else {
            0
        };
        last = line;
        ranked.push((place, i));
    }
    ranked.sort_by_key(|&(place, i)| (place, patterns[i].count, patterns[i].first_line));
    ranked.into_iter().map(|(_, i)| i).collect()
}

/// Choose the patterns that fit the budget. `patterns` must be sorted like
/// [`crate::Drain::into_clusters`] does.
fn pick(mut patterns: Vec<Pattern>, total: u64, source: Source, opts: &SummaryOptions) -> Summary {
    let Source {
        times,
        files,
        notes,
    } = source;
    let n = patterns.len();
    // A stack trace has many lines, but that doesn't make it common.
    let counts: Vec<u64> = patterns.iter().map(|p| p.count).collect();
    let is_rare = |i: usize| {
        let count = counts[i];
        count == 1 || (count as f64 * 100.0) < opts.rare_percent * total as f64
    };

    let mut by_count: Vec<usize> = (0..n).collect();
    by_count.sort_by(|&a, &b| patterns[b].count.cmp(&patterns[a].count));

    let mut rare_order: Vec<usize> = (0..n).filter(|&i| is_rare(i)).collect();
    rare_order.sort_by_key(|&i| (patterns[i].count, patterns[i].first_line));
    let (rare_errors, other_rare): (Vec<usize>, Vec<usize>) =
        rare_order.into_iter().partition(|&i| patterns[i].flagged);

    // The first pass must skip rare patterns, or they would be listed as frequent and
    // lose their example line.
    let common_order: Vec<usize> = by_count.iter().copied().filter(|&i| !is_rare(i)).collect();
    let common_errors: Vec<usize> = common_order
        .iter()
        .copied()
        .filter(|&i| patterns[i].flagged)
        .collect();

    let looks_bad: Vec<bool> = (patterns.iter())
        .map(|p| !p.flagged && looks_like_trouble(&p.template))
        .collect();
    let (rare_trouble, other_rare): (Vec<usize>, Vec<usize>) =
        other_rare.into_iter().partition(|&i| looks_bad[i]);
    let other_rare = spread(other_rare, &patterns);
    let rare_trouble = spread(rare_trouble, &patterns);
    let common_trouble: Vec<usize> = (common_order.iter().copied())
        .filter(|&i| looks_bad[i])
        .rev()
        .collect();

    // The first line, headings and the note on what was left out.
    let header_cost = tokens(
        if times.is_some() { 330 } else { 200 } + render_files(files.as_ref(), &notes).len(),
    );
    let budget = opts.max_tokens.saturating_sub(header_cost);
    let full_cost: usize = (0..n).map(|i| cost(&patterns[i], is_rare(i))).sum();
    if full_cost > budget {
        for p in &mut patterns {
            std::mem::swap(&mut p.text, &mut p.short_text);
        }
    }
    let mut used = vec![false; n];
    let mut spent = 0;
    let mut frequent_idx = Vec::new();
    let mut rare_idx = Vec::new();

    let share = |part: f64| (budget as f64 * part) as usize;
    for (order, limit) in [
        (&common_order, share(FREQUENT_SHARE)),
        (&rare_errors, share(ERRORS_SHARE)),
        (&rare_trouble, share(TROUBLE_SHARE)),
        (&rare_errors, budget),
        (&common_trouble, share(TROUBLE_SHARE)),
        (&common_errors, budget),
        (&rare_trouble, budget),
        (&common_trouble, budget),
        (&other_rare, budget),
    ] {
        let (rare, common): (Vec<usize>, Vec<usize>) = order.iter().partition(|&&i| is_rare(i));
        for (order, with_example, out) in [
            (rare, true, &mut rare_idx),
            (common, false, &mut frequent_idx),
        ] {
            let cost = |i: usize| cost(&patterns[i], with_example);
            fill(&order, cost, &mut used, out, &mut spent, limit);
        }
    }
    // Without an example, some rare ones may still fit.
    let cost = |i: usize| cost(&patterns[i], false);
    fill(
        &by_count,
        cost,
        &mut used,
        &mut frequent_idx,
        &mut spent,
        budget,
    );

    frequent_idx.sort_by_key(|&i| (Reverse(patterns[i].count), patterns[i].first_line));
    let frequent: Vec<Pattern> = frequent_idx
        .iter()
        .map(|&i| Pattern {
            example: None,
            ..patterns[i].clone()
        })
        .collect();
    let rare: Vec<Pattern> = rare_idx.iter().map(|&i| patterns[i].clone()).collect();
    let shown = frequent.len() + rare.len();

    Summary {
        total_lines: total,
        total_patterns: n,
        frequent,
        rare,
        omitted_patterns: n - shown,
        estimated_tokens: spent + header_cost,
        times,
        files,
        notes,
        total_bytes: 0,
    }
}

/// The title and maybe an example of a rare pattern, for a line of text each.
pub(crate) fn rare_text(c: &Cluster) -> (String, Option<String>) {
    let RareText { title, example } = PatternText::new(c, false).rare;
    (title, example)
}

fn to_pattern(c: &Cluster, total: u64, names: Option<&Names>) -> Pattern {
    let template = c.template_string();
    Pattern {
        id: c.id(),
        flagged: c.flagged,
        percent: if total == 0 {
            0.0
        } else {
            c.lines as f64 * 100.0 / total as f64
        },
        count: c.count,
        first_line: c.first_line,
        files: names.map(|names| names.pattern(c)),
        example: c.examples.first().map(|e| short_example(c, e)),
        template: truncate(&template, max_chars(c)),
        location: c.location().map(str::to_string),
        times: None,
        text: PatternText::new(c, false),
        short_text: PatternText::new(c, true),
    }
}

/// Estimated tokens in a text with this many characters.
pub(crate) fn tokens(chars: usize) -> usize {
    (chars * 2).div_ceil(5)
}

/// A stack trace also has the message of its cause to show.
pub(crate) fn max_chars(c: &Cluster) -> usize {
    if c.trace.is_some() {
        2 * MAX_CHARS
    } else {
        MAX_CHARS
    }
}

/// One line for an example of the pattern.
fn one_line(example: &str) -> Cow<'_, str> {
    let headline = example.contains('\n').then(|| trace::headline(example));
    match headline.flatten() {
        Some(headline) => Cow::Owned(headline),
        None => Cow::Borrowed(example),
    }
}

/// The same, shortened if it is long.
pub(crate) fn short_example(c: &Cluster, example: &str) -> String {
    truncate(&one_line(example), max_chars(c))
}

fn cost(p: &Pattern, with_example: bool) -> usize {
    // Id, count, percent or first line, and padding.
    let mut chars = if with_example {
        let RareText { title, example } = &p.text.rare;
        let place = p.files.as_ref().map_or(0, |f| f.describe_first().len());
        48 + place + title.len() + example.as_ref().map_or(0, |e| e.len() + 12)
    } else {
        let place = p.files.as_ref().map_or(0, |f| f.describe().len() + 2);
        38 + place + p.text.template.len()
    };
    chars += p.location.as_ref().map_or(0, |l| l.len() + 18);
    let mut digits = 0;
    if let Some(t) = &p.times {
        chars += t.first.len() + t.last.len() + 10;
        // Tokenizers don't join more than 3 digits, or a space with a digit.
        digits = (t.counts.iter())
            .map(|n| 1 + n.to_string().len().div_ceil(3))
            .sum();
    }
    tokens(chars) + digits
}

/// Take indices in `order` while their costs fit within `limit`. One that is too big is skipped,
/// so it cannot hide smaller ones after it.
pub(crate) fn fill(
    order: &[usize],
    cost: impl Fn(usize) -> usize,
    used: &mut [bool],
    out: &mut Vec<usize>,
    spent: &mut usize,
    limit: usize,
) {
    for &i in order {
        if used[i] {
            continue;
        }
        let c = cost(i);
        if *spent + c > limit {
            continue;
        }
        used[i] = true;
        *spent += c;
        out.push(i);
    }
}

pub(crate) fn truncate(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => format!("{}…", &s[..idx]),
        None => s.to_string(),
    }
}

/// Group digits with commas: 1234567 -> "1,234,567".
pub fn group_digits(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Plain-text rendering for terminals and for pasting into an AI prompt.
pub fn render_text(s: &Summary) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let shown = s.frequent.len() + s.rare.len();
    let _ = writeln!(
        out,
        "{} lines{} -> {} patterns (showing {}, ~{} tokens)",
        group_digits(s.total_lines),
        match &s.files {
            Some(files) if files.count == 1 => " in 1 file".to_string(),
            Some(files) => format!(" in {} files", group_digits(files.count as u64)),
            None => String::new(),
        },
        s.total_patterns,
        shown,
        s.estimated_tokens
    );
    if let Some(t) = &s.times {
        let _ = writeln!(
            out,
            "Written from {} to {}. After each |: lines per {}, from {}",
            t.first,
            t.last,
            duration(t.counts_seconds),
            short_time(&t.counts_from, t),
        );
    }
    out.push_str(&render_files(s.files.as_ref(), &s.notes));
    let write_times = |out: &mut String, p: &Pattern| {
        let (Some(log), Some(t)) = (&s.times, &p.times) else {
            return;
        };
        let (first, last) = (short_time(&t.first, log), short_time(&t.last, log));
        let _ = if first == last {
            writeln!(out, "      at {first}")
        } else {
            let counts: Vec<String> = t.counts.iter().map(u64::to_string).collect();
            writeln!(out, "      {first} to {last} | {}", counts.join(" "))
        };
    };

    if !s.frequent.is_empty() {
        let _ = writeln!(out, "\nMost frequent:");
        for p in &s.frequent {
            let _ = writeln!(
                out,
                "  [{}] {:>11}x {:>5.1}%  {}{}{}",
                p.id,
                group_digits(p.count),
                p.percent,
                (p.files.as_ref()).map_or(String::new(), |f| f.describe() + "  "),
                if p.flagged { "!! " } else { "" },
                p.text.template
            );
            write_location(&mut out, p.location.as_deref());
            write_times(&mut out, p);
        }
    }

    if !s.rare.is_empty() {
        let _ = writeln!(out, "\nRare (possible anomalies):");
        for p in &s.rare {
            let _ = writeln!(
                out,
                "  [{}] {:>11}x  first at line {}{}  {}{}",
                p.id,
                group_digits(p.count),
                group_digits(p.first_line as u64),
                (p.files.as_ref()).map_or(String::new(), PatternFiles::describe_first),
                if p.flagged { "!! " } else { "" },
                p.text.rare.title
            );
            write_location(&mut out, p.location.as_deref());
            write_times(&mut out, p);
            if let Some(ex) = &p.text.rare.example {
                let _ = writeln!(out, "      e.g. {ex}");
            }
        }
    }

    if s.omitted_patterns > 0 {
        let _ = writeln!(
            out,
            "\n({} more patterns omitted to fit the token budget; raise --max-tokens to see them)",
            s.omitted_patterns
        );
    }
    out
}

pub(crate) fn write_location(out: &mut String, location: Option<&str>) {
    if let Some(location) = location {
        out.push_str(&format!("      caused at {location}\n"));
    }
}

/// Leave out what the first line of the output already says: the time zone, and the date if the
/// whole log has the same one.
fn short_time(time: &str, log: &LogTimes) -> String {
    let date = |t: &str| t.rsplit_once(' ').map(|(date, _)| date.to_string());
    let clock = time.rsplit(' ').next().unwrap_or_default();
    let clock = clock.get(..8).unwrap_or(clock);
    match date(time) {
        Some(d) if date(&log.first) != date(&log.last) => format!("{d} {clock}"),
        _ => clock.to_string(),
    }
}

/// `90` seconds -> `1m 30s`. Only the two largest units are shown.
pub(crate) fn duration(seconds: i64) -> String {
    let parts = [
        (seconds / 86_400, "d"),
        (seconds / 3_600 % 24, "h"),
        (seconds / 60 % 60, "m"),
        (seconds % 60, "s"),
    ];
    let first = parts.iter().position(|(n, _)| *n > 0).unwrap_or(3);
    let shown: Vec<String> = parts[first..]
        .iter()
        .take(2)
        .filter(|(n, _)| *n > 0)
        .map(|(n, unit)| format!("{n}{unit}"))
        .collect();
    if shown.is_empty() {
        return "0s".into();
    }
    shown.join(" ")
}

/// Accept pattern ids the way `render_text` prints them: `[3FA2C91B]` -> `3fa2c91b`.
pub fn normalize_id(id: &str) -> String {
    id.trim_matches(|c: char| c == '[' || c == ']')
        .to_ascii_lowercase()
}

/// Plain-text rendering of one pattern and its raw example lines.
pub fn render_examples(c: &Cluster) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(out, "[{}] {}x  {}", c.id(), c.count, c.template_string());
    write_location(&mut out, c.location());
    let _ = writeln!(out, "first seen at line {}\n", c.first_line);
    write_raw(&mut out, &c.examples);
    out
}

/// Raw example lines of one pattern, or `None` if no pattern has that id. `config.max_examples` is
/// the number of lines.
pub fn examples<'a>(
    logs: impl Into<Logs<'a>>,
    id: &str,
    config: &Config,
) -> io::Result<Option<String>> {
    let shown = ParsedLogs::read(logs, config)?.examples(id, config.max_examples);
    Ok(shown.map(|shown| shown.text))
}

/// Lines to print of one stack trace. The end is often the server that called the program.
const MAX_TRACE_LINES: usize = 60;

pub(crate) fn write_raw(out: &mut String, examples: &[String]) {
    for (i, example) in examples.iter().enumerate() {
        let lines = example.lines().count();
        if i > 0 && lines > 1 {
            out.push('\n');
        }
        for line in example.lines().take(MAX_TRACE_LINES) {
            out.push_str(&format!("  {line}\n"));
        }
        if lines > MAX_TRACE_LINES {
            let more = lines - MAX_TRACE_LINES;
            out.push_str(&format!("  ({more} more lines of this stack trace)\n"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drain::{parse, Config};
    use crate::filter::{Filter, Level};
    use std::io::Cursor;

    #[test]
    fn trouble_is_recognized_by_whole_words() {
        for text in [
            "No space left on device",
            "java[4321]: segfault at 0",
            "[WARN] disk is slow",
            "Can't save in background",
        ] {
            assert!(looks_like_trouble(text), "{text}");
        }
        for text in [
            "debug mode is on",
            "default route set",
            "skill level 3",
            "user logged in",
        ] {
            assert!(!looks_like_trouble(text), "{text}");
        }
    }

    /// A log in which more errors always occur than fit, and many lines occur once.
    #[test]
    fn a_burst_of_rare_lines_does_not_hide_a_single_one() {
        // Words without digits, so that every line is a pattern of its own.
        let word = |i: usize| -> String {
            [i / 26, i % 26]
                .map(|n| (b'a' + n as u8) as char)
                .iter()
                .collect()
        };
        let mut text = String::new();
        for i in 0..200 {
            let (a, b) = (word(i), word(i + 300));
            text.push_str(&format!("{a}{b} {b}{a} module {a} ready\n"));
        }
        for i in 0..2000 {
            text.push_str(&format!("request {i} served\n"));
            if i == 1500 {
                text.push_str("nobody expects the purple giraffe\n");
            }
        }
        let options = SummaryOptions {
            max_tokens: 1000,
            ..Default::default()
        };
        let summary = summarize(&crate::parse(&text, &Config::default()), &options);
        assert!(summary.omitted_patterns > 0);
        assert!(summary.rare.iter().any(|p| p.template.contains("giraffe")));
    }

    #[test]
    fn trouble_is_shown_in_a_very_varied_log() {
        let mut text = String::new();
        for (i, a) in "abcdefghijklmnopqrstuvwxyz".chars().enumerate() {
            for b in "bcdfghklmnprstvwxz".chars() {
                let name = format!("{a}{b}{a}{b}");
                text.push_str(&format!("INFO {name} {b}{a} loaded {a}{b} {b}{b}{a}\n"));
                if i < 12 {
                    let line = format!("ERROR {name} {b}{a} refused {a}{b} {b}{b}{a}\n");
                    text.push_str(&line.repeat(3));
                }
            }
        }
        text.push_str("INFO kernel: No space left on device\n");
        let clusters = crate::parse(&text, &Config::default());
        let s = summarize(&clusters, &SummaryOptions::default());
        assert!(s.omitted_patterns > 100);
        assert!(s.estimated_tokens <= 3_400);
        let shown = render_text(&s);
        assert!(shown.contains("No space left on device"), "{shown}");
        assert!(shown.contains(" refused "), "{shown}");
    }

    #[test]
    fn rare_errors_survive_a_tiny_budget() {
        let mut text = String::new();
        for i in 0..2_000 {
            text.push_str(&format!("t INFO GET /users/{i} 200 {}ms\n", i % 50));
            text.push_str(&format!("t INFO job {i} completed\n"));
            text.push_str(&format!("t DEBUG cache hit key={i}\n"));
        }
        text.push_str("t FATAL worker panic: index out of range at src/handler.rs:88\n");

        let clusters = parse(&text, &Config::default());
        let s = summarize(
            &clusters,
            &SummaryOptions {
                max_tokens: 250,
                ..Default::default()
            },
        );

        assert_eq!(s.total_lines, 6_001);
        assert_eq!(s.rare.len(), 1);
        assert!(s.rare[0].flagged);
        assert!(s.rare[0]
            .example
            .as_deref()
            .unwrap()
            .contains("handler.rs:88"));
        assert!(s.estimated_tokens <= 250);
    }

    /// 2,000 routine lines, one very long ERROR line, then one short FATAL line.
    fn log_with_long_error() -> String {
        let mut text = "t INFO heartbeat ok\n".repeat(2_000);
        text.push_str("t ERROR query failed:");
        for _ in 0..2_000 {
            text.push_str(" column");
        }
        text.push_str("\nt FATAL worker panic: index out of range\n");
        text
    }

    #[test]
    fn long_rare_line_does_not_hide_later_errors() {
        let clusters = parse(&log_with_long_error(), &Config::default());
        for max_tokens in [270, 3_400] {
            let s = summarize(
                &clusters,
                &SummaryOptions {
                    max_tokens,
                    ..Default::default()
                },
            );

            assert_eq!(s.frequent.len(), 1, "max_tokens={max_tokens}");
            assert_eq!(s.rare.len(), 2, "max_tokens={max_tokens}");
            assert!(s.rare[0].template.ends_with('…'));
            assert!(s.rare[1].template.contains("FATAL"));
            assert!(s.rare[1].example.is_some());
            assert_eq!(s.omitted_patterns, 0);
            assert!(s.estimated_tokens <= max_tokens);
        }
    }

    #[test]
    fn a_single_line_is_printed_once_and_is_rare_in_a_small_log_too() {
        let text = "INFO job 1 done\n".repeat(20) + "INFO disk /dev/sda1 is 91% full\n";
        let s = summarize(
            &parse(&text, &Config::default()),
            &SummaryOptions::default(),
        );
        assert_eq!((s.frequent.len(), s.rare.len()), (1, 1));
        let out = render_text(&s);
        assert!(out.contains("INFO disk /dev/sda1 is 91% full"), "{out}");
        assert!(!out.contains("e.g."), "{out}");
    }

    #[test]
    fn a_trace_without_a_message_says_so() {
        let text = "INFO up\n\n    at main (/app/a.js:1:2)\n    at run (/app/a.js:3:4)\n";
        let text = render_text(&summarize(
            &parse(text, &Config::default()),
            &SummaryOptions::default(),
        ));
        assert!(
            text.contains(
                "!! (stack trace without a message)\n      caused at main (/app/a.js:1:2)"
            ),
            "{text}"
        );
    }

    #[test]
    fn frequent_errors_come_before_rare_routine_lines() {
        let mut text = "INFO heartbeat ok\n".repeat(5_000);
        text += &"ERROR payment service unreachable\n".repeat(50);
        for word in ["alpha", "beta", "gamma", "delta", "omega", "sigma"] {
            text += &format!("INFO {word} loaded its {word} plugins from the {word} directory\n");
        }
        let s = summarize(
            &parse(&text, &Config::default()),
            &SummaryOptions {
                max_tokens: 150,
                ..Default::default()
            },
        );
        assert!(s.omitted_patterns > 0);
        assert!(s.frequent.iter().any(|p| p.flagged), "{s:?}");
    }

    #[test]
    fn ids_are_accepted_as_printed() {
        assert_eq!(normalize_id("[3FA2C91B]"), "3fa2c91b");
        assert_eq!(normalize_id("3fa2c91b"), "3fa2c91b");
    }

    #[test]
    fn examples_are_rendered_raw() {
        let clusters = parse("INFO job 1 done\nINFO job 2 done\n", &Config::default());
        let id = clusters[0].id();
        assert_eq!(
            render_examples(&clusters[0]),
            format!("[{id}] 2x  INFO job <NUM> done\nfirst seen at line 1\n\n  INFO job 1 done\n  INFO job 2 done\n")
        );
    }

    #[test]
    fn severity_is_found_anywhere_in_any_case() {
        for word in ERROR_WORDS {
            for text in [
                word.to_string(),
                format!("é{}s", word.to_uppercase()),
                format!("x {word}"),
            ] {
                let found = Severity::of(&text);
                assert!(found.flagged && !found.warning, "{text}");
            }
            assert!(!Severity::of(&word[..word.len() - 1]).flagged);
        }
        let both = Severity::of("[Warning] retry FAILED");
        assert!(both.flagged && both.warning);
        let none = Severity::of("INFO all good");
        assert!(!none.flagged && !none.warning);
    }

    #[test]
    fn counts_of_zero_settings_and_other_words_are_not_errors() {
        for text in [
            "INFO job finished errors=0 failed=0 timeout=30s",
            "INFO failover standby is healthy, no error found",
            "sync finished, 0 errors, 0 failed",
            "failover-controller heartbeat ok",
            "INFO fail-safe mode is off, error_count=0",
            "No errors. A nonfatal notice, onerror handler set",
        ] {
            assert!(!looks_like_error(text), "{text}");
        }
        for text in [
            "sync finished, 3 errors",
            "sync finished, 10 errors, 0 failed",
            "INFO job finished errors=0 failed=2",
            "INFO error_rate=0.5",
            "failover failed",
            "connect ECONNREFUSED 10.0.0.1:5432",
            "java.io.IOException: closed",
            "caught SocketTimeoutException",
            "sql_error 1045",
            "Error: 0 bytes read",
            "query timeout",
        ] {
            assert!(looks_like_error(text), "{text}");
        }
    }

    #[test]
    fn levels_without_an_error_word_are_errors() {
        for text in [
            "CRIT disk /dev/sda1 100% full",
            "ERR db connection closed",
            "2026-12-04 14:02:11 [ERR] db connection closed",
            "SEVERE: node evicted",
            "E/AndroidRuntime( 1234): process died",
            "12-04 14:02:11.000 F/libc( 1234): signal 11",
            "<EMERG> system is unusable",
            "ALERT disk is full",
        ] {
            assert!(looks_like_error(text), "{text}");
        }
        for text in [
            "alert rule evaluated, severe weather, err=nil",
            "ERRNO 2, CRITERIA met, ALERTS sent",
            "read /mnt/E/data, A/B test",
        ] {
            assert!(!looks_like_error(text), "{text}");
        }
    }

    #[test]
    fn lines_with_a_count_of_zero_are_a_pattern_of_their_own() {
        let mut text = String::new();
        for i in 0..20 {
            text += &format!(
                "INFO sync {i} finished, {} errors, failed={}\n",
                i % 2,
                i % 2
            );
        }
        let clusters = parse(&text, &Config::default());
        let s = summarize(&clusters, &SummaryOptions::default());
        let all: Vec<&Pattern> = s.frequent.iter().chain(&s.rare).collect();
        assert_eq!(all.len(), 2, "{all:?}");
        assert_eq!(all[0].template, all[1].template);
        assert_ne!(all[0].id, all[1].id);
        assert_ne!(all[0].flagged, all[1].flagged);
        assert_eq!((all[0].count, all[1].count), (10, 10));
    }

    #[test]
    fn digits_are_grouped() {
        assert_eq!(group_digits(0), "0");
        assert_eq!(group_digits(999), "999");
        assert_eq!(group_digits(1_234_567), "1,234,567");
    }

    #[test]
    fn durations_have_at_most_two_units() {
        for (seconds, expected) in [
            (0, "0s"),
            (90, "1m 30s"),
            (600, "10m"),
            (3_605, "1h"),
            (90_061, "1d 1h"),
        ] {
            assert_eq!(duration(seconds), expected);
        }
    }

    /// 12 hours of routine lines, with a burst of timeouts and one panic.
    fn log_with_times() -> String {
        let mut text = String::new();
        for minute in 0..720 {
            let time = format!("2026-12-04 {:02}:{:02}", 8 + minute / 60, minute % 60);
            text.push_str(&format!("{time}:01,500 INFO job {minute} done\n"));
            if (300..310).contains(&minute) {
                text.push_str(&format!("{time}:07,047 ERROR query timeout after 5s\n"));
            }
            if minute == 305 {
                text.push_str(&format!("{time}:09,000 FATAL worker panic\n  at main.rs\n"));
            }
        }
        text
    }

    #[test]
    fn times_show_when_each_pattern_was_written() {
        let s = summarize_with_times(
            Cursor::new(log_with_times()),
            &Config::default(),
            &SummaryOptions::default(),
        )
        .unwrap();
        let log = s.times.as_ref().unwrap();
        assert_eq!(log.first, "2026-12-04 08:00:01");
        assert_eq!(log.last, "2026-12-04 19:59:01");
        assert_eq!(log.counts_from, "2026-12-04 08:00:00");
        assert_eq!(log.counts_seconds, 3_600);

        let text = render_text(&s);
        for expected in [
            "19:59:01. After each |: lines per 1h, from 08:00:00\n",
            "INFO job <NUM> done\n      08:00:01 to 19:59:01 | 60 60 60 60 60 60 60 60 60 60 60 60\n",
            "timeout after <NUM>\n      13:00:07 to 13:09:07 | 0 0 0 0 0 10 0 0 0 0 0 0\n",
            "FATAL worker panic\n      at 13:05:09\n",
            // A line without a time belongs to the one above.
            "at main.rs\n      at 13:05:09\n",
        ] {
            assert!(text.contains(expected), "{expected:?} not in\n{text}");
        }
    }

    #[test]
    fn times_change_neither_the_patterns_nor_the_plain_summary() {
        let text = log_with_times();
        let config = Config {
            chunk_lines: 100,
            ..Config::default()
        };
        let opts = SummaryOptions::default();
        let plain = summarize(&crate::parse(&text, &config), &opts);
        let timed = summarize_with_times(Cursor::new(&text), &config, &opts).unwrap();
        assert!(!serde_json::to_string(&plain).unwrap().contains("times"));

        let describe = |s: &Summary| {
            let patterns = s.frequent.iter().chain(&s.rare);
            let mut all: Vec<_> = patterns
                .map(|p| (p.id.clone(), p.count, p.first_line))
                .collect();
            all.sort();
            all
        };
        assert_eq!(describe(&plain), describe(&timed));
        for p in timed.frequent.iter().chain(&timed.rare) {
            let counts = &p.times.as_ref().unwrap().counts;
            assert_eq!(counts.iter().sum::<u64>(), p.count);
        }
    }

    #[test]
    fn times_survive_merging_the_variants_of_a_short_message() {
        // More kinds of `link <word>` than are kept apart, found one by one and in other chunks.
        let words = "up down idle busy lost gone slow fast open shut".split(' ');
        let text: String = words
            .cycle()
            .take(40)
            .enumerate()
            .map(|(i, word)| format!("2026-12-04 08:{i:02}:00 INFO link {word}\n"))
            .collect();
        for chunk_lines in [7, 1_000] {
            let config = Config {
                chunk_lines,
                ..Config::default()
            };
            let s = summarize_with_times(Cursor::new(&text), &config, &SummaryOptions::default())
                .unwrap();
            assert_eq!(s.total_patterns, 1);
            let p = &s.frequent[0];
            let times = p.times.as_ref().unwrap();
            assert_eq!((p.count, times.counts.iter().sum::<u64>()), (40, 40));
            assert_eq!(times.first, "2026-12-04 08:00:00");
            assert_eq!(times.last, "2026-12-04 08:39:00");
        }
    }

    #[test]
    fn a_single_json_line_behind_a_prefix_keeps_its_template() {
        let line = r#"web_1  | {"level":"error","msg":"disk full","id":7}"#;
        let text = render_text(&summarize(
            &crate::parse(line, &Config::default()),
            &SummaryOptions::default(),
        ));
        assert!(text.contains("error disk full\n"), "{text}");
        assert!(text.contains(&format!("e.g. {line}")), "{text}");
    }

    #[test]
    fn long_headers_are_shortened() {
        let mut text = String::new();
        for i in 10..60 {
            let time = format!("2005.06.03 R02-M1-N{i} 2005-06-03-15.42.{i}.363779 R02-M1-N{i}");
            text.push_str(&format!(
                "- 11178385{i} {time} INFO job {i} done in 5 7 9 2 ms\n"
            ));
            if i == 40 {
                text.push_str(&format!(
                    "- 11178385{i} {time} FATAL parity error 1 2 3 4\n"
                ));
            }
        }
        let summary = |text: &str| {
            let clusters = crate::parse(text, &Config::default());
            summarize(&clusters, &SummaryOptions::default())
        };
        let s = summary(&text);
        assert!(s.frequent[0].template.starts_with("- <NUM> <NUM> <ID>"));
        let printed = render_text(&s);
        for expected in [
            // Numbers in the message stay.
            "  - … INFO job <NUM> done in <NUM> <NUM> <NUM> <NUM> ms\n",
            "!! - 1117838540 2005.06.03 R02-M1-N40 … FATAL parity error 1 2 3 4\n",
        ] {
            assert!(printed.contains(expected), "{expected:?} not in\n{printed}");
        }

        // Usual headers are printed in full.
        let short = "2026-12-04 14:02:11,123 web1 FATAL parity error";
        assert!(render_text(&summary(short)).contains(short));
    }

    #[test]
    fn truncate_is_char_safe() {
        assert_eq!(truncate("héllo", 2), "hé…");
        assert_eq!(truncate("hi", 5), "hi");
    }

    #[test]
    fn a_crash_is_shown_with_its_location() {
        let mut text = "12:00:00 INFO heartbeat ok\n".repeat(5_000);
        for i in 0..2 {
            text += &format!("12:00:01 ERROR job {i} died\n");
            text += "Traceback (most recent call last):\n  File \"/app/job.py\", line 9, in run\n";
            text += &format!("    work()\nValueError: bad id {i}\n");
        }
        let opts = SummaryOptions::default();
        let clusters = parse(&text, &Config::default());
        let s = summarize(&clusters, &opts);
        assert_eq!((s.total_lines, s.total_patterns), (5_010, 2));
        let id = &s.rare[0].id;
        let out = render_text(&s);
        let expected = format!(
            "  [{id}]           2x  first at line 5,001  !! <NUM>:<NUM>:<NUM> ERROR job <NUM> died ValueError: bad id <NUM>\n\
             \x20     caused at run (/app/job.py:9)\n\
             \x20     e.g. 12:00:01 ERROR job 0 died ValueError: bad id 0\n"
        );
        assert!(out.contains(&expected), "{out}");

        let crash = clusters.iter().find(|c| c.flagged).unwrap();
        let shown = render_examples(crash);
        assert!(shown.contains("\n      caused at run (/app/job.py:9)\nfirst seen at line 5001\n\n  12:00:01 ERROR job 0 died\n  Traceback (most"), "{shown}");
        assert!(
            shown.contains("  ValueError: bad id 0\n\n  12:00:01 ERROR job 1 died\n"),
            "{shown}"
        );

        let timed = summarize_with_times(Cursor::new(&text), &Config::default(), &opts).unwrap();
        assert_eq!(timed.total_lines, 5_010);
        let times = timed.rare[0].times.as_ref().unwrap();
        assert_eq!(
            (times.first.as_str(), times.counts.iter().sum::<u64>()),
            ("12:00:01", 2)
        );
    }

    fn logs(files: &[(&str, String)]) -> Logs<'static> {
        let mut logs = Logs::default();
        for (name, text) in files {
            logs.add_reader(*name, Cursor::new(text.clone().into_bytes()))
                .unwrap();
        }
        logs
    }

    #[test]
    fn a_burst_in_one_file_does_not_hide_a_line_in_another() {
        let word = |i: usize| -> String {
            let letters = [i / 26, i % 26].map(|n| char::from(b'a' + n as u8));
            letters.iter().collect()
        };
        let mut burst = String::new();
        let mut quiet = String::new();
        for i in 0..200 {
            let (a, b) = (word(i), word(i + 300));
            burst.push_str(&format!("{a}{b} {b}{a} module {a} ready\n"));
            quiet.push_str(&format!("request {i} served\n"));
            if i == 100 {
                quiet.push_str("nobody expects the purple giraffe\n");
            }
        }
        let options = SummaryOptions {
            max_tokens: 1000,
            ..Default::default()
        };
        let logs = logs(&[("a.log", burst), ("b.log", quiet)]);
        let summary = summarize_logs(logs, &Config::default(), &options).unwrap();
        assert!(summary.omitted_patterns > 0);
        assert!(summary.rare.iter().any(|p| p.template.contains("giraffe")));
    }

    #[test]
    fn a_log_in_several_files_has_the_same_patterns_as_in_one() {
        let text = log_with_times();
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        // Out of order, and the last line has no line break.
        let parts = [&lines[500..], &lines[..200], &lines[200..500]].map(|part| part.concat());
        let [c, a, b] = parts;
        let parts = [
            ("logs/3.log", c.trim_end().to_string()),
            ("logs/1.log", a),
            ("logs/2.log", b),
        ];
        let (config, opts) = (Config::default(), SummaryOptions::default());
        let describe = |s: &Summary| {
            let patterns = s.frequent.iter().chain(&s.rare);
            let mut all: Vec<_> = patterns
                .map(|p| {
                    let counts = p.times.as_ref().map(|t| t.counts.clone());
                    (p.id.clone(), p.count, p.example.clone(), counts)
                })
                .collect();
            all.sort();
            all
        };

        let whole = summarize_logs(Cursor::new(&text), &config, &opts).unwrap();
        assert!(whole.files.is_none());
        let split = summarize_logs(logs(&parts), &config, &opts).unwrap();
        assert_eq!(describe(&split), describe(&whole));
        let whole = summarize_with_times(Cursor::new(&text), &config, &opts).unwrap();
        let split = summarize_with_times(logs(&parts), &config, &opts).unwrap();
        assert_eq!(describe(&split), describe(&whole));

        let files = split.files.as_ref().unwrap();
        let list: Vec<(&str, u64)> = (files.list.iter())
            .map(|f| (f.path.as_str(), f.lines))
            .collect();
        let last = split.total_lines - 500;
        assert_eq!(
            list,
            [
                ("logs/1.log", 200),
                ("logs/2.log", 300),
                ("logs/3.log", last)
            ]
        );
    }

    #[test]
    fn patterns_say_which_files_they_are_in() {
        let job = |name: &str, n: usize| -> String {
            (0..n)
                .map(|i| format!("2026-12-04 08:00:{:02} INFO {name} job {i} done\n", i % 60))
                .collect()
        };
        let json = r#"{"level":"error","msg":"disk full"}"#;
        let files = [
            ("logs/api.log", job("api", 2_000) + json),
            (
                "logs/old/web.log",
                "2026-12-03 08:00:00 FATAL worker panic\n".to_string() + json,
            ),
        ];
        let config = Config::default();
        let s = summarize_logs(logs(&files), &config, &SummaryOptions::default()).unwrap();
        let text = render_text(&s);
        for expected in [
            "2,003 lines in 2 files -> 3 patterns",
            "\nFiles in logs/:\n            2 lines  old/web.log\n        2,001 lines  api.log\n",
            "%  in api.log  <HEX>",
            "first at line 1 of old/web.log  !! 2026-12-03 08:00:00 FATAL worker panic\n",
            // The files have different headers, but JSON lines don't have one.
            "2x  first at line 2 of old/web.log, in 2 files  !! error disk full\n",
        ] {
            assert!(text.contains(expected), "{expected:?} not in\n{text}");
        }

        let disk_full = s.rare.iter().find(|p| p.count == 2).unwrap();
        let shown = examples(logs(&files), &disk_full.id, &config).unwrap();
        assert_eq!(
            shown.unwrap(),
            format!(
                "[{}] 2x  error disk full\nfirst seen at line 2 of logs/old/web.log\n\
                 in 2 files: logs/old/web.log 1x, logs/api.log 1x\n\n\
                 logs/old/web.log:\n  {json}\nlogs/api.log:\n  {json}\n",
                disk_full.id
            )
        );
    }

    #[test]
    fn a_long_list_of_files_stays_small() {
        let files: Vec<(String, String)> = (0..300)
            .map(|i| (format!("logs/{i}.log"), "INFO up\n".repeat(i + 1)))
            .collect();
        let files: Vec<(&str, String)> = (files.iter())
            .map(|(name, text)| (name.as_str(), text.clone()))
            .collect();
        let opts = SummaryOptions {
            max_tokens: 600,
            ..Default::default()
        };
        let s = summarize_logs(logs(&files), &Config::default(), &opts).unwrap();
        let list = &s.files.as_ref().unwrap().list;
        assert!((2..10).contains(&list.len()));
        assert_eq!(list.last().unwrap().path, "logs/299.log"); // it has the most lines
        assert!(s.estimated_tokens <= 600);
        let text = render_text(&s);
        let others = format!("lines  in {} other files\n", 300 - list.len());
        assert!(text.contains(&others), "{text}");
    }

    #[test]
    fn a_parsed_log_gives_the_same_summary_and_lines_as_reading_it_again() {
        let job = |name: &str, n: usize| -> String {
            (0..n)
                .map(|i| format!("2026-12-04 08:00:{:02} INFO {name} job {i} done\n", i % 60))
                .collect()
        };
        let files = [
            ("logs/api.log", job("api", 2_000) + "ERROR disk full\n"),
            ("logs/web.log", job("web", 1_200) + "ERROR disk full\n"),
        ];
        let config = |max_examples| Config {
            chunk_lines: 500,
            max_examples,
            ..Config::default()
        };
        let parsed = ParsedLogs::read(logs(&files), &config(10)).unwrap();
        assert_eq!(parsed.max_examples(), 10);

        let opts = SummaryOptions::default();
        let again = summarize_logs(logs(&files), &config(3), &opts).unwrap();
        let json = |summary: &Summary| serde_json::to_string(summary).unwrap();
        assert_eq!(json(&parsed.summarize(&opts)), json(&again));

        let ids = again.frequent.iter().chain(&again.rare).map(|p| &p.id);
        for id in ids {
            for count in [1, 3] {
                let again = examples(logs(&files), id, &config(count)).unwrap();
                let shown = parsed.examples(id, count).map(|shown| shown.text);
                assert_eq!(shown, again, "{count} of {id}");
            }
        }
        assert_eq!(parsed.examples("00000000", 3), None);
    }

    #[test]
    fn pages_of_a_pattern_follow_each_other_and_leave_nothing_out() {
        let text = |day: usize| -> String {
            (0..40)
                .map(|i| {
                    format!(
                        "2026-12-0{day} 08:{i:02}:00 INFO job {i} done\n\
                         2026-12-0{day} 08:{i:02}:30 WARN queue is slow\n"
                    )
                })
                .collect()
        };
        let files = [("logs/api.log", text(4)), ("logs/web.log", text(5))];
        // Blocks of a few lines, so that the lines of a page come from several of them.
        let config = |after: Option<String>| Config {
            chunk_lines: 7,
            max_examples: 6,
            examples_after: after,
            ..Config::default()
        };
        let summary = summarize_logs(logs(&files), &config(None), &SummaryOptions::default());
        let patterns = summary.unwrap().frequent;
        let id = &patterns
            .iter()
            .find(|p| p.template.contains("job"))
            .unwrap()
            .id;

        let mut found = Vec::new();
        let mut after = None;
        let mut pages = 0;
        loop {
            let parsed = ParsedLogs::read(logs(&files), &config(after)).unwrap();
            let shown = parsed.examples(id, 5).unwrap();
            let lines = shown.text.lines().filter(|line| line.starts_with("  2026"));
            found.extend(lines.map(|line| line.trim().to_string()));
            pages += 1;
            after = shown.next;
            if after.is_none() {
                break;
            }
        }
        let jobs = |(_, text): &(&str, String)| -> Vec<String> {
            let lines = text.lines().filter(|line| line.contains("job"));
            lines.map(str::to_string).collect()
        };
        let expected: Vec<String> = files.iter().flat_map(jobs).collect();
        assert_eq!(found, expected);
        assert_eq!(pages, 16);
    }

    #[test]
    fn the_place_to_go_on_from_is_a_line_and_its_file_if_there_are_several() {
        let text: String = (0..9).map(|i| format!("INFO job {i} done\n")).collect();
        let config = |after: Option<&str>| Config {
            max_examples: 4,
            examples_after: after.map(str::to_string),
            ..Config::default()
        };
        let show = |logs: Logs<'static>, after: Option<&str>| {
            let parsed = ParsedLogs::read(logs, &config(after))?;
            let id = parsed.summarize(&SummaryOptions::default()).frequent[0]
                .id
                .clone();
            Ok::<_, io::Error>(parsed.examples(&id, 3).unwrap())
        };
        let one = || Logs::from(Cursor::new(text.clone().into_bytes()));
        assert_eq!(show(one(), None).unwrap().next.as_deref(), Some("3"));
        let rest = show(one(), Some("6")).unwrap();
        assert!(rest
            .text
            .ends_with("\n  INFO job 6 done\n  INFO job 7 done\n  INFO job 8 done\n"));
        assert_eq!(rest.next, None);

        let two = || logs(&[("a.log", text.clone()), ("b.log", text.clone())]);
        assert_eq!(show(two(), None).unwrap().next.as_deref(), Some("a.log:3"));
        let next = show(two(), Some("a.log:8")).unwrap();
        assert!(next
            .text
            .contains("a.log:\n  INFO job 8 done\nb.log:\n  INFO job 0 done\n"));
        assert_eq!(next.next.as_deref(), Some("b.log:2"));

        for wrong in ["c.log:3", "3", "a.log:x", "a.log:0"] {
            let error = show(two(), Some(wrong)).err().unwrap();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{wrong}");
        }
    }

    /// 30 requests on two replicas, with a warning and an error for some of them.
    fn filtered_log() -> String {
        let mut log = String::new();
        for i in 0..30 {
            let replica = i % 2 + 1;
            log +=
                &format!("2026-12-04 15:{i:02}:00 INFO request {i} served by replica-{replica}\n");
            if i % 3 == 0 {
                log +=
                    &format!("2026-12-04 15:{i:02}:10 WARN queue of replica-{replica} is slow\n");
            }
            if i % 5 == 0 {
                log += &format!(
                    "2026-12-04 15:{i:02}:20 ERROR replica-{replica} lost its connection\n"
                );
            }
        }
        log
    }

    fn filtered(filter: Filter) -> (Summary, ParsedLogs) {
        let config = Config {
            filter,
            ..Config::default()
        };
        let log = Cursor::new(filtered_log().into_bytes());
        let parsed = ParsedLogs::read(log, &config).unwrap();
        (parsed.summarize(&SummaryOptions::default()), parsed)
    }

    #[test]
    fn only_lines_with_the_text_are_grouped() {
        let wanted = |line: &&str| line.contains("replica-2") || line.contains("request 4 ");
        let expected = filtered_log().lines().filter(wanted).count();
        let (summary, parsed) = filtered(Filter {
            grep: vec!["replica-2".into(), "request 4 ".into()],
            ..Filter::default()
        });
        assert_eq!(summary.total_lines, expected as u64);
        assert!(
            summary.notes.contains(
                &"Only lines that contain \"replica-2\" or \"request 4 \" were read.".to_string()
            ),
            "{:?}",
            summary.notes
        );
        let requests = summary
            .frequent
            .iter()
            .find(|p| p.template.contains("request"));
        let shown = parsed.examples(&requests.unwrap().id, 3).unwrap();
        assert!(
            shown.text.contains("request 1 served by replica-2\n"),
            "{}",
            shown.text
        );
        assert!(
            shown.text.contains("request 4 served by replica-1\n"),
            "{}",
            shown.text
        );
        assert!(!shown.text.contains("request 0 "), "{}", shown.text);
    }

    #[test]
    fn lines_with_a_text_can_be_left_out() {
        let wanted = |line: &&str| !line.contains("INFO") && !line.contains("replica-1");
        let expected = filtered_log().lines().filter(wanted).count();
        let (summary, _) = filtered(Filter {
            exclude: vec!["INFO".into(), "replica-1".into()],
            ..Filter::default()
        });
        assert_eq!(summary.total_lines, expected as u64);
        let note = "Only lines without \"INFO\" or \"replica-1\" were read.";
        assert!(
            summary.notes.contains(&note.to_string()),
            "{:?}",
            summary.notes
        );

        let (both, _) = filtered(Filter {
            grep: vec!["replica-2".into()],
            exclude: vec!["INFO".into()],
            ..Filter::default()
        });
        assert_eq!(both.total_lines, 5 + 3);
        let note = "Only lines that contain \"replica-2\", without \"INFO\", were read.";
        assert!(both.notes.contains(&note.to_string()), "{:?}", both.notes);
    }

    #[test]
    fn only_errors_or_warnings_are_grouped() {
        let (errors, _) = filtered(Filter {
            level: Some(Level::Error),
            ..Filter::default()
        });
        assert_eq!(errors.total_lines, 6);
        let note = "Only lines that look like errors were read.";
        assert!(
            errors.notes.contains(&note.to_string()),
            "{:?}",
            errors.notes
        );

        let (warnings, _) = filtered(Filter {
            level: Some(Level::Warning),
            ..Filter::default()
        });
        assert_eq!(warnings.total_lines, 6 + 10);
        let note = "Only lines that look like errors or warnings were read.";
        assert!(
            warnings.notes.contains(&note.to_string()),
            "{:?}",
            warnings.notes
        );

        let (all, _) = filtered(Filter::default());
        assert_eq!(all.total_lines, 30 + 10 + 6);
        assert!(all.notes.is_empty(), "{:?}", all.notes);
    }

    #[test]
    fn a_stack_trace_is_kept_whole_if_one_of_its_lines_has_the_text() {
        let log = "INFO started\n\
            ERROR request failed\n\
            java.lang.IllegalStateException: no session\n\
            \tat com.shop.Cart.load(Cart.java:42)\n\
            \tat com.shop.Api.handle(Api.java:7)\n\
            INFO stopped\n";
        let config = Config {
            filter: Filter {
                grep: vec!["Cart.java".into()],
                ..Filter::default()
            },
            ..Config::default()
        };
        let parsed = ParsedLogs::read(Cursor::new(log.as_bytes().to_vec()), &config).unwrap();
        let summary = parsed.summarize(&SummaryOptions::default());
        let patterns: Vec<&Pattern> = summary.rare.iter().chain(&summary.frequent).collect();
        assert_eq!(patterns.len(), 1, "{summary:?}");
        let shown = parsed.examples(&patterns[0].id, 1).unwrap();
        assert!(
            shown.text.contains("IllegalStateException: no session\n"),
            "{}",
            shown.text
        );
        assert!(shown.text.contains("Api.java:7"), "{}", shown.text);
    }

    #[test]
    fn only_lines_in_a_time_window_are_grouped() {
        let window = |from: Option<&str>, until: Option<&str>| Filter {
            from: from.map(str::to_string),
            until: until.map(str::to_string),
            ..Filter::default()
        };
        // Minutes 10 to 19: 10 requests, warnings at 12, 15 and 18, errors at 10 and 15.
        let (both, parsed) = filtered(window(Some("15:10"), Some("15:20")));
        assert_eq!(both.total_lines, 10 + 3 + 2);
        let note = "Only lines from 2026-12-04 15:10:00 until 2026-12-04 15:20:00 were read.";
        assert!(both.notes.contains(&note.to_string()), "{:?}", both.notes);
        let requests = both
            .frequent
            .iter()
            .find(|p| p.template.contains("request"));
        let shown = parsed.examples(&requests.unwrap().id, 1).unwrap();
        assert!(
            shown
                .text
                .ends_with("15:10:00 INFO request 10 served by replica-1\n"),
            "{}",
            shown.text
        );

        let (from, _) = filtered(window(Some("15:20"), None));
        assert_eq!(from.total_lines, 10 + 3 + 2);
        let note = "Only lines from 2026-12-04 15:20:00 were read.";
        assert!(from.notes.contains(&note.to_string()), "{:?}", from.notes);

        let (until, _) = filtered(window(None, Some("15:10")));
        assert_eq!(until.total_lines, 10 + 4 + 2);
        let note = "Only lines until 2026-12-04 15:10:00 were read.";
        assert!(until.notes.contains(&note.to_string()), "{:?}", until.notes);

        // Times outside the log leave nothing out, and are not a mistake.
        let (wide, _) = filtered(window(Some("2026-12-04 09:00"), Some("2026-12-05 00:00")));
        assert_eq!(wide.total_lines, 46);
        let (late, _) = filtered(window(Some("2026-12-04 15:20"), Some("2026-12-04 23:00")));
        assert_eq!(late.total_lines, 15);
        let (none, _) = filtered(window(Some("2026-12-04 20:00"), None));
        assert_eq!(none.total_lines, 0);

        // With the times of the patterns, which are then those of the window.
        let config = Config {
            filter: window(Some("15:10"), Some("15:20")),
            ..Config::default()
        };
        let log = Cursor::new(filtered_log().into_bytes());
        let timed = summarize_with_times(log, &config, &SummaryOptions::default()).unwrap();
        assert_eq!(timed.total_lines, 15);
        let times = timed.times.unwrap();
        assert_eq!(times.first, "2026-12-04 15:10:00");
        assert!(
            times.last.starts_with("2026-12-04 15:19:"),
            "{}",
            times.last
        );
    }

    #[test]
    fn a_time_window_needs_times_and_an_end_after_its_start() {
        let read = |log: &str, from: &str, until: &str| {
            let config = Config {
                filter: Filter {
                    from: Some(from.into()),
                    until: Some(until.into()),
                    ..Filter::default()
                },
                ..Config::default()
            };
            let error = ParsedLogs::read(Cursor::new(log.as_bytes().to_vec()), &config);
            error.err().unwrap().to_string()
        };
        let error = read("INFO started\nINFO stopped\n", "15:10", "15:20");
        assert!(error.contains("no timestamps"), "{error}");
        let error = read(&filtered_log(), "15:20", "15:10");
        assert_eq!(
            error,
            "no lines are read: 2026-12-04 15:10:00 is not after 2026-12-04 15:20:00"
        );
    }
}
