//! Detecting the header that a log's lines share.
//!
//! Many logs start every line with the same few words once numbers are masked, e.g.
//! `Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]:`. Counted as matching words, they make
//! any two short messages look alike, and they fill the bucket key with words that tell
//! nothing apart. So Drain skips them and compares only what follows.
//!
//! The header is a run of leading [`Column`]s. Most are a word that more than half of the lines
//! share. The others vary, but don't belong to the message:
//!
//! - **Level:** nearly all lines have a level there. Lines of different levels never share a
//!   pattern.
//! - **Field:** nearly all lines have a group in square brackets there, such as a thread, or a
//!   level soon after it. Or the same text follows different words, as it does after a host name.
//!   That case also needs a `name:` next, as in `web-1 sshd[24200]:`. Otherwise `Starting` and
//!   `Stopping` would pass for host names in a log of services that start and stop.
//!   So does a column of programs or addresses, such as `chrome.exe` or `example.com:443`.
//!
//! Lines of several lengths must follow the header. That stops it from growing into the message
//! when most lines say the same thing.
//!
//! A line skips as much of the header as it has. In a log where most lines are `INFO` and a few
//! are something else than a level, those still skip the timestamp before it.
//!
//! The first words after the header are part of Drain's bucket key, unless they turn out to be
//! values such as user names: there are many different ones, or the same message follows several
//! of them. That is also found out for logs without a header and for JSON lines, whose first
//! token is the level.
//!
//! Files that are analyzed together may have different headers. [`Formats`] finds out which files
//! share one, so that their lines can share patterns.

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::drain::WILDCARD;
use crate::fnv::Fnv;
use crate::json::tokenize_json;
use crate::mask::{self, tokenize};
use crate::sample::Sample;
use crate::trace;

/// A header must be followed by lines of at least this many different lengths.
const MIN_LENGTHS: usize = 3;
/// Share of lines that must look alike for a column to be a level or a bracketed field.
const NEARLY_ALL: f64 = 0.9;
/// Share of lines whose text after a word must also follow another word there.
const INDEPENDENT: f64 = 0.3;

/// Extensions of source code. `main.rs:42` is a place in a program, not an address.
const SOURCE_CODE: &[&str] = &[
    "c", "cc", "cpp", "cs", "go", "h", "hpp", "java", "js", "kt", "php", "py", "rb", "rs", "scala",
    "swift", "ts",
];

/// More different words than this in one place are more likely values, such as user names.
const MIN_NAMES: usize = 10;

/// How many tokens after a field its level may follow.
const LEVEL_DISTANCE: usize = 3;

const LEVELS: &[&str] = &[
    "trace",
    "debug",
    "info",
    "information",
    "notice",
    "warn",
    "warning",
    "error",
    "err",
    "crit",
    "critical",
    "alert",
    "emerg",
    "fatal",
    "severe",
    "panic",
    "log",
    "verbose",
    "v",
    "d",
    "i",
    "w",
    "e",
    "f",
];

type Tokens<'a> = Vec<Cow<'a, str>>;

#[derive(Debug, Clone, PartialEq)]
enum Column {
    /// The same word on most lines.
    Word(String),
    /// Any level, such as `INFO`, `[error]` or `LOG:`.
    Level,
    /// Anything, such as a host or a thread.
    Field,
}

impl Column {
    fn matches(&self, token: &str) -> bool {
        match self {
            Column::Word(w) => w == token,
            Column::Level => is_level(token),
            Column::Field => true,
        }
    }
}

/// The default is an empty header: nothing is skipped.
#[derive(Default)]
pub(crate) struct Header {
    columns: Vec<Column>,
    /// Bucket paths (see [`Header::path`]) followed by too many different words for the next
    /// one to be part of the key: it is more likely a value, such as a user name.
    variable: HashSet<u64>,
}

impl Header {
    /// Find the header of a log. `depth` is `Config::prefix_depth`.
    pub fn detect(sample: &Sample, depth: usize) -> Self {
        let lines = Lines::of(sample);
        Header::new(columns(&lines.text), &lines, depth)
    }

