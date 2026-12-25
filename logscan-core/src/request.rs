//! Everything that happened to one request, across files.
//!
//! Services that pass a request on usually pass on its id as well, and write it to their logs. So
//! the lines that have the id, put in order of time, tell what happened to the request.
//!
//! - The id must stand on its own: `42` is not found in `1042`, and `a716` is not found in
//!   `a716-retry`, `a716@example.com` or a UUID that has it. Upper and lower case are the same,
//!   and so is a UUID with and without hyphens, because services don't agree on those.
//! - A stack trace is one entry, and so is a line with the indented lines below it. If the id is
//!   anywhere in an entry, all of it belongs to the request.
//! - One service may know the request by another id than the next. So the entries are searched for
//!   names such as `trace_id`, and entries with the ids found there belong to the request too.
//!   That is done once, because in the end it could lead to any request.
//! - Lines from files without times are listed last, because their place is not known.
//! - If not all entries fit the token budget, the first, the last and the errors go first.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

use memchr::memchr2_iter;
use serde::Serialize;

use crate::blocks::{Block, Blocks};
use crate::drain::Config;
use crate::files::Logs;
use crate::json::tokenize_json;
use crate::places::{FileCount, Names};
use crate::stamp::{self, SECOND};
use crate::summary::{
    duration, fill, group_digits, looks_like_error, tokens, truncate, write_location,
};
use crate::timeline::{read_samples, LogError, Moment, Timeline};
use crate::trace::{self, Trace};

/// An id in more entries than this is not the id of one request.
const MAX_ENTRIES: usize = 100_000;
/// Longest line to print, in characters. More than in a summary, because the values matter here.
const MAX_LINE_CHARS: usize = 500;
/// Print this many lines of an entry that is not a stack trace.
const MAX_ENTRY_LINES: usize = 10;
/// Indented lines that belong to the line above. More of them are a log that indents every line.
const MAX_CONTINUATION: usize = 100;
/// Follow or print this many other ids.
const MAX_OTHER_IDS: usize = 5;
/// The id of the request and the others.
const MAX_IDS: usize = 1 + MAX_OTHER_IDS;
/// Another id in more entries than this, and more than the request itself, is not followed. It may
/// be the id of a whole batch.
const MAX_OTHER_ENTRIES: usize = 1_000;
/// An id of at least this many characters is one wherever it stands between punctuation, such as
/// the ids in `traceparent: 00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01`. A shorter one
/// can be a part of a longer id by chance: no group of a UUID is this long.
const LONG_ID: usize = 16;
/// Names of ids that a request can also have, without punctuation and in lowercase. Prefixes such
/// as `X-` don't matter.
const ID_NAMES: [&str; 4] = ["requestid", "reqid", "traceid", "correlationid"];

/// What happened to one request.
#[derive(Debug, Clone, Serialize)]
pub struct Request {
    pub id: String,
    /// Log lines that have the id. A stack trace or another entry of several lines counts once.
    pub total_entries: usize,
    /// How many of them look like errors.
    pub errors: usize,
    /// When the first and the last one were written. `None` if the logs have no times.
    pub first: Option<String>,
    pub last: Option<String>,
    /// Milliseconds between those.
    pub duration_ms: Option<i64>,
    /// How many files were read.
    pub files_read: usize,
    /// The files that have the id, if several files were read, or a folder.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<FileCount>>,
    /// Other ids of the same request, found in the entries that have `id`. Entries that have one of
    /// these are included.
    pub followed_ids: Vec<OtherId>,
    /// More ids in the entries, most common first. They were not followed.
    pub other_ids: Vec<OtherId>,
    /// In order of time.
    pub entries: Vec<RequestEntry>,
    /// Entries that did not fit the token budget.
    pub omitted_entries: usize,
    pub estimated_tokens: usize,
    /// What the reader should know about how the logs were read.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// An id such as `trace_id=4bf92f35`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct OtherId {
    pub name: String,
    pub id: String,
}

/// One log line, possibly with the lines that belong to it.
#[derive(Debug, Clone, Serialize)]
pub struct RequestEntry {
    /// Set if several files were read, or a folder.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// 1-based number of its first line in the file.
    pub line: usize,
    /// How many lines it has in the file.
    pub lines: usize,
    /// `None` if the file has no times.
    pub time: Option<String>,
    /// Milliseconds since the first entry.
    pub after_ms: Option<i64>,
    /// It contains an error-like word (error, panic, timeout, ...), or a stack trace.
    pub flagged: bool,
    /// For a stack trace, only the error. Very long text is cut off.
    pub text: String,
    /// For a stack trace, the line of code that caused the error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    /// Where it is, as printed.
    #[serde(skip)]
    place: String,
    /// Position among all entries.
    #[serde(skip)]
    position: usize,
}

/// Find all log lines that have the id of a request, in one or more logs, and put them in order
/// of time. With `follow_others`, also those that have another id of the request, such as the trace
/// id that some of the lines show next to its request id. What is returned fits in about `max_tokens` when it is printed with
/// [`render_request`].
///
/// Logs without timestamps are searched too. Fails if no line has the id, or far too many.
pub fn trace_request<'a>(
    logs: impl Into<Logs<'a>>,
    id: &str,
    follow_others: bool,
    max_tokens: usize,
) -> Result<Request, LogError> {
    let blocks = Blocks::new(logs, Config::default().chunk_lines);
    trace_blocks(blocks, id, follow_others, max_tokens)
}

