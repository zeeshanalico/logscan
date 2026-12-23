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
//!
//! Lines of several lengths must follow the header. That stops it from growing into the message
//! when most lines say the same thing.
//!
//! A line skips as much of the header as it has. In a log where most lines are `INFO` and a few
//! are something else than a level, those still skip the timestamp before it.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use crate::drain::WILDCARD;
use crate::fnv::Fnv;
use crate::json::tokenize_json;
use crate::mask::tokenize;

/// Lines looked at to find the header.
const SAMPLE_LINES: usize = 10_000;
/// A header must be followed by lines of at least this many different lengths.
const MIN_LENGTHS: usize = 3;
/// Share of lines that must look alike for a column to be a level or a bracketed field.
const NEARLY_ALL: f64 = 0.9;
/// Share of lines whose text after a word must also follow another word there.
const INDEPENDENT: f64 = 0.3;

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
    pub fn detect(lines: &[&str], depth: usize) -> Self {
        let sample = sample(lines);
        let mut header = Header {
            columns: columns(&sample),
            variable: HashSet::new(),
        };
        if header.columns.is_empty() {
            return header;
        }
        for d in 0..depth {
            let mut next_words: HashMap<u64, (usize, HashSet<&str>)> = HashMap::new();
            for line in &sample {
                let skip = header.skip(line);
                let Some(word) = line.get(skip + d).filter(|_| skip > 0) else {
                    continue;
                };
                let (count, words) = next_words.entry(header.path(line, skip, d)).or_default();
                *count += 1;
                words.insert(word);
            }
            header.variable.extend(
                next_words
                    .into_iter()
                    .filter(|(_, (count, words))| words.len() > (count / 8).clamp(10, 100))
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

    /// Hash of the first `depth` tokens after the header, leaving out variable ones.
    pub fn path<T: AsRef<str>>(&self, tokens: &[T], skip: usize, depth: usize) -> u64 {
        let mut h = Fnv::new();
        h.write(&(skip as u64).to_le_bytes());
        for t in tokens[skip..].iter().take(depth) {
            let t = if self.variable.contains(&h.finish()) {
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

/// Tokens of up to `SAMPLE_LINES` text lines, spread over the whole log. JSON lines are left
/// out, because they are already reduced to their level and message.
fn sample<'a>(lines: &[&'a str]) -> Vec<Tokens<'a>> {
    let step = lines.len().div_ceil(SAMPLE_LINES).max(1);
    lines
        .chunks(step)
        .enumerate()
        .filter_map(|(i, chunk)| {
            // A fixed offset could hit the same line of a repeating sequence every time.
            let mut h = Fnv::new();
            h.write(&(i as u64).to_le_bytes());
            let line = chunk[(h.finish() % chunk.len() as u64) as usize];
            let tokens = tokenize(line);
            (!tokens.is_empty() && tokenize_json(line).is_none()).then_some(tokens)
        })
        .collect()
}

fn is_level(token: &str) -> bool {
    let word = token.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    LEVELS.iter().any(|l| l.eq_ignore_ascii_case(word))
}

fn is_bracketed(token: &str) -> bool {
    token.starts_with('[') && token.trim_end_matches(':').ends_with(']')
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
        if before_level || nearly_all(count(is_bracketed)) || is_independent(lines, at) {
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
        let lines: Vec<&str> = text.lines().collect();
        Header::detect(&lines, 2)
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