    fn new(columns: Vec<Column>, sample: &Lines, depth: usize) -> Self {
        let mut header = Header {
            columns,
            variable: HashSet::new(),
        };
        // In a log with a header, the lines without it are mostly parts of other lines, and say
        // nothing about messages. JSON lines never have it: their first token is the level.
        let has_header = !header.columns.is_empty();
        let text = sample.text.iter().map(|line| (line, has_header));
        let json = sample.json.iter().map(|line| (line, false));
        for d in 0..depth {
            let mut next_words: HashMap<u64, NextWords> = HashMap::new();
            for (line, needs_header) in text.clone().chain(json.clone()) {
                let skip = header.skip(line);
                let Some(word) = line.get(skip + d).filter(|_| skip > 0 || !needs_header) else {
                    continue;
                };
                let next = next_words.entry(header.path(line, skip, d)).or_default();
                next.lines += 1;
                next.words.insert(word);
                let after = next.after.entry(&line[skip + d + 1..]).or_default();
                after.0 += 1;
                after.1.insert(word);
            }
            header.variable.extend(
                next_words
                    .into_iter()
                    .filter(|(_, next)| next.is_variable())
                    .map(|(path, _)| path),
            );
        }
        header
    }

    /// How many leading tokens of this line belong to the header.
    pub fn skip<T: AsRef<str>>(&self, tokens: &[T]) -> usize {
        self.columns
            .iter()
            .zip(tokens)
            .take_while(|(c, t)| c.matches((*t).as_ref()))
            .count()
    }

    /// The length of the whole header, if this line of another log seems to have it too, apart from
    /// a few words such as the host.
    pub fn skip_similar<T: AsRef<str>>(&self, tokens: &[T]) -> Option<usize> {
        let n = self.columns.len();
        let columns = self.columns.iter().zip(tokens);
        let same = columns.filter(|(c, t)| c.matches((*t).as_ref())).count();
        (tokens.len() > n && same * 2 >= n).then_some(n)
    }

    /// The levels among the first `skip` tokens of a line.
    pub fn levels<'t, T: AsRef<str>>(
        &'t self,
        tokens: &'t [T],
        skip: usize,
    ) -> impl Iterator<Item = &'t str> {
        self.columns
            .iter()
            .zip(tokens)
            .take(skip)
            .filter(|(c, _)| **c == Column::Level)
            .map(|(_, t)| t.as_ref())
    }

    /// Hash of the first `depth` tokens after the header, leaving out variable ones, programs and
    /// addresses.
    pub fn path<T: AsRef<str>>(&self, tokens: &[T], skip: usize, depth: usize) -> u64 {
        let mut h = Fnv::new();
        h.write(&(skip as u64).to_le_bytes());
        for t in tokens[skip..].iter().take(depth) {
            let t = if self.variable.contains(&h.finish()) || is_party(t.as_ref()) {
                WILDCARD
            } else {
                t.as_ref()
            };
            h.write(t.as_bytes());
            h.write(&[0xff]); // separator so ["ab","c"] != ["a","bc"]
        }
        h.finish()
    }
}

/// The words that follow one bucket path in the sample.
#[derive(Default)]
struct NextWords<'a> {
    lines: usize,
    words: HashSet<&'a str>,
    /// The rest of the line -> how many lines have it, and the words it follows.
    after: HashMap<&'a [Cow<'a, str>], (usize, HashSet<&'a str>)>,
}

impl NextWords<'_> {
    /// Are these values, such as user names, and not words of the message? Either there are
    /// many of them, or most lines say the same after several of them, as in
    /// `bob logged in from web` and `eve logged in from web`.
    fn is_variable(&self) -> bool {
        let named = self
            .after
            .values()
            .filter(|(_, words)| words.len() > MIN_NAMES);
        let named: usize = named.map(|(lines, _)| lines).sum();
        self.words.len() > (self.lines / 8).clamp(MIN_NAMES, 100) || named * 2 > self.lines
    }
}

/// The headers of files that are analyzed together.
pub(crate) struct Formats {
    pub headers: Vec<Arc<Header>>,
    /// Which header each file has.
    pub of_file: Vec<usize>,
}