fn trace_blocks(
    mut blocks: Blocks,
    id: &str,
    follow_others: bool,
    max_tokens: usize,
) -> Result<Request, LogError> {
    let id = &copied_id(id);
    if id.is_empty() {
        return Err(LogError::Id("the id is empty".into()));
    }
    let samples = read_samples(&mut blocks)?;
    let timeline = match Timeline::read(&mut blocks, &samples) {
        Ok(timeline) => Some(timeline),
        Err(LogError::Time(_)) => None,
        Err(e) => return Err(e),
    };
    let mut needles = vec![Needle::new(id)];
    let mut found = search(&mut blocks, &needles, timeline.as_ref())?;
    let mut followed_ids = Vec::new();
    let others = other_ids(&found, &needles);
    if follow_others && !others.is_empty() {
        needles.extend(others.iter().map(|other| Needle::new(&other.id)));
        match search(&mut blocks, &needles, timeline.as_ref()) {
            Ok(all) => (found, followed_ids) = without_common(all, others, &mut needles),
            Err(LogError::Id(_)) => needles.truncate(1), // far too many
            Err(e) => return Err(e),
        }
    }
    // Stable, so lines of the same time stay in the order of the files.
    found.sort_by_key(|e| (e.moment.is_none(), e.moment.map(Moment::instant)));

    let mut notes = blocks.logs().notes();
    match &timeline {
        Some(timeline) => notes.extend(timeline.notes.iter().cloned()),
        None => notes.push("No times found, so the entries are in the order of the files".into()),
    }
    let names = Names::of(blocks.logs());
    let format = |m: Moment| timeline.as_ref().map(|t| t.format(m));
    let first = found.first().and_then(|e| e.moment);
    let last = found.iter().rev().find_map(|e| e.moment);
    let since_first = |m: Moment| Some(m.instant() - first?.instant());

    let entries: Vec<RequestEntry> = found
        .iter()
        .enumerate()
        .map(|(position, e)| RequestEntry {
            file: names.as_ref().map(|names| names.path(e.file).to_string()),
            line: e.line + 1,
            lines: e.lines,
            time: e.moment.and_then(format),
            after_ms: e.moment.and_then(since_first),
            flagged: e.flagged,
            text: e.text(),
            location: e.location.clone(),
            place: match &names {
                Some(names) => format!("{}:{}", names.short(e.file), e.line + 1),
                None => format!("line {}", e.line + 1),
            },
            position,
        })
        .collect();
    let mut request = Request {
        id: id.to_string(),
        total_entries: found.len(),
        errors: found.iter().filter(|e| e.flagged).count(),
        first: first.and_then(format),
        last: last.and_then(format),
        duration_ms: last.and_then(since_first),
        files_read: blocks.logs().files.len(),
        files: names.as_ref().map(|names| count_files(&found, names)),
        followed_ids,
        other_ids: other_ids(&found, &needles),
        entries: Vec::new(),
        omitted_entries: 0,
        estimated_tokens: 0,
        notes,
    };
    let header_cost = tokens(render_request(&request).len() + 80);
    let budget = max_tokens.saturating_sub(header_cost);
    let (entries, spent) = pick(entries, budget);
    request.omitted_entries = request.total_entries - entries.len();
    request.entries = entries;
    request.estimated_tokens = header_cost + spent;
    Ok(request)
}

/// Choose the entries that fit the budget. Also returns their cost.
fn pick(entries: Vec<RequestEntry>, budget: usize) -> (Vec<RequestEntry>, usize) {
    let width = entries.iter().map(|e| e.place.len()).max().unwrap_or(0);
    let cost = |i: usize| {
        let e: &RequestEntry = &entries[i];
        let location = e.location.as_ref().map_or(0, |l| l.len() + 18);
        // The time that passed, spaces, `!!`, and a note on entries that were left out.
        tokens(e.text.len() + width + location + 45)
    };
    let all: Vec<usize> = (0..entries.len()).collect();
    let errors: Vec<usize> = all
        .iter()
        .copied()
        .filter(|&i| entries[i].flagged)
        .collect();
    let ends = [0, entries.len().saturating_sub(1)];
    let mut used = vec![false; entries.len()];
    let (mut chosen, mut spent) = (Vec::new(), 0);
    // Errors that repeat must not hide what led to them.
    for (order, limit) in [
        (&ends[..], budget),
        (&errors, budget / 3 * 2),
        (&all, budget),
    ] {
        fill(order, cost, &mut used, &mut chosen, &mut spent, limit);
    }
    let kept = entries.into_iter().zip(used);
    let kept = kept.filter_map(|(e, used)| used.then_some(e)).collect();
    (kept, spent)
}

fn count_files(found: &[Found], names: &Names) -> Vec<FileCount> {
    let mut counts: BTreeMap<usize, u64> = BTreeMap::new();
    for e in found {
        *counts.entry(e.file).or_default() += 1;
    }
    let counts = counts.into_iter().map(|(file, count)| FileCount {
        path: names.path(file).to_string(),
        count,
    });
    counts.collect()
}

/// Leave out ids that are in too many entries. Returns the entries that remain and the ids that
/// were followed. `needles` are the id of the request and then `others`.
fn without_common(
    mut found: Vec<Found>,
    others: Vec<OtherId>,
    needles: &mut Vec<Needle>,
) -> (Vec<Found>, Vec<OtherId>) {
    let count = |i: usize| found.iter().filter(|e| e.has[i]).count();
    let limit = count(0).max(MAX_OTHER_ENTRIES);
    let mut kept = [true; MAX_IDS];
    for (i, kept) in kept.iter_mut().enumerate().skip(1) {
        *kept = count(i) <= limit;
    }
    found.retain(|e| (0..MAX_IDS).any(|i| kept[i] && e.has[i]));
    let mut i = 0..;
    needles.retain(|_| i.next().is_some_and(|i| kept[i]));
    let others = others.into_iter().zip(&kept[1..]);
    let followed = others.filter_map(|(other, kept)| kept.then_some(other));
    (found, followed.collect())
}