impl Formats {
    pub fn detect(samples: &[Sample], depth: usize) -> Self {
        let mut lines: Vec<Lines> = samples.iter().map(Lines::of).collect();
        let mut own: Vec<Vec<Column>> = lines.iter().map(|l| columns(&l.text)).collect();
        // A log whose messages all look alike shows little or nothing of its header, so start
        // with those that show the most.
        let mut order: Vec<usize> = (0..samples.len()).collect();
        order.sort_by_key(|&file| Reverse((own[file].len(), lines[file].text.len())));

        let mut formats: Vec<(Vec<Column>, Lines)> = Vec::new();
        let mut of_file = vec![0; samples.len()];
        for file in order {
            let own = std::mem::take(&mut own[file]);
            let same = formats.iter().enumerate().find_map(|(i, (columns, _))| {
                let columns = if own.len() < columns.len() && fits(columns, &lines[file].text) {
                    columns.clone()
                } else {
                    combine(columns, &own)?
                };
                Some((i, columns))
            });
            let format = match same {
                Some((i, columns)) => {
                    formats[i].0 = columns;
                    i
                }
                None => {
                    formats.push((own, Lines::default()));
                    formats.len() - 1
                }
            };
            let Lines { text, json } = std::mem::take(&mut lines[file]);
            formats[format].1.text.extend(text);
            formats[format].1.json.extend(json);
            of_file[file] = format;
        }
        let headers = formats
            .into_iter()
            .map(|(columns, lines)| Arc::new(Header::new(columns, &lines, depth)))
            .collect();
        Formats { headers, of_file }
    }
}

/// Do nearly all lines have all these columns? A log can be too short or too uniform to show its
/// header by itself.
fn fits(columns: &[Column], lines: &[Tokens]) -> bool {
    let has_all = |line: &&Tokens| {
        line.len() > columns.len() && columns.iter().zip(*line).all(|(c, t)| c.matches(t))
    };
    let n = lines.iter().filter(has_all).count();
    n > 0 && n as f64 >= NEARLY_ALL * lines.len() as f64
}

/// The header of two logs together, if theirs differ only in a few words, such as the host.
fn combine(a: &[Column], b: &[Column]) -> Option<Vec<Column>> {
    let same = a.iter().zip(b).filter(|(a, b)| a == b).count();
    if a.len() != b.len() || same * 2 < a.len() {
        return None;
    }
    let columns = a.iter().zip(b).map(|(a, b)| match (a, b) {
        (a, b) if a == b => Some(a.clone()),
        (Column::Level, Column::Word(w)) | (Column::Word(w), Column::Level) => {
            is_level(w).then_some(Column::Level)
        }
        (Column::Word(a), Column::Word(b)) if is_level(a) || is_level(b) => {
            (is_level(a) && is_level(b)).then_some(Column::Level)
        }
        (Column::Level, _) | (_, Column::Level) => None,
        _ => Some(Column::Field),
    });
    columns.collect()
}

/// The tokens of the lines of a sample. Most lines of a stack trace are left out, because it is
/// reduced to its first lines.
#[derive(Default)]
struct Lines<'a> {
    /// The lines that can have a header.
    text: Vec<Tokens<'a>>,
    /// JSON lines can't, because they are already reduced to their level and message.
    json: Vec<Tokens<'static>>,
}

impl<'a> Lines<'a> {
    fn of(sample: &'a Sample) -> Self {
        let mut lines = Lines::default();
        for line in sample.lines().filter(|line| !trace::is_part(line)) {
            match tokenize_json(line) {
                Some(tokens) => lines.json.push(tokens),
                None => lines.text.push(tokenize(line)),
            }
        }
        lines.text.retain(|tokens| !tokens.is_empty());
        lines.json.retain(|tokens| !tokens.is_empty());
        lines
    }
}

pub(crate) fn is_level(token: &str) -> bool {
    let word = token.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    LEVELS.iter().any(|l| l.eq_ignore_ascii_case(word))
}

fn is_bracketed(token: &str) -> bool {
    token.starts_with('[') && token.trim_end_matches(':').ends_with(']')
}