/// Ids of requests in these entries, except the ones that were searched for.
fn other_ids(found: &[Found], needles: &[Needle]) -> Vec<OtherId> {
    // By value, because services may use different names for it.
    let mut counts: BTreeMap<&str, (usize, &str)> = BTreeMap::new();
    for OtherId { name, id } in found.iter().flat_map(|e| &e.other_ids) {
        if !needles.iter().any(|needle| needle.is(id)) {
            counts.entry(id).or_insert((0, name)).0 += 1;
        }
    }
    let mut ids: Vec<_> = counts.into_iter().collect();
    ids.sort_by_key(|(_, (count, _))| std::cmp::Reverse(*count));
    ids.truncate(MAX_OTHER_IDS);
    let ids = ids.into_iter().map(|(id, (_, name))| OtherId {
        name: name.to_string(),
        id: id.to_string(),
    });
    ids.collect()
}

/// The id to look for.
struct Needle {
    /// How it may be written. All start with the same byte.
    forms: Vec<String>,
    is_number: bool,
    is_long: bool,
}

impl Needle {
    fn new(id: &str) -> Self {
        let mut forms = vec![id.to_string()];
        let hex: String = id.chars().filter(|c| *c != '-').collect();
        if hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            let parts = [0..8, 8..12, 12..16, 16..20, 20..32].map(|part| &hex[part]);
            let uuid = parts.join("-");
            if id == uuid {
                forms.push(hex);
            } else if id == hex {
                forms.push(uuid);
            }
        }
        Needle {
            forms,
            is_number: id.bytes().all(|b| b.is_ascii_digit()),
            is_long: id.len() >= LONG_ID,
        }
    }

    /// Call `found` for each place that has the id, with whether it stands on its own there.
    fn each(&self, text: &str, mut found: impl FnMut(usize, usize, bool)) {
        let bytes = text.as_bytes();
        let first = self.forms[0].as_bytes()[0];
        let (lower, upper) = (first.to_ascii_lowercase(), first.to_ascii_uppercase());
        for start in memchr2_iter(lower, upper, bytes) {
            let form = self.forms.iter().find(|form| {
                let part = bytes.get(start..start + form.len());
                part.is_some_and(|b| b.eq_ignore_ascii_case(form.as_bytes()))
            });
            if let Some(form) = form {
                let end = start + form.len();
                let before = &bytes[..start];
                let starts = ends_with_code(before) || self.ends(before.iter().rev().copied());
                let after = bytes[end..].iter().copied();
                found(start, end, starts && self.ends(after));
            }
        }
    }

    /// Does the id end here, given the bytes that follow in either direction?
    fn ends(&self, mut next: impl Iterator<Item = u8>) -> bool {
        let Some(b) = next.next() else {
            return true;
        };
        let after = next.next();
        let goes_on = if self.is_number {
            // `42` is not in `0.42`, `10:42:07` or `2026-12-42`.
            b".,:-".contains(&b) && after.is_some_and(|b| b.is_ascii_digit())
        } else {
            // `a716` is not in `a716-retry`, `a716.2`, `a716@example.com` or a UUID.
            !self.is_long && b"-.@".contains(&b) && after.is_some_and(|b| b.is_ascii_alphanumeric())
        };
        !(is_word(b) || goes_on)
    }

    fn is(&self, id: &str) -> bool {
        self.forms.iter().any(|form| form.eq_ignore_ascii_case(id))
    }
}

/// Does this end with a code whose last letter would otherwise look like a part of the next word: a
/// terminal color such as `ESC[32m`, a line break or tab in a JSON string, or punctuation written as
/// `%22` in a URL or `\u003d` in JSON?
fn ends_with_code(text: &[u8]) -> bool {
    if let [.., b'\\', b'n' | b'r' | b't'] = text {
        return true;
    }
    if let [rest @ .., high, low] = text {
        let is_code = rest.ends_with(b"%") || rest.ends_with(b"\\u00");
        let code = std::str::from_utf8(&[*high, *low]).map(|hex| u8::from_str_radix(hex, 16));
        if let (true, Ok(Ok(code))) = (is_code, code) {
            return !is_word(code);
        }
    }
    let Some(color) = text.strip_suffix(b"m") else {
        return false;
    };
    let numbers = color.iter().rev();
    let len = numbers.take_while(|b| b.is_ascii_digit() || **b == b';');
    let start = color[..color.len() - len.count()].strip_suffix(b"[");
    start.is_some_and(|s| {
        [&b"\x1b"[..], b"\\u001b", b"\\u001B"]
            .iter()
            .any(|escape| s.ends_with(escape))
    })
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// An entry of the log.
#[derive(Debug)]
struct Found {
    file: usize,
    /// 0-based.
    line: usize,
    lines: usize,
    moment: Option<Moment>,
    /// Its first lines, or the error of a stack trace.
    shown: Vec<String>,
    is_trace: bool,
    location: Option<String>,
    flagged: bool,
    other_ids: Vec<OtherId>,
    /// Which of the ids it has.
    has: [bool; MAX_IDS],
    /// It starts with a line that belongs to the entry before it, in another block.
    continues: bool,
}

impl Found {
    /// Add an entry that is the rest of this one.
    fn extend(&mut self, rest: Found) {
        self.lines += rest.lines;
        if !self.is_trace {
            self.shown.extend(rest.shown);
            self.shown.truncate(MAX_ENTRY_LINES);
        }
        self.flagged |= rest.flagged;
        for (has, rest) in self.has.iter_mut().zip(rest.has) {
            *has |= rest;
        }
        self.other_ids.extend(rest.other_ids);
    }

    fn text(&self) -> String {
        let mut text = self.shown.join("\n");
        if !self.is_trace && self.lines > self.shown.len() {
            text.push_str(&format!("\n({} more lines)", self.lines - self.shown.len()));
        }
        text
    }
}

/// Places where the id is only a part of something longer.
#[derive(Default)]
struct Inside {
    count: usize,
    first: Option<String>,
}

/// Go through all logs and find the entries that have one of the ids.
fn search(
    blocks: &mut Blocks,
    needles: &[Needle],
    timeline: Option<&Timeline>,
) -> Result<Vec<Found>, LogError> {
    let mut found: Vec<Found> = Vec::new();
    let mut inside = Inside::default();
    // The last entry of a block may go on in the next one.
    let mut last: Option<Found> = None;
    let too_many = AtomicBool::new(false);
    let mut keep = |entry: Option<Found>| {
        found.extend(entry.filter(|e| e.has.contains(&true)));
        if found.len() > MAX_ENTRIES {
            too_many.store(true, Ordering::Relaxed);
            found.truncate(MAX_ENTRIES);
        }
    };
    blocks.each(
        |block| {
            // Go on reading, but only to get to the end.
            let is_needed = !too_many.load(Ordering::Relaxed);
            is_needed.then(|| search_block(block, needles, timeline))
        },
        |result| {
            let Some((entries, part)) = result else {
                return;
            };
            inside.count += part.count;
            inside.first = inside.first.take().or(part.first);
            for entry in entries {
                match &mut last {
                    Some(last) if entry.continues && last.file == entry.file => last.extend(entry),
                    _ => keep(last.replace(entry)),
                }
            }
        },
    )?;
    keep(last.take());

    let id = &needles[0].forms[0];
    if too_many.into_inner() {
        return Err(LogError::Id(format!(
            "more than {} log entries have \"{id}\", so it can't be the id of one request",
            group_digits(MAX_ENTRIES as u64)
        )));
    }
    if found.is_empty() {
        return Err(LogError::Id(match inside.first {
            Some(longer) => format!(
                "no line has the id \"{id}\" on its own, but it is part of something longer in {} \
                 places, first in \"{longer}\". Give the whole id",
                group_digits(inside.count as u64)
            ),
            None => format!("no line has the id \"{id}\""),
        }));
    }
    Ok(found)
}

/// The entries of a block that have one of the ids, and also the first or last one if the entry may
/// have more lines in another block.
fn search_block(
    block: &Block,
    needles: &[Needle],
    timeline: Option<&Timeline>,
) -> (Vec<Found>, Inside) {
    let (file, index, first_line) = (block.file, block.index, block.first_line);
    let text = block.text.as_str();
    let mut inside = Inside::default();
    // Where each of the ids is.
    let mut places: [Vec<usize>; MAX_IDS] = Default::default();
    for (i, needle) in needles.iter().enumerate() {
        needle.each(text, |start, end, on_its_own| {
            if on_its_own {
                places[i].push(start);
            } else if i == 0 {
                inside.count += 1;
                inside
                    .first
                    .get_or_insert_with(|| word_at(text, start, end));
            }
        });
    }

    let lines: Vec<&str> = text.lines().collect();
    let starts_inside = index > 0 && lines.first().is_some_and(|l| is_continuation(l));
    let entry = |lines_of: &[usize], trace: Option<&Trace>, moment, has| Found {
        file,
        line: first_line + lines_of[0],
        moment,
        has,
        continues: starts_inside && lines_of[0] == 0,
        ..read_entry(&lines, lines_of, trace)
    };

    let none = [false; MAX_IDS];
    if places.iter().all(Vec::is_empty) {
        let mut entries = Vec::new();
        let run = |start: usize| {
            let rest = lines[start + 1..].iter().take(MAX_CONTINUATION);
            let end = start + 1 + rest.take_while(|l| is_continuation(l)).count();
            (start..end).collect::<Vec<usize>>()
        };
        if starts_inside {
            entries.push(entry(&run(0), None, None, none));
        }
        let last = lines.iter().rposition(|l| !is_continuation(l));
        if let Some(last) = last
            .map(run)
            .filter(|run| run.last() == Some(&(lines.len() - 1)))
        {
            let moment = timeline.and_then(|t| t.end_of(file, index));
            entries.push(entry(&last, None, moment, none));
        }
        return (entries, inside);
    }

    let traces = trace::find(&lines);
    let mut clock = timeline.and_then(|t| t.clock(file, index));
    let is_in_line = |places: &[usize], i: usize| {
        let start = lines[i].as_ptr() as usize - text.as_ptr() as usize;
        let next = places.partition_point(|p| *p < start);
        (places.get(next)).is_some_and(|p| *p < start + lines[i].len())
    };
    let entries = group(&lines, &traces);
    let last = entries.len() - 1;
    let entries = entries.iter().enumerate();
    // Every line, because the times of later ones can depend on it.
    let mut read_to = 0;
    let entries = entries.filter_map(|(i, (lines_of, trace))| {
        let mut moment = None;
        if let Some(clock) = &mut clock {
            for line in &lines[read_to..=lines_of[0]] {
                moment = Some(clock.read(line));
            }
            read_to = lines_of[0] + 1;
        }
        let has = (places.each_ref()).map(|p| lines_of.iter().any(|&i| is_in_line(p, i)));
        let at_edge = i == last || starts_inside && i == 0;
        (at_edge || has.contains(&true))
            .then(|| entry(lines_of, trace.map(|t| &traces[t]), moment, has))
    });
    (entries.collect(), inside)
}

/// Divide the lines of a block into entries, in the order of their first lines. Each has the
/// positions of its lines, and of its stack trace in `traces`.
fn group(lines: &[&str], traces: &[Trace]) -> Vec<(Vec<usize>, Option<usize>)> {
    let mut trace_of = vec![None; lines.len()];
    for (t, trace) in traces.iter().enumerate() {
        for &i in &trace.lines {
            trace_of[i] = Some(t);
        }
    }
    let mut entries: Vec<(Vec<usize>, Option<usize>)> = Vec::new();
    let mut entry_of_trace = vec![None; traces.len()];
    let mut current = 0;
    let mut continuation = 0;
    for (i, line) in lines.iter().enumerate() {
        let joins = match trace_of[i] {
            Some(t) => entry_of_trace[t],
            None if i > 0 && continuation < MAX_CONTINUATION && is_continuation(line) => {
                continuation += 1;
                Some(current)
            }
            None => None,
        };
        match joins {
            Some(entry) => {
                current = entry;
                entries[entry].0.push(i);
            }
            None => {
                continuation = 0;
                current = entries.len();
                if let Some(t) = trace_of[i] {
                    entry_of_trace[t] = Some(current);
                }
                entries.push((vec![i], trace_of[i]));
            }
        }
    }
    entries
}

/// Is this an indented line that belongs to the one above?
fn is_continuation(line: &str) -> bool {
    line.starts_with([' ', '\t']) && !line.trim().is_empty() && stamp::find(line).is_none()
}

fn read_entry(lines: &[&str], lines_of: &[usize], trace: Option<&Trace>) -> Found {
    let is_flagged = |line: &str| match tokenize_json(line) {
        // The fields that say that there was no error are left out of it.
        Some(tokens) => looks_like_error(&tokens.join(" ")),
        None => looks_like_error(line),
    };
    let cut = |line: &str| truncate(line.trim_end(), MAX_LINE_CHARS);
    let of_entry = || lines_of.iter().map(|&i| lines[i]);
    Found {
        file: 0,
        line: 0,
        lines: lines_of.len(),
        moment: None,
        shown: match trace {
            Some(trace) => vec![cut(&trace.headline(lines))],
            None => of_entry().take(MAX_ENTRY_LINES).map(cut).collect(),
        },
        is_trace: trace.is_some(),
        location: trace.and_then(|t| t.location.clone()),
        flagged: match trace {
            Some(trace) => trace.is_error,
            None => of_entry().any(is_flagged),
        },
        other_ids: of_entry().flat_map(ids_in).collect(),
        has: [false; MAX_IDS],
        continues: false,
    }
}

/// The text around a place, up to the next space or punctuation that ids don't have.
fn word_at(text: &str, start: usize, end: usize) -> String {
    let bytes = text.as_bytes();
    let is_part = |b: &&u8| is_word(**b) || b"-.:".contains(b);
    let before = bytes[..start].iter().rev().take_while(is_part).count();
    let after = bytes[end..].iter().take_while(is_part).count();
    // Only ASCII was added, so these are the borders of characters.
    truncate(&text[start - before..end + after], 80)
}

/// Ids of requests in a line, such as `traceId=4bf9` or `"X-Request-ID": "4bf9"`.
fn ids_in(line: &str) -> Vec<OtherId> {
    let bytes = line.as_bytes();
    let mut ids = Vec::new();
    for end in memchr2_iter(b'd', b'D', bytes).map(|i| i + 1) {
        let is_name = |b: &&u8| is_word(**b) || b"-.".contains(b);
        let len = bytes[..end].iter().rev().take_while(is_name).count();
        let name = &line[end - len..end];
        let letters: String = name.chars().filter(char::is_ascii_alphanumeric).collect();
        let letters = letters.to_ascii_lowercase();
        if !ID_NAMES.iter().any(|n| letters.ends_with(n)) {
            continue;
        }
        // JSON in a JSON string has backslashes too.
        let quotes = |c: char| c == '"' || c == '\'' || c == '\\' || c == ' ';
        let rest = line[end..].trim_start_matches(quotes);
        let Some(value) = rest.strip_prefix([':', '=']) else {
            continue;
        };
        let value = value.trim_start_matches(quotes);
        let len = value
            .bytes()
            .take_while(|b| is_word(*b) || b"-.:".contains(b));
        let id = value[..len.count()].trim_end_matches(['.', ':', '-']);
        // Not `null`, `none` or zeros, which stand for no id.
        if id.len() >= 4 && id.bytes().any(|b| b.is_ascii_digit() && b != b'0') {
            ids.push(OtherId {
                name: name.trim_start_matches(['.', '-']).to_string(),
                id: id.to_string(),
            });
        }
    }
    ids
}

/// The id in text that was copied from a log. It often has quotes or brackets around it, or its name
/// in front: `request_id=4bf9`, `"traceId": "4bf9"`.
fn copied_id(text: &str) -> String {
    let text = text.trim_matches(|c: char| c.is_whitespace() || "\"'[]{},".contains(c));
    match ids_in(text).as_slice() {
        [one] if text.starts_with(&one.name) && text.ends_with(&one.id) => one.id.clone(),
        _ => text.to_string(),
    }
}

/// Plain-text rendering for terminals and for pasting into an AI prompt.
pub fn render_request(r: &Request) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let plural = |n: usize, one: &str, many: &str| {
        format!(
            "{} {}",
            group_digits(n as u64),
            if n == 1 { one } else { many }
        )
    };
    let _ = writeln!(
        out,
        "{}: {}{}, {} (showing {}, ~{} tokens)",
        r.id,
        plural(r.total_entries, "entry", "entries"),
        match &r.files {
            Some(files) => format!(
                " in {} of {}",
                group_digits(files.len() as u64),
                plural(r.files_read, "file", "files")
            ),
            None => String::new(),
        },
        match r.errors {
            0 => "none looks like an error".to_string(),
            1 => "1 looks like an error".to_string(),
            n => format!("{} look like errors", group_digits(n as u64)),
        },
        r.entries.len(),
        r.estimated_tokens
    );
    let has_millis = r
        .entries
        .iter()
        .any(|e| e.after_ms.unwrap_or(0) % SECOND != 0);
    let length = |ms: i64| match ms {
        _ if ms >= 60 * SECOND => duration(ms / SECOND),
        _ if ms % SECOND != 0 || has_millis => format!("{}.{:03}s", ms / SECOND, ms % SECOND),
        _ => format!("{}s", ms / SECOND),
    };
    if let (Some(first), Some(last), Some(ms)) = (&r.first, &r.last, r.duration_ms) {
        let _ = writeln!(out, "From {first} to {last} ({})", length(ms));
    }
    for (about, ids) in [
        ("Includes entries with", &r.followed_ids),
        ("Other ids in these entries", &r.other_ids),
    ] {
        if !ids.is_empty() {
            let ids = ids.iter().map(|o| format!("{}={}", o.name, o.id));
            let ids: Vec<String> = ids.collect();
            let _ = writeln!(out, "{about}: {}", ids.join(", "));
        }
    }
    for note in &r.notes {
        let _ = writeln!(out, "Note: {note}");
    }
    out.push('\n');

    let width = r.entries.iter().map(|e| e.place.chars().count()).max();
    let width = width.unwrap_or(0);
    let mut next = 0;
    let write_gap = |out: &mut String, n: usize| {
        if n > 0 {
            let _ = writeln!(out, "  ... {} left out", plural(n, "entry", "entries"));
        }
    };
    let mut before: Option<&RequestEntry> = None;
    for e in &r.entries {
        write_gap(&mut out, e.position - next);
        next = e.position + 1;
        if e.time.is_none() && before.is_some_and(|b| b.time.is_some()) {
            out.push_str("\nWithout times:\n");
        }
        before = Some(e);
        let after = match e.after_ms {
            Some(ms) => format!("{:>9}  ", format!("+{}", length(ms))),
            None => String::new(),
        };
        let mut lines = e.text.lines();
        let _ = writeln!(
            out,
            "  {after}{:<width$}  {}{}",
            e.place,
            if e.flagged { "!! " } else { "" },
            lines.next().unwrap_or_default()
        );
        for line in lines {
            let _ = writeln!(out, "      {line}");
        }
        write_location(&mut out, e.location.as_deref());
    }
    write_gap(&mut out, r.total_entries - next);
    if r.omitted_entries > 0 {
        let _ = writeln!(
            out,
            "\n({} left out to fit the token budget; raise --max-tokens to see more)",
            plural(r.omitted_entries, "entry", "entries")
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn logs(files: &[(&str, &str)]) -> Logs<'static> {
        let mut logs = Logs::default();
        for (name, text) in files {
            let input = Cursor::new(text.as_bytes().to_vec());
            logs.add_reader(*name, input).unwrap();
        }
        logs
    }

    fn one(text: &str, id: &str) -> Request {
        trace_request(Cursor::new(text), id, true, 10_000).unwrap()
    }

    fn lines(r: &Request) -> Vec<usize> {
        r.entries.iter().map(|e| e.line).collect()
    }

    fn error(text: &str, id: &str) -> String {
        let error = trace_request(Cursor::new(text), id, true, 10_000).unwrap_err();
        error.to_string()
    }

    #[test]
    fn a_request_is_followed_through_files_in_order_of_time() {
        let files = [
            (
                "logs/web.log",
                "2026-12-04T14:02:11.100Z INFO GET /pay req=ab12\n\
                 2026-12-04T14:02:11.300Z INFO GET /pay req=cd34\n\
                 2026-12-04T14:02:13.350Z ERROR 502 req=ab12\n",
            ),
            (
                // The same moments, on the clock of another zone.
                "logs/pay.log",
                "2026-12-04 16:02:11,200 +0200 INFO charge [ab12] trace_id=9f8e7d\n\
                 2026-12-04 16:02:13,340 +0200 ERROR card service timeout [ab12]\n",
            ),
            ("logs/idle.log", "2026-12-04T14:00:00Z INFO idle\n"),
            ("logs/notes.txt", "a customer asked about ab12\n"),
        ];
        let r = trace_request(logs(&files), "ab12", true, 10_000).unwrap();
        assert_eq!(
            render_request(&r),
            format!(
                "ab12: 5 entries in 3 of 4 files, 2 look like errors (showing 5, ~{} tokens)\n\
                 From 2026-12-04 14:02:11Z to 2026-12-04 14:02:13Z (2.250s)\n\
                 Includes entries with: trace_id=9f8e7d\n\
                 Note: No times found, so not compared or shown with times: logs/notes.txt\n\
                 Note: The files use several time zones, so all times are in UTC\n\
                 \n  \
                    +0.000s  web.log:1    2026-12-04T14:02:11.100Z INFO GET /pay req=ab12\n  \
                    +0.100s  pay.log:1    2026-12-04 16:02:11,200 +0200 INFO charge [ab12] trace_id=9f8e7d\n  \
                    +2.240s  pay.log:2    !! 2026-12-04 16:02:13,340 +0200 ERROR card service timeout [ab12]\n  \
                    +2.250s  web.log:3    !! 2026-12-04T14:02:13.350Z ERROR 502 req=ab12\n\
                 \nWithout times:\n  \
                    notes.txt:1  a customer asked about ab12\n",
                r.estimated_tokens
            )
            .replace("  +", "    +")
        );
    }

    #[test]
    fn an_id_can_be_in_a_url_or_escaped_json() {
        let text = "a /q?id=%22req-7%22\nb /q?next=%2Forders%3Fid%3Dreq-7\n\
                    c {\"url\":\"/q?id\\u003dreq-7\\u0026x\"}\nd /q?id=%41req-7\ne 22req-7\nf \\u0041req-7";
        assert_eq!(lines(&one(text, "req-7")), [1, 2, 3]);
    }

    #[test]
    fn an_id_can_be_copied_with_its_name() {
        let text = "INFO request_id=ab12-7 up\nINFO {\"requestId\":\"ab12-7\"}\nINFO other";
        for copied in [
            "ab12-7",
            "[ab12-7]",
            "request_id=ab12-7",
            "\"requestId\":\"ab12-7\",",
            "{\"requestId\": \"ab12-7\"}",
            "X-Request-ID: ab12-7",
        ] {
            let request = one(text, copied);
            assert_eq!(request.id, "ab12-7", "{copied}");
            assert_eq!(lines(&request), [1, 2], "{copied}");
        }
        // Other text is searched for as it is.
        assert_eq!(copied_id("order=30017"), "order=30017");
        assert_eq!(copied_id("up request_id=ab12-7"), "up request_id=ab12-7");
    }

    #[test]
    fn an_id_can_follow_a_color_or_an_escaped_line_break() {
        let text = "a \x1b[32mreq-7\x1b[0m\nb \x1b[1;32mreq-7\nc {\"msg\":\"\\u001b[2mreq-7\\u001b[0m\"}\n\
                    d {\"msg\":\"failed:\\nreq-7\"}\ne 32mreq-7\nf [32mreq-7\ng nreq-7";
        assert_eq!(lines(&one(text, "req-7")), [1, 2, 3, 4]);
    }

    #[test]
    fn the_id_must_stand_on_its_own() {
        let text = "a req-7\nb REQ-7.\nc xreq-7\nd req-77\ne req_7\nf {\"id\":\"req-7\"}\ng req-7";
        assert_eq!(lines(&one(text, "req-7")), [1, 2, 6, 7]);
        assert_eq!(lines(&one(text, "\"req-7\"")), [1, 2, 6, 7]);

        let text = "12:42:07 x\ntook 0.42 s\nport 10.0.0.42\nuser 42\nid:42, ok\n/users/42/a\n1042";
        assert_eq!(lines(&one(text, "42")), [4, 5, 6]);
    }

    #[test]
    fn a_uuid_is_the_same_without_hyphens() {
        let (uuid, hex) = (
            "4bf92f35-77b3-4da6-a3ce-929d0e0e4736",
            "4BF92F3577B34DA6A3CE929D0E0E4736",
        );
        let text = format!(
            "a {uuid}\nb 00-{}-00f067aa-01\nc {hex}0",
            hex.to_lowercase()
        );
        for id in [uuid, hex] {
            assert_eq!(lines(&one(&text, id)), [1, 2]);
        }
    }

    #[test]
    fn an_id_that_is_part_of_a_longer_one_is_not_found() {
        let uuid = "550e8400-e29b-41d4-a716-446655440000";
        let text = format!(
            "a user {uuid} in\n\
             b part a716.2 done\n\
             c mail to a716@example.com\n\
             d retry of request_id=a716-retry\n\
             e x-a716 too\n\
             f req a716 done.\n\
             g [a716] id=a716, a716-\n"
        );
        let r = one(&text, "a716");
        assert_eq!(lines(&r), [6, 7]);
        assert_eq!(r.followed_ids, []);
        for whole in [uuid, &uuid.replace('-', "")] {
            assert_eq!(lines(&one(&text, whole)), [1]);
        }
        // A long id is not a part of another by chance: the span id of a `traceparent` header.
        let text = "a traceparent: 00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01\n";
        assert_eq!(lines(&one(text, "00f067aa0ba902b7")), [1]);
    }

    #[test]
    fn a_missing_id_is_an_error_that_helps() {
        assert_eq!(error("a\nb\n", "ab12"), "no line has the id \"ab12\"");
        assert_eq!(error("a\nb\n", " \"\" "), "the id is empty");
        let error = error("é req=ab12-99f, x\nab12c\n", "ab1");
        assert!(
            error.contains("in 2 places, first in \"ab12-99f\""),
            "{error}"
        );
        assert!(one("é ab12é\n", "ab12").total_entries == 1);
    }

    #[test]
    fn an_id_in_too_many_lines_is_an_error() {
        let text = "INFO a\n".repeat(MAX_ENTRIES + 1);
        let error = error(&text, "info");
        assert!(
            error.starts_with("more than 100,000 log entries"),
            "{error}"
        );
    }

    const CRASH: &str = "\
2026-12-04 14:02:10 INFO start ab12
2026-12-04 14:02:11 ERROR request ab12 failed
java.lang.IllegalStateException: no stock
    at com.acme.Orders.load(Orders.java:42)
    at com.acme.Main.main(Main.java:7)
2026-12-04 14:02:12 WARN slow query
    select *
    where request = 'ab12'
2026-12-04 14:02:13 INFO other
    detail
2026-12-04 14:02:14 INFO done ab12
";

    #[test]
    fn entries_keep_their_lines_together() {
        let r = one(CRASH, "ab12");
        assert_eq!(lines(&r), [1, 2, 6, 11]);
        let crash = &r.entries[1];
        assert!(crash.text.contains("no stock") && !crash.text.contains("Main"));
        assert_eq!(crash.lines, 4);
        assert!(crash.location.as_ref().unwrap().contains("Orders.java:42"));
        assert!(crash.flagged);
        assert_eq!(
            r.entries[2].text,
            "2026-12-04 14:02:12 WARN slow query\n    select *\n    where request = 'ab12'"
        );
        assert_eq!(r.duration_ms, Some(4_000));
        assert!(render_request(&r).contains("+2s  line 6 "));
    }

    #[test]
    fn blocks_do_not_change_the_result() {
        let filler: String = (0..60)
            .map(|i| format!("2026-12-04 14:01:{i:02} INFO x\n    more {i}\n"))
            .collect();
        let text = format!("{filler}{CRASH}{}", filler.replace("14:01", "14:03"));
        // Blocks that are this small can't keep a stack trace whole.
        let no_trace = text.replace("    at com", "    in com");
        for (text, sizes) in [(&no_trace, [1, 2, 3, 7]), (&text, [40, 64, 101, 131])] {
            for id in ["ab12", "7"] {
                let whole = serde_json::to_string(&one(text, id)).unwrap();
                for max_lines in sizes {
                    let blocks = Blocks::new(Cursor::new(text), max_lines);
                    let r = trace_blocks(blocks, id, true, 10_000).unwrap();
                    assert_eq!(serde_json::to_string(&r).unwrap(), whole, "{max_lines}");
                }
            }
        }
    }

    #[test]
    fn json_levels_are_known() {
        let text = r#"{"time":"2026-12-04T14:02:11Z","level":"info","msg":"ok","error":null,"req":"ab12"}
{"time":"2026-12-04T14:02:12Z","level":50,"msg":"boom","req":"ab12"}"#;
        let r = one(text, "ab12");
        let flagged: Vec<bool> = r.entries.iter().map(|e| e.flagged).collect();
        assert_eq!(flagged, [false, true]);
    }

    #[test]
    fn the_budget_keeps_the_ends_and_the_errors() {
        let mut text = String::new();
        for i in 0..2_000 {
            let level = if i == 1_234 { "ERROR" } else { "INFO" };
            text.push_str(&format!("{level} step {i} of ab12\n"));
        }
        let r = trace_request(Cursor::new(&text), "ab12", true, 500).unwrap();
        let shown = lines(&r);
        assert_eq!(shown[..2], [1, 2]);
        assert_eq!(shown[shown.len() - 2..], [1_235, 2_000]);
        assert_eq!(r.omitted_entries, 2_000 - shown.len());
        assert!(r.estimated_tokens <= 500);
        let out = render_request(&r);
        assert!(tokens(out.len()) <= r.estimated_tokens, "{out}");
        assert!(out.contains("  ... 764 entries left out\n"), "{out}");
    }

    #[test]
    fn errors_that_repeat_leave_room_for_what_led_to_them() {
        let mut text = "INFO first ab12\nINFO second ab12\n".to_string();
        text.push_str(&"ERROR again ab12\n".repeat(1_000));
        let r = trace_request(Cursor::new(&text), "ab12", true, 500).unwrap();
        assert_eq!(lines(&r)[..2], [1, 2]);
    }

    #[test]
    fn other_ids_of_the_request_are_followed_once() {
        let text = "\
web req_id=ab12 trace_id=t-77
pay trace_id=t-77 ok
pay trace_id=t-77 req_id=cd34
web req_id=cd34
web req_id=ef56
";
        let r = one(text, "ab12");
        assert_eq!(lines(&r), [1, 2, 3]);
        assert_eq!(r.followed_ids[0].id, "t-77");
        assert_eq!(r.other_ids[0].id, "cd34");

        let r = trace_request(Cursor::new(text), "ab12", false, 10_000).unwrap();
        assert_eq!(lines(&r), [1]);
        assert!(r.followed_ids.is_empty());
        assert_eq!(r.other_ids[0].id, "t-77");
    }

    #[test]
    fn an_id_of_many_requests_is_not_followed() {
        for repeat in [MAX_OTHER_ENTRIES + 1, MAX_ENTRIES + 1] {
            let batch = "INFO trace_id=t-77\n".repeat(repeat);
            let text = format!("{batch}INFO ab12 trace_id=t-77 req_id=r-88\nINFO r-88\n");
            let r = one(&text, "ab12");
            assert_eq!(r.entries[0].line, repeat + 1);
            assert!(r.other_ids.iter().any(|o| o.id == "t-77"));
            // The other one is, unless there are too many to look at.
            assert_eq!(r.total_entries, if repeat > MAX_ENTRIES { 1 } else { 2 });
        }
    }

    #[test]
    fn ids_of_other_names_are_found() {
        for (line, name, id) in [
            ("x trace_id=4bf92f35, y", "trace_id", "4bf92f35"),
            ("x [requestId: 77-a1]", "requestId", "77-a1"),
            (r#"{"X-Request-ID": "4bf9"}"#, "X-Request-ID", "4bf9"),
            (r#"{"log":"{\"traceId\":\"4bf9\"}"}"#, "traceId", "4bf9"),
        ] {
            let expected = OtherId {
                name: name.into(),
                id: id.into(),
            };
            assert_eq!(ids_in(line), [expected], "{line}");
        }
        for line in [
            "trace_id=null",
            "user_id=12345",
            "trace_id 12345",
            "é_reqid",
        ] {
            assert_eq!(ids_in(line), [], "{line}");
        }
    }
}