/// Is the token a program such as `chrome.exe`, or an address such as `example.com:<NUM>`? Many can
/// do the same thing.
fn is_party(token: &str) -> bool {
    let is_name = |s: &str| {
        s.starts_with(|c: char| c.is_ascii_alphanumeric())
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    };
    if let Some(program) = token.strip_suffix(".exe") {
        return is_name(program);
    }
    let Some(host) = token.strip_suffix(":<NUM>") else {
        return false;
    };
    host == mask::IP
        || host == mask::ID
        || is_name(host)
            && host
                .rsplit_once('.')
                .is_some_and(|(_, end)| !SOURCE_CODE.contains(&end))
}

fn columns(sample: &[Tokens]) -> Vec<Column> {
    let mut header = Vec::new();
    let mut lines: Vec<&Tokens> = sample.iter().collect();
    loop {
        let Some(column) = column(&lines, header.len(), sample.len()) else {
            return header;
        };
        lines.retain(|l| l.get(header.len()).is_some_and(|w| column.matches(w)));
        let lengths: HashSet<usize> = lines.iter().map(|l| l.len()).collect();
        if lengths.len() < MIN_LENGTHS {
            return header;
        }
        header.push(column);
    }
}

/// The column at position `at`, if it is part of the header. `lines` are the ones that have the
/// columns before it, out of `total`.
fn column(lines: &[&Tokens], at: usize, total: usize) -> Option<Column> {
    if lines.len() * 2 <= total {
        return None;
    }
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for word in lines.iter().filter_map(|l| l.get(at)) {
        *counts.entry(word).or_default() += 1;
    }
    let nearly_all = |n: usize| n as f64 >= NEARLY_ALL * lines.len() as f64;
    let count = |matches: fn(&str) -> bool| -> usize {
        counts
            .iter()
            .filter(|(w, _)| matches(w))
            .map(|(_, n)| n)
            .sum()
    };

    if nearly_all(count(is_level)) {
        return Some(Column::Level);
    }
    // At the start of a line, a field that matches anything would match stack traces too.
    if at > 0 && counts.len() > 1 {
        let before_level = (at + 1..=at + LEVEL_DISTANCE).any(|i| {
            nearly_all(
                lines
                    .iter()
                    .filter(|l| l.get(i).is_some_and(|w| is_level(w)))
                    .count(),
            )
        });
        if before_level
            || nearly_all(count(is_bracketed))
            || nearly_all(count(is_party))
            || is_independent(lines, at)
        {
            return Some(Column::Field);
        }
    }
    // At most one word can be on more than half of the lines.
    counts
        .into_iter()
        .find(|(_, n)| n * 2 > total)
        .map(|(word, _)| Column::Word(word.to_string()))
}

/// Does the text after this position follow whatever word is there, as it does for a host name?
fn is_independent(lines: &[&Tokens], at: usize) -> bool {
    let names = lines
        .iter()
        .filter(|l| l.get(at + 1).is_some_and(|w| w.ends_with(':')))
        .count();
    if names * 2 <= lines.len() {
        return false;
    }
    // Text after this position -> the first word seen before it, whether there are others, and
    // the number of lines.
    let mut texts: HashMap<&[Cow<str>], (&str, bool, usize)> = HashMap::new();
    for line in lines.iter().filter(|l| l.len() > at + 1) {
        let (word, others, count) = texts
            .entry(&line[at + 1..])
            .or_insert((&line[at], false, 0));
        *others |= *word != line[at];
        *count += 1;
    }
    let shared: usize = texts
        .values()
        .filter(|(_, others, _)| *others)
        .map(|(_, _, count)| count)
        .sum();
    shared as f64 >= INDEPENDENT * lines.len() as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(text: &str) -> String {
        Header::detect(&Sample::of(text), 2)
            .columns
            .iter()
            .map(|c| match c {
                Column::Word(w) => w,
                Column::Level => "(level)",
                Column::Field => "(field)",
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn stops_where_messages_start() {
        let text = "Dec 10 06:55:46 web app[7]: started\n\
                    Dec 10 06:55:47 web app[7]: listening on port 80\n\
                    Dec 10 06:55:48 web app[8]: cache warmed up\n\
                    \tat some.stack.Frame\n";
        assert_eq!(
            header(text),
            "<MONTH> <NUM> <NUM>:<NUM>:<NUM> web app[<NUM>]:"
        );
    }

    #[test]
    fn one_repeated_message_is_not_a_header() {
        assert_eq!(header(&"INFO auth user bob logged in\n".repeat(50)), "");
    }

    #[test]
    fn json_lines_have_no_header() {
        let text = "{\"level\":\"info\",\"msg\":\"up\"}\n\
                    {\"level\":\"info\",\"msg\":\"job done\"}\n\
                    {\"level\":\"info\",\"msg\":\"cache is warm\"}\n";
        assert_eq!(header(text), "");
    }

    /// The format of each of these logs, which have a few messages after the header.
    fn formats(headers: &[&str]) -> Vec<usize> {
        let samples: Vec<Sample> = headers
            .iter()
            .map(|header| {
                Sample::of(&format!(
                    "{header} started\n{header} listening on port 80\n{header} cache warmed up\n"
                ))
            })
            .collect();
        Formats::detect(&samples, 2).of_file
    }

    #[test]
    fn files_that_differ_in_a_name_share_a_header() {
        let hosts = ["06:55:46 up web app:", "06:55:47 up db app:"];
        assert_eq!(formats(&hosts), [0, 0]);
        assert_eq!(formats(&["06:55:46 INFO", "06:55:46 ERROR"]), [0, 0]);
        // Nothing in common, or not the same length.
        assert_eq!(formats(&["web", "db"]), [0, 1]);
        assert_eq!(formats(&["06:55:46 INFO", "06:55:46"]), [0, 1]);
        assert_eq!(formats(&["06:55:46 INFO", "06:55:46 web"]), [0, 1]);
    }

    #[test]
    fn a_file_too_short_to_show_its_header_uses_that_of_another() {
        let long = "06:55:46 INFO up\n06:55:46 INFO port 80\n06:55:46 INFO cache warmed up\n";
        let samples = ["06:55:46 INFO bye now\n", long, "at main.rs\n", ""].map(Sample::of);
        let formats = Formats::detect(&samples, 2);
        assert_eq!(formats.of_file[0], formats.of_file[1]);
        assert_ne!(formats.of_file[2], formats.of_file[1]);
    }

    /// The first file has only two kinds of messages, so no header that can be told from them.
    #[test]
    fn a_long_file_of_similar_lines_uses_the_header_of_another() {
        let similar = "06:55:46 INFO api: GET /users 200\n06:55:46 INFO api: up\n".repeat(50);
        let varied = "06:55:46 INFO api: GET /users 200\n06:55:46 INFO api: up\n\
                      06:55:46 INFO api: cache warmed up fully now\n";
        let formats = Formats::detect(&[similar.as_str(), varied].map(Sample::of), 2);
        assert_eq!(formats.of_file, [0, 0]);
        assert_eq!(formats.headers[0].columns.len(), 3);
    }

    #[test]
    fn programs_and_addresses_are_fields() {
        let mut text = String::new();
        for i in 0..60 {
            let program = ["chrome.exe", "Dropbox.exe", "git-remote.exe"][i % 3];
            let host = ["a.example.com", "example.org", "10.0.0.1"][i / 3 % 3];
            let message = ["open", "close, 7 bytes sent", "error : canceled"][i / 9 % 3];
            text += &format!("[10.30 16:49:06] {program} - {host}:443 {message}\n");
        }
        assert_eq!(header(&text), "[<NUM> <NUM>:<NUM>:<NUM>] (field) - (field)");
        for token in [
            "main.rs:<NUM>",
            "<NUM>:<NUM>",
            "done.",
            "Orders.java:<NUM>",
            "x:<NUM>",
        ] {
            assert!(!is_party(token), "{token}");
        }
    }

    #[test]
    fn lines_skip_only_the_part_they_have() {
        let h = Header {
            columns: vec![Column::Word("<NUM>".into()), Column::Word("INFO".into())],
            ..Header::default()
        };
        assert_eq!(h.skip(&["<NUM>", "INFO", "up"]), 2);
        assert_eq!(h.skip(&["<NUM>", "ERROR", "down"]), 1);
        assert_eq!(h.skip(&["at", "main.rs"]), 0);
    }
}
