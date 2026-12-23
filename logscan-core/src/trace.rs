//! Finding stack traces, so that a crash is one entry and not dozens of lines.
//!
//! A trace is recognized by lines that hardly anything else writes, such as a stack frame. From
//! there, [`find`] looks up for the message and down for the rest:
//!
//! | language            | recognized by                                                      |
//! |---------------------|--------------------------------------------------------------------|
//! | Java, Kotlin, Scala | `at com.acme.Orders.load(Orders.java:42)`, `Caused by: ...`        |
//! | Node                | `at load (/app/orders.js:42:15)`, `[cause]: ...`                   |
//! | Python              | `Traceback (most recent call last):`, `File "orders.py", line 42`  |
//! | Rust                | `thread 'main' panicked at src/main.rs:42:5:`, `stack backtrace:`  |
//!
//! Not every trace is an error. Programs can also log where they are, as Python does with
//! `stack_info=True`. Such a trace is part of the entry above it, and only that says how bad it is.
//!
//! What remains of a trace is its message, the error behind it, and the line of code that caused
//! it: of the frames that aren't in a library, the one closest to the error.
//!
//! The lines of a trace may have a prefix from Docker, Kubernetes or syslog (see
//! [`prefix`](crate::prefix)). `docker compose logs` mixes the lines of several containers, so
//! each container's lines are searched on their own.

use std::borrow::Cow;
use std::collections::HashMap;

use serde::Deserialize;

use crate::header::is_level;
use crate::prefix;
use crate::stamp;
use crate::summary::Severity;

/// How far above its first frame the message of a trace may start.
const MAX_MESSAGE_LINES: usize = 20;
/// A trace never starts more than this many lines above the line it is recognized by: the
/// message, a log line before it, and the source code that Node prints first.
pub(crate) const MAX_LOOK_BACK: usize = MAX_MESSAGE_LINES + 6;
/// A longer trace is cut into several. Endless recursion can fill a stack with thousands of frames.
const MAX_LINES: usize = 5_000;
/// Stands for the message of a trace that has none.
pub(crate) const NO_MESSAGE: &str = "(stack trace without a message)";
/// Words kept of an error and of its cause.
const MAX_WORDS: usize = 50;

const TRACEBACK: &str = "Traceback (most recent call last):";
/// Python's `stack_info=True`: where the program was when it wrote the line above.
const STACK: &str = "Stack (most recent call last):";
const GROUP_TRACEBACK: &str = "+ Exception Group Traceback (most recent call last):";
/// Docker's `json-file` logs have every line of output in an object of its own.
const DOCKER_OBJECT: &str = "{\"log\":\"";

/// A stack trace and its message.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Trace {
    /// Positions of its lines, in order.
    pub lines: Vec<usize>,
    /// Position of the line to read like any other log line. `None` if the trace has only a line
    /// such as `Traceback (most recent call last):`, which says nothing.
    pub head: Option<usize>,
    /// What the lines start with if there is no head, such as `web_1  | `.
    pub prefix: String,
    /// The error, if the head doesn't have it, and its cause.
    pub details: String,
    /// The types of the error and its cause. Traces with different ones never share a pattern.
    pub types: String,
    /// The line of code that caused the error.
    pub location: Option<String>,
    /// Not a list of what a healthy thread is doing, or where a program was when it wrote a line.
    pub is_error: bool,
}

impl Trace {
    /// The error in one line of text.
    pub fn headline(&self, lines: &[&str]) -> String {
        let head = self.head.map_or(self.prefix.as_str(), |i| lines[i]);
        let headline = format!("{} {}", head.trim_end(), self.details);
        match headline.trim() {
            "" => NO_MESSAGE.to_string(),
            headline => headline.to_string(),
        }
    }
}

/// All traces in consecutive lines of a log, ordered by their first line.
pub(crate) fn find(lines: &[&str]) -> Vec<Trace> {
    let mut found = Vec::new();
    for source in sources(lines) {
        source.scan(&mut found);
    }
    found.sort_by_key(|t| t.lines[0]);
    found
}

/// The error in one line, for the lines of one entry. `None` if they aren't a stack trace.
pub(crate) fn headline(entry: &str) -> Option<String> {
    let lines: Vec<&str> = entry.lines().collect();
    Some(find(&lines).first()?.headline(&lines))
}

/// Is this a line that hardly anything but a stack trace has?
pub(crate) fn is_part(line: &str) -> bool {
    evidence(line).is_some() || is_elision(line.trim())
}

/// The last position where a block of lines can end without cutting a trace in two, or `None`.
/// `lines` are the last ones that fit in the block.
pub(crate) fn last_cut(lines: &[&str]) -> Option<usize> {
    // A line this close to the end may belong to a trace that starts in the next block.
    let mut cut = lines.len().checked_sub(MAX_LOOK_BACK + 1)?;
    for trace in find(lines).iter().rev() {
        let last = trace.lines[trace.lines.len() - 1];
        if trace.lines[0] < cut && last >= cut {
            cut = trace.lines[0];
        }
    }
    (cut > 0).then_some(cut)
}

/// What is in front of the program's own output on each line.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Layout {
    Plain,
    /// The name of a container, and maybe a time.
    Named,
    /// A time, and maybe more.
    Stamped,
    /// See [`DOCKER_OBJECT`].
    DockerObject,
}

/// The lines that one program wrote.
struct Source<'a> {
    lines: &'a [&'a str],
    /// Positions in `lines`, or `None` for all of them.
    positions: Option<Vec<usize>>,
    layout: Layout,
}

fn sources<'a>(lines: &'a [&'a str]) -> Vec<Source<'a>> {
    let single = |layout| {
        vec![Source {
            lines,
            positions: None,
            layout,
        }]
    };
    if lines.iter().take(3).any(|l| l.starts_with(DOCKER_OBJECT)) {
        return single(Layout::DockerObject);
    }
    let sample = || lines.iter().step_by(lines.len() / 100 + 1);
    let named = sample().filter(|l| prefix::split_name(l).is_some()).count();
    if named * 2 > sample().count() {
        let mut by_name: HashMap<&str, Vec<usize>> = HashMap::new();
        for (i, line) in lines.iter().enumerate() {
            let name = prefix::split_name(line).map_or("", |(name, _)| name);
            by_name.entry(name).or_default().push(i);
        }
        return by_name
            .into_values()
            .map(|positions| Source {
                lines,
                positions: Some(positions),
                layout: Layout::Named,
            })
            .collect();
    }
    if lines.iter().any(|l| is_stamped_frame(l)) {
        return single(Layout::Stamped);
    }
    single(Layout::Plain)
}

/// Is this a line of a trace behind a time? Usually only the first line of an entry has a time.
/// This runs on every line of most logs, so it rejects nearly all of them early.
fn is_stamped_frame(line: &str) -> bool {
    let bytes = line.as_bytes();
    if !bytes.first().is_some_and(u8::is_ascii_alphanumeric) {
        return false;
    }
    let starts = |i: usize| {
        let rest = bytes[i..].trim_ascii_start();
        rest.starts_with(b"at ") || rest.starts_with(b"File \"")
    };
    let indented = bytes[..bytes.len().min(120)]
        .windows(2)
        .enumerate()
        .any(|(i, w)| w[0] == b' ' && matches!(w[1], b' ' | b'\t') && starts(i));
    // Lines such as `Traceback (most recent call last):` and `Caused by:` end with a colon.
    (indented || line.ends_with(':'))
        && prefix::split_stamp(line).is_some_and(|body| evidence(body).is_some())
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Evidence {
    /// A frame of Java or Node.
    Frame,
    Python,
    Panic,
    /// `Caused by:` on a line of its own, as Rust's `anyhow` writes it.
    Causes,
    RustBacktrace,
}

/// Is this a line that only a trace has?
fn evidence(body: &str) -> Option<Evidence> {
    // Cheap check first: this runs on every line.
    if !matches!(
        body.as_bytes().first()?,
        b' ' | b'\t' | b'a' | b'T' | b't' | b'C' | b'S' | b's'
    ) {
        return None;
    }
    let text = body.trim_start();
    let indented = text.len() < body.len();
    match text.as_bytes().first()? {
        // Node prints the fields of an error in braces that open after its last frame.
        b'a' => {
            Frame::read(text.trim_end().trim_end_matches(" {"), indented).map(|_| Evidence::Frame)
        }
        b'F' if indented => python_frame(text).map(|_| Evidence::Python),
        b'T' => text.starts_with(TRACEBACK).then_some(Evidence::Python),
        b'+' => text
            .starts_with(GROUP_TRACEBACK)
            .then_some(Evidence::Python),
        b't' => (panic_location(text).is_some()).then_some(Evidence::Panic),
        b'C' => (text.trim_end() == "Caused by:").then_some(Evidence::Causes),
        b'S' if text.trim_end() == STACK => Some(Evidence::Python),
        b's' | b'S' => is_backtrace(text).then_some(Evidence::RustBacktrace),
        _ => None,
    }
}

/// How an error is related to the one that is reported.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Relation {
    Reported,
    /// It led to the error before it (Java, Node) or after it (Python).
    Cause,
    /// Python only: it was being handled when the next one happened.
    Handled,
    /// It happened while cleaning up. Not interesting, but part of the trace.
    Suppressed,
}

/// One error with its frames.
#[derive(Debug)]
struct Section {
    relation: Relation,
    error: String,
    best: Option<Frame>,
}

impl Section {
    fn new(relation: Relation, error: &str) -> Self {
        Section {
            relation,
            error: error.trim().to_string(),
            best: None,
        }
    }

    /// Add a frame that is further from the error than the ones before it.
    fn add(&mut self, frame: Frame) {
        if self.best.as_ref().is_none_or(|b| frame.owner < b.owner) {
            self.best = Some(frame);
        }
    }

    /// Add a frame that is closer to the error than the ones before it.
    fn add_closer(&mut self, frame: Frame) {
        if self.best.as_ref().is_none_or(|b| frame.owner <= b.owner) {
            self.best = Some(frame);
        }
    }
}

/// Where a trace starts.
#[derive(Default)]
struct Top {
    start: usize,
    head: Option<usize>,
    /// The error, if it isn't on the head.
    error: String,
    /// The type of the error, if it is on the head.
    head_type: String,
    is_error: bool,
    /// The head has a level such as `INFO`, so this is only an error if the trace names one.
    is_quiet: bool,
}

impl<'a> Source<'a> {
    fn len(&self) -> usize {
        self.positions.as_ref().map_or(self.lines.len(), Vec::len)
    }

    fn position(&self, i: usize) -> usize {
        self.positions.as_ref().map_or(i, |p| p[i])
    }

    fn raw(&self, i: usize) -> &'a str {
        self.lines[self.position(i)]
    }

    /// What the program itself wrote.
    fn body(&self, i: usize) -> Cow<'a, str> {
        let line = self.raw(i);
        match self.layout {
            Layout::Plain => Cow::Borrowed(line),
            Layout::Named => {
                let body = prefix::split_name(line).map_or(line, |(_, body)| body);
                Cow::Borrowed(prefix::split_stamp(body).unwrap_or(body))
            }
            Layout::Stamped => Cow::Borrowed(prefix::split_stamp(line).unwrap_or(line)),
            Layout::DockerObject => docker_output(line).unwrap_or(Cow::Borrowed(line)),
        }
    }

    fn is_blank(&self, i: usize) -> bool {
        self.body(i).trim().is_empty()
    }

    fn evidence(&self, i: usize) -> Option<Evidence> {
        if self.layout == Layout::DockerObject {
            // Unpacking every object would be slow. The text may start with an escaped tab.
            let text = self.raw(i).strip_prefix(DOCKER_OBJECT)?;
            if !text.starts_with([' ', '\\', 'a', 'T', 't', 'C', 'S', 's']) {
                return None;
            }
        }
        evidence(&self.body(i))
    }

    fn scan(&self, found: &mut Vec<Trace>) {
        let mut i = 0;
        let mut floor = 0; // where the trace before it ended
        while i < self.len() {
            let trace = self.evidence(i).and_then(|e| self.read(e, i, floor));
            if let Some((trace, end)) = trace {
                found.push(trace);
                floor = end;
                i = end.max(i + 1);
            } else {
                i += 1;
            }
        }
    }

    /// Read the trace that was recognized by line `at`. Also returns the line after its end.
    fn read(&self, evidence: Evidence, at: usize, floor: usize) -> Option<(Trace, usize)> {
        let (top, sections, end) = match evidence {
            Evidence::Frame => {
                let top = self.message_above(at, floor);
                let (sections, end) = self.read_frames(at, &top.error);
                (top, sections, end)
            }
            Evidence::Python => self.read_python(at, floor),
            Evidence::Panic => self.read_panic(at),
            Evidence::Causes | Evidence::RustBacktrace => self.read_rust_error(at, floor)?,
        };
        let end = end.min(at + MAX_LINES);

        let reported = sections.iter().find(|s| s.relation == Relation::Reported);
        let error = reported.map_or("", |s| s.error.as_str());
        // The error that started it all: the last `Caused by:`, or the first in Python's order.
        let root = sections
            .iter()
            .rfind(|s| matches!(s.relation, Relation::Cause | Relation::Handled))
            // `RuntimeException: SQLException: closed` repeats its cause.
            .filter(|s| !s.error.is_empty() && !error.contains(&s.error))
            .filter(|s| !top.head.is_some_and(|h| self.raw(h).contains(&s.error)));

        let mut details = Vec::new();
        if !error.is_empty() {
            details.push(first_words(error));
        }
        let mut types = match error {
            "" => top.head_type.clone(),
            _ => error_type(error).to_string(),
        };
        if let Some(root) = root {
            let label = if root.relation == Relation::Handled {
                "While handling:"
            } else {
                "Caused by:"
            };
            details.push(format!("{label} {}", first_words(&root.error)));
            types.push(' ');
            types.push_str(error_type(&root.error));
        }

        let is_unnamed = types.trim().is_empty();

        // Closest to the root cause first, unless only another error has frames of the user.
        let by_preference = |s: &&Section| match s.relation {
            Relation::Cause => 0,
            Relation::Reported => 1,
            Relation::Handled => 2,
            Relation::Suppressed => 3,
        };
        let mut ordered: Vec<&Section> = sections.iter().rev().collect();
        ordered.sort_by_key(by_preference);
        let location = ordered
            .into_iter()
            .filter_map(|s| s.best.as_ref())
            .min_by_key(|frame| frame.owner)
            .filter(|frame| frame.owner != Owner::Runtime)
            .map(|frame| frame.text.clone());

        let first = self.raw(top.start);
        let prefix = match self.layout {
            Layout::Plain | Layout::DockerObject => "",
            Layout::Named | Layout::Stamped => &first[..first.len() - self.body(top.start).len()],
        };
        let trace = Trace {
            lines: (top.start..end).map(|i| self.position(i)).collect(),
            head: top.head.map(|i| self.position(i)),
            prefix: if top.head.is_some() { "" } else { prefix }.to_string(),
            details: details.join(" "),
            types,
            location,
            is_error: top.is_error || top.is_quiet && !is_unnamed,
        };
        Some((trace, end))
    }

    /// Find the message of the trace whose first frame is line `at`.
    fn message_above(&self, at: usize, floor: usize) -> Top {
        let lowest = floor.max(at.saturating_sub(MAX_MESSAGE_LINES));
        let orphan = Top {
            start: at,
            is_error: true,
            ..Top::default()
        };
        if at == lowest || self.is_blank(at - 1) {
            return orphan; // the message is missing
        }
        // The message may have several lines. Without a known type, it is the line above.
        let mut message = at - 1;
        for i in (lowest..at).rev() {
            let body = self.body(i);
            if error_start(&body).is_some() {
                message = i;
                break;
            }
            if body.trim().is_empty() || is_log_line(&body) {
                break;
            }
        }

        let body = self.body(message);
        if body.trim_start().starts_with("java.lang.Thread.State:") {
            // A thread dump: `"main" #1 prio=5 ...`, the state, and the frames.
            let start = message.saturating_sub(1).max(floor);
            return Top {
                start,
                head: Some(start),
                ..Top::default()
            };
        }
        let head = Top {
            start: message,
            head: Some(message),
            head_type: error_start(&body)
                .or_else(|| error_inside(&body))
                .map_or("", error_type)
                .to_string(),
            // `console.trace` in Node starts with `Trace: `.
            is_error: !body.starts_with("Trace: ") && !has_quiet_level(&body),
            is_quiet: has_quiet_level(&body),
            ..Top::default()
        };
        if is_log_line(&body) {
            return head;
        }
        // The rest of a message of several lines is left out, except for what the first line says.
        if message > floor && self.reports_error(message - 1) {
            return Top {
                start: message - 1,
                head: Some(message - 1),
                error: body.trim().to_string(),
                ..head
            };
        }
        Top {
            start: self.source_code_above(message, floor),
            ..head
        }
    }

    /// Is this a log line that announces the error on the next line?
    fn reports_error(&self, i: usize) -> bool {
        let body = self.body(i);
        if body.trim().is_empty() || body.starts_with([' ', '\t']) || error_start(&body).is_some() {
            return false;
        }
        let severity = Severity::of(self.raw(i));
        severity.flagged || severity.warning || has_error_level(&body)
    }

    /// Before it exits, Node prints the line that failed: its path, the code, `^` and an empty
    /// line.
    fn source_code_above(&self, message: usize, floor: usize) -> usize {
        for (marker, start) in [(2, 4), (1, 3)] {
            if message < floor + start {
                continue;
            }
            let is_marker = self
                .body(message - marker)
                .trim()
                .bytes()
                .all(|b| b == b'^');
            let path = self.body(message - start);
            if is_marker
                && !self.is_blank(message - marker)
                && path
                    .trim_end()
                    .rsplit_once(':')
                    .is_some_and(|(_, n)| is_number(n))
            {
                return message - start;
            }
        }
        message
    }

    /// Read frames of Java or Node from line `at` on.
    fn read_frames(&self, at: usize, error: &str) -> (Vec<Section>, usize) {
        let mut sections = vec![Section::new(Relation::Reported, error)];
        let mut i = at;
        let mut in_object = false; // Node prints the fields of an error as `{ ... }`
        while i < self.len() && i < at + MAX_LINES {
            let body = self.body(i);
            let text = body.trim();
            let indented = body.starts_with([' ', '\t']);
            if let Some(frame) = Frame::read(text.trim_end_matches(" {"), indented) {
                sections.last_mut().expect("never empty").add(frame);
                in_object |= text.ends_with(" {");
            } else if let Some((relation, error)) = linked_error(text) {
                let Some(next) = self.next_frame(i, in_object) else {
                    break;
                };
                sections.push(Section::new(relation, error.trim_end_matches(" {")));
                i = next;
                continue;
            } else if in_object {
                if text.starts_with('}') && !indented {
                    in_object = false;
                } else if !indented {
                    break;
                }
            } else if !(is_elision(text) || indented && text.starts_with("- ")) {
                break;
            }
            i += 1;
        }
        if i + 1 < self.len() && self.is_blank(i) && self.body(i + 1).starts_with("Node.js v") {
            i += 2;
        }
        (sections, i)
    }

    /// The first frame after the error on line `at`, whose message may have several lines.
    fn next_frame(&self, at: usize, in_object: bool) -> Option<usize> {
        let end = self.len().min(at + 1 + MAX_MESSAGE_LINES);
        for i in at + 1..end {
            let body = self.body(i);
            if Frame::read(body.trim(), true).is_some() || is_elision(body.trim()) {
                return Some(i);
            }
            if is_log_line(&body) {
                break;
            }
        }
        // An error without frames of its own.
        in_object.then_some(at + 1)
    }

    fn read_python(&self, at: usize, floor: usize) -> (Top, Vec<Section>, usize) {
        let mut top = Top {
            start: at,
            is_error: true,
            ..Top::default()
        };
        let above = at.checked_sub(1).filter(|i| *i >= floor);
        let first = self.body(at);
        if first.trim_end() == STACK {
            top.is_error = false;
            if let Some(i) = above.filter(|i| !self.is_blank(*i)) {
                (top.start, top.head) = (i, Some(i));
            }
            let (section, end) = self.read_stack(at, at + MAX_LINES);
            return (top, vec![section], end);
        }
        if first.trim_start().starts_with("File ") {
            // `ERROR Traceback (most recent call last):`
            if let Some(i) = above.filter(|i| self.body(*i).trim_end().ends_with(TRACEBACK)) {
                (top.start, top.head) = (i, Some(i));
            }
        } else if let Some(mut i) = above.filter(|i| self.reports_error(*i)) {
            // `asyncio` describes the task on a line of its own.
            if i > floor && self.body(i).starts_with("future: <") && self.reports_error(i - 1) {
                i -= 1;
            }
            (top.start, top.head) = (i, Some(i));
        }

        // In Python's order, the error that is reported comes last.
        let mut sections: Vec<Section> = Vec::new();
        let mut i = at;
        loop {
            let (section, end) = self.read_traceback(i, at + MAX_LINES);
            i = end;
            sections.push(section);
            // An empty line, how the errors are related, an empty line, and the next traceback.
            // The system journal leaves out empty lines.
            let after_blank = |i: usize| i + usize::from(i < self.len() && self.is_blank(i));
            let link = after_blank(i);
            let next = after_blank(link + 1);
            if next >= self.len() {
                break;
            }
            let relation = if self
                .body(link)
                .contains("direct cause of the following exception")
            {
                Relation::Cause
            } else if self.body(link).contains("another exception occurred") {
                Relation::Handled
            } else {
                break;
            };
            if self.evidence(next) != Some(Evidence::Python) {
                break;
            }
            sections.last_mut().expect("just added").relation = relation;
            i = next;
        }
        // With `stack_info=True`, an error is followed by where it was logged.
        if i < self.len() && self.body(i).trim_end() == STACK {
            i = self.read_stack(i, at + MAX_LINES).1;
        }
        // Only what led directly to the last error matters: other errors were handled.
        let last = sections.len() - 1;
        let linked = sections[..last]
            .iter()
            .rposition(|s| s.relation != Relation::Cause)
            .map_or(0, |handled| (handled + 1).min(last.saturating_sub(1)));
        sections.drain(..linked);
        sections.reverse();
        (top, sections, i)
    }

    /// Read the frames below [`STACK`] on line `at`. Unlike a traceback, no error follows.
    fn read_stack(&self, at: usize, limit: usize) -> (Section, usize) {
        let mut section = Section::new(Relation::Reported, "");
        let mut i = at + 1;
        while i < self.len() && i < limit {
            let body = self.body(i);
            if !body.starts_with("  ") || body.trim().is_empty() {
                break;
            }
            if let Some(frame) = python_frame(body.trim()) {
                section.add_closer(frame);
            }
            i += 1;
        }
        (section, i)
    }

    /// Read the frames that start on line `at`, and the error below them.
    fn read_traceback(&self, at: usize, limit: usize) -> (Section, usize) {
        let mut section = Section::new(Relation::Reported, "");
        let first = self.body(at);
        let grouped = first.trim_start().starts_with('+');
        // A group of errors is drawn with `|` and `+` in the margin.
        let content = |body: &str| -> (usize, String) {
            let text = if grouped {
                body.trim_start().trim_start_matches(['|', '+', '-'])
            } else {
                body
            };
            let trimmed = text.trim_start();
            (text.len() - trimmed.len(), trimmed.trim_end().to_string())
        };
        let (mut margin, text) = content(&first);
        let mut i = at + 1;
        if text.starts_with("File ") {
            margin = margin.saturating_sub(2);
            i = at;
        }
        while i < self.len() && i < limit {
            let body = self.body(i);
            if grouped && !body.trim_start().starts_with(['|', '+']) {
                break;
            }
            let (indent, text) = content(&body);
            if text.is_empty() && !grouped {
                break;
            }
            if indent > margin {
                if let Some(frame) = python_frame(&text) {
                    section.add_closer(frame);
                }
            } else if section.error.is_empty() && !text.starts_with(TRACEBACK) {
                if !is_python_error(&text) {
                    break; // the traceback was cut off
                }
                section.error = text;
                if !grouped {
                    return (section, i + 1);
                }
            }
            i += 1;
        }
        (section, i)
    }

    fn read_panic(&self, at: usize) -> (Top, Vec<Section>, usize) {
        let first = self.body(at);
        let (place, old_format) = panic_location(first.trim()).expect("recognized by it");
        let mut i = at + 1;
        let mut error = String::new();
        if !old_format && i < self.len() && !self.is_blank(i) {
            error = self.body(i).trim().to_string();
            i += 1;
        }
        // The message may have several lines. Its end is only certain if a note follows.
        let is_note = |i: usize| {
            let body = self.body(i);
            body.starts_with("note: ") || is_backtrace(&body)
        };
        let limit = self.len().min(i + MAX_MESSAGE_LINES);
        let note = (i..limit)
            .take_while(|&j| !is_log_line(&self.body(j)))
            .find(|&j| is_note(j));
        i = note.unwrap_or_else(|| {
            (i..limit)
                .find(|&j| !self.body(j).starts_with(' ') || self.is_blank(j))
                .unwrap_or(limit)
        });

        let mut section = Section::new(Relation::Reported, &error);
        section.best = Some(Frame {
            text: place.to_string(),
            owner: rust_owner("", place),
        });
        if i < self.len() && is_backtrace(&self.body(i)) {
            i = self.read_backtrace(i + 1, &mut section);
        }
        while i < self.len() && self.body(i).starts_with("note: ") {
            i += 1;
        }
        let top = Top {
            start: at,
            head: Some(at),
            is_error: true,
            ..Top::default()
        };
        (top, vec![section], i)
    }

    /// Read what `anyhow` prints: the error, its causes, and maybe a backtrace.
    fn read_rust_error(&self, at: usize, floor: usize) -> Option<(Top, Vec<Section>, usize)> {
        let above = |i: usize| i.checked_sub(1).filter(|i| *i >= floor);
        let mut head = above(at)?;
        if self.is_blank(head) {
            head = above(head)?;
        }
        if self.is_blank(head) {
            return None;
        }
        let mut sections = vec![Section::new(Relation::Reported, "")];
        let mut i = at;
        if self.evidence(at) == Some(Evidence::Causes) {
            i += 1;
            while i < self.len() && i < at + MAX_LINES {
                let body = self.body(i);
                if !body.starts_with("    ") || body.trim().is_empty() {
                    break;
                }
                let text = body.trim();
                let numbered = text.split_once(": ").filter(|(n, _)| is_number(n));
                let text = numbered.map_or(text, |(_, text)| text);
                // A line without a number after one that has it continues that message.
                if numbered.is_some() || sections.len() == 1 {
                    sections.push(Section::new(Relation::Cause, text));
                }
                i += 1;
            }
            if sections.len() == 1 {
                return None;
            }
            if i + 1 < self.len() && self.is_blank(i) && is_backtrace(&self.body(i + 1)) {
                i += 1;
            }
        }
        if i < self.len() && is_backtrace(&self.body(i)) {
            let start = i + 1;
            i = self.read_backtrace(start, &mut sections[0]);
            if i == start && sections.len() == 1 {
                return None;
            }
        }
        let top = Top {
            start: head,
            head: Some(head),
            is_error: !has_quiet_level(&self.body(head)),
            is_quiet: has_quiet_level(&self.body(head)),
            ..Top::default()
        };
        Some((top, sections, i))
    }

    /// Read `4: app::orders::load` and `at ./src/orders.rs:42:5` lines from line `i` on.
    fn read_backtrace(&self, mut i: usize, section: &mut Section) -> usize {
        let start = i;
        let mut name = String::new();
        while i < self.len() && i < start + MAX_LINES {
            let body = self.body(i);
            let text = body.trim();
            if !body.starts_with(' ') {
                break;
            }
            if let Some(path) = text.strip_prefix("at ") {
                section.add(Frame {
                    text: format!("{name} ({path})"),
                    owner: rust_owner(&name, path),
                });
                name.clear();
            } else if let Some((_, next)) = text.split_once(": ").filter(|(n, _)| is_number(n)) {
                section.add_unplaced(&name);
                name = next.trim().to_string();
            } else {
                break;
            }
            i += 1;
        }
        section.add_unplaced(&name);
        i
    }
}

impl Section {
    /// Add a frame of a Rust program that was built without line numbers.
    fn add_unplaced(&mut self, name: &str) {
        // Without `::` it is a function of the operating system.
        if name.contains("::") {
            self.add(Frame {
                text: name.to_string(),
                owner: rust_owner(name, ""),
            });
        }
    }
}

/// Whose code a frame is in, most interesting first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Owner {
    User,
    Library,
    /// The language itself.
    Runtime,
}

#[derive(Debug, Clone, PartialEq)]
struct Frame {
    text: String,
    owner: Owner,
}

impl Frame {
    /// Read a frame of Java or Node, such as `at com.acme.Orders.load(Orders.java:42)`.
    fn read(text: &str, indented: bool) -> Option<Frame> {
        let call = text.strip_prefix("at ")?.trim();
        let Some((name, rest)) = call.split_once('(') else {
            // `at file:///app/main.js:3:1`
            let place = call.strip_prefix("async ").unwrap_or(call);
            return (indented && has_line_and_column(place)).then(|| Frame {
                text: place.to_string(),
                owner: node_owner(place),
            });
        };
        if name.ends_with(' ') {
            // `at async Orders.load [as run] (/app/orders.js:42:15)`
            let place = rest.strip_suffix(')')?;
            let known = has_line_and_column(place)
                || matches!(place, "<anonymous>" | "native")
                || place.starts_with("index ");
            return (known && indented).then(|| Frame {
                text: call.strip_prefix("async ").unwrap_or(call).to_string(),
                owner: node_owner(place),
            });
        }

        // `at java.base/java.util.List.get(List.java:42) ~[app.jar:1.0]`
        let (place, after) = rest.split_once(')')?;
        let name = name.rsplit_once('/').map_or(name, |(_, name)| name);
        let known = matches!(place, "Native Method" | "Unknown Source" | "<generated>")
            || place
                .rsplit_once(':')
                .is_some_and(|(file, line)| file.contains('.') && is_number(line))
            || (indented
                && [".java", ".kt", ".scala", ".groovy"]
                    .iter()
                    .any(|e| place.ends_with(e)));
        let valid = name.contains('.') && !name.contains(char::is_whitespace);
        if !known || !valid || !(after.is_empty() || after.starts_with([' ', '['])) {
            return None;
        }
        Some(Frame {
            text: format!("{name}({place})"),
            owner: java_owner(name, place),
        })
    }
}

fn java_owner(name: &str, place: &str) -> Owner {
    const RUNTIME: &[&str] = &[
        "java.",
        "javax.",
        "jdk.",
        "sun.",
        "com.sun.",
        "kotlin.",
        "kotlinx.",
        "scala.",
        "groovy.",
        "org.codehaus.groovy.",
        "clojure.",
        "dalvik.",
    ];
    const LIBRARIES: &[&str] = &[
        "akka.",
        "android.",
        "androidx.",
        "ch.qos.logback.",
        "com.amazonaws.",
        "com.datastax.",
        "com.fasterxml.",
        "com.github.benmanes.",
        "com.google.",
        "com.microsoft.",
        "com.mongodb.",
        "com.mysql.",
        "com.netflix.",
        "com.rabbitmq.",
        "com.zaxxer.",
        "feign.",
        "freemarker.",
        "graphql.",
        "io.grpc.",
        "io.ktor.",
        "io.lettuce.",
        "io.micrometer.",
        "io.micronaut.",
        "io.netty.",
        "io.opentelemetry.",
        "io.quarkus.",
        "io.r2dbc.",
        "io.reactivex.",
        "io.smallrye.",
        "io.undertow.",
        "io.vertx.",
        "jakarta.",
        "junit.",
        "liquibase.",
        "net.bytebuddy.",
        "net.sf.",
        "ognl.",
        "okhttp3.",
        "okio.",
        "oracle.",
        "org.apache.",
        "org.aspectj.",
        "org.eclipse.",
        "org.elasticsearch.",
        "org.flywaydb.",
        "org.glassfish.",
        "org.gradle.",
        "org.h2.",
        "org.hibernate.",
        "org.jboss.",
        "org.jetbrains.",
        "org.jooq.",
        "org.junit.",
        "org.mariadb.",
        "org.mockito.",
        "org.mybatis.",
        "org.postgresql.",
        "org.quartz.",
        "org.slf4j.",
        "org.springframework.",
        "org.testng.",
        "org.thymeleaf.",
        "org.yaml.",
        "play.",
        "reactor.",
        "redis.clients.",
        "retrofit2.",
        "rx.",
        "software.amazon.",
        "zio.",
    ];
    let starts_with_any = |list: &[&str]| list.iter().any(|p| name.starts_with(p));
    // Classes with `$$` are made while the program runs, as is `$Proxy12`.
    let generated = place == "<generated>" || name.contains("$$") || name.contains("$Proxy");
    if generated || starts_with_any(RUNTIME) {
        Owner::Runtime
    } else if starts_with_any(LIBRARIES) {
        Owner::Library
    } else {
        Owner::User
    }
}

fn node_owner(place: &str) -> Owner {
    if place.contains("node_modules") {
        Owner::Library
    } else if place.starts_with("node:")
        || place.starts_with("internal/")
        // Before Node 16, its own modules had no `node:` in front.
        || !place.contains(['/', '\\'])
    {
        Owner::Runtime
    } else {
        Owner::User
    }
}

/// Read `File "/app/orders.py", line 42, in load`.
fn python_frame(text: &str) -> Option<Frame> {
    let (path, rest) = text.strip_prefix("File \"")?.split_once("\", line ")?;
    let (line, function) = match rest.trim_end().split_once(", in ") {
        Some((line, function)) => (line, function),
        None => (rest.trim_end(), ""),
    };
    if !is_number(line) {
        return None;
    }
    let slashed = path.replace('\\', "/").to_ascii_lowercase();
    let owner = if slashed.contains("/site-packages/") || slashed.contains("/dist-packages/") {
        Owner::Library
    } else if slashed.starts_with("<frozen")
        || slashed.contains("/lib/python")
        || (slashed.contains("/python") && slashed.contains("/lib/"))
    {
        Owner::Runtime
    } else {
        Owner::User
    };
    let text = match function {
        "" | "<module>" => format!("{path}:{line}"),
        _ => format!("{function} ({path}:{line})"),
    };
    Some(Frame { text, owner })
}

/// The last line of a traceback: `KeyError: 'id'`, or `app.errors.NotFound`.
fn is_python_error(text: &str) -> bool {
    let name = text.split(':').next().unwrap_or_default();
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | '<' | '>'))
        // The message of a group: `ExceptionGroup: 2 errors (2 sub-exceptions)`
        && (text.len() == name.len() || text[name.len()..].starts_with(": ") || text.ends_with(':'))
}

/// Where a Rust program panicked, and whether the message is on the same line, as it was before
/// Rust 1.73.
fn panic_location(text: &str) -> Option<(&str, bool)> {
    let (_, rest) = text.strip_prefix("thread '")?.split_once(" panicked at ")?;
    let rest = rest.trim_end();
    match rest.strip_suffix(':') {
        Some(place) if has_line_and_column(place) => Some((place, false)),
        _ => {
            let (_, place) = rest.rsplit_once(", ")?;
            has_line_and_column(place).then_some((place, true))
        }
    }
}

fn is_backtrace(line: &str) -> bool {
    line.trim().eq_ignore_ascii_case("stack backtrace:")
}

fn rust_owner(name: &str, path: &str) -> Owner {
    let path = path.replace('\\', "/");
    let name = name.trim_start_matches(['<', '&']);
    if path.starts_with("/rustc/")
        || path.contains("/library/std/")
        || path.contains("/library/core/")
        || path.contains("/library/alloc/")
        || path.contains("/rustlib/src/")
        || ["std::", "core::", "alloc::", "rust_begin_unwind", "__rust"]
            .iter()
            .any(|p| name.starts_with(p))
    {
        Owner::Runtime
    } else if path.contains("/.cargo/")
        || path.contains("/registry/src/")
        || path.contains("/cargo/git/")
    {
        Owner::Library
    } else {
        Owner::User
    }
}

/// `Caused by: ...` and the like, in Java and Node.
fn linked_error(text: &str) -> Option<(Relation, &str)> {
    [
        ("Caused by: ", Relation::Cause),
        ("Wrapped by: ", Relation::Suppressed),
        ("Suppressed: ", Relation::Suppressed),
        ("[cause]: ", Relation::Cause),
    ]
    .into_iter()
    .find_map(|(label, relation)| Some((relation, text.strip_prefix(label)?)))
}

/// `... 23 more`, `... 11 common frames omitted`
fn is_elision(text: &str) -> bool {
    text.strip_prefix("... ")
        .and_then(|rest| rest.split_once(' '))
        .is_some_and(|(n, _)| is_number(n))
}

/// The error at the start of a line, if there is one: `java.io.IOException: closed`, but not
/// `Error while closing`.
fn error_start(body: &str) -> Option<&str> {
    let mut text = body.trim();
    if let Some(rest) = text.strip_prefix("Exception in thread \"") {
        text = rest.split_once("\" ")?.1;
    }
    text = text.strip_prefix("Uncaught ").unwrap_or(text);
    is_error_type(error_type(text), text).then_some(text)
}

/// The error inside a log line: `ERROR request failed TypeError: x is not a function`.
fn error_inside(body: &str) -> Option<&str> {
    let mut rest = body;
    while let Some((_, after)) = rest.split_once(' ') {
        rest = after;
        if rest.starts_with(|c: char| c.is_ascii_alphabetic())
            && is_error_type(error_type(rest), rest)
        {
            return Some(rest);
        }
    }
    None
}

/// `java.io.IOException` in `java.io.IOException: closed`
fn error_type(error: &str) -> &str {
    let end = error
        .find(|c: char| c == ':' || c.is_whitespace())
        .unwrap_or(error.len());
    &error[..end]
}

fn is_error_type(name: &str, text: &str) -> bool {
    let after = &text[name.len()..];
    // Node writes the code of an error between its type and `:`, as in `Error [ERR_X]: ...`.
    let complete = after.is_empty() || after.starts_with(':') || after.starts_with(" [");
    let last = name.rsplit(['.', '$', '/']).next().unwrap_or_default();
    complete
        && name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.$/".contains(&b))
        && last.starts_with(|c: char| c.is_ascii_uppercase())
        && (["Error", "Exception", "Throwable", "Failure", "Fault"]
            .iter()
            .any(|suffix| last.ends_with(suffix))
            || name.matches('.').count() >= 2)
        // `ERROR: ...` is a level.
        && last.bytes().any(|b| b.is_ascii_lowercase())
}

/// Does this look like the first line of a log entry? The rest of a message doesn't.
fn is_log_line(body: &str) -> bool {
    if body.starts_with([' ', '\t']) || body.is_empty() {
        return false;
    }
    body.starts_with('{') && body.trim_end().ends_with('}')
        || stamp::strip(body.trim_start_matches('[')).is_some()
        || level(body).is_some()
}

/// The level near the start of a line. Only in capitals or brackets: `error` is also a word.
fn level(body: &str) -> Option<&str> {
    body.split_whitespace().take(6).find(|word| {
        let name = word.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        let marked =
            name.len() > 1 && name.bytes().all(|b| b.is_ascii_uppercase()) || word.starts_with('[');
        marked && is_level(word)
    })
}

/// Levels that mean an error, but don't contain a word that every line is searched for.
fn has_error_level(body: &str) -> bool {
    level(body).is_some_and(|word| {
        let word = word.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        ["err", "crit", "alert", "emerg", "severe"]
            .iter()
            .any(|l| l.eq_ignore_ascii_case(word))
    })
}

/// Levels that mean that nothing is wrong.
fn has_quiet_level(body: &str) -> bool {
    level(body).is_some_and(|word| {
        let word = word.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        ["trace", "debug", "info", "information", "notice", "verbose"]
            .iter()
            .any(|l| l.eq_ignore_ascii_case(word))
    })
}

fn docker_output(line: &str) -> Option<Cow<'_, str>> {
    #[derive(Deserialize)]
    struct Object<'a> {
        #[serde(borrow)]
        log: Cow<'a, str>,
    }
    let object: Object = serde_json::from_str(line).ok()?;
    Some(match object.log {
        Cow::Borrowed(s) => Cow::Borrowed(s.trim_end_matches(['\r', '\n'])),
        Cow::Owned(s) => Cow::Owned(s.trim_end_matches(['\r', '\n']).to_string()),
    })
}

/// `...:42:15`
fn has_line_and_column(place: &str) -> bool {
    let mut parts = place.rsplitn(3, ':');
    parts.next().is_some_and(is_number)
        && parts.next().is_some_and(is_number)
        && parts.next().is_some_and(|path| !path.is_empty())
}

fn is_number(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn first_words(s: &str) -> String {
    s.split_whitespace()
        .take(MAX_WORDS)
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The error, the location, and the number of lines of every trace.
    fn read(text: &str) -> Vec<(String, String, usize)> {
        let lines: Vec<&str> = text.lines().collect();
        find(&lines)
            .iter()
            .map(|t| {
                let location = t.location.clone().unwrap_or_default();
                (t.headline(&lines), location, t.lines.len())
            })
            .collect()
    }

    #[track_caller]
    fn assert_trace(text: &str, headline: &str, location: &str) {
        let whole = text.lines().count();
        let expected = (headline.to_string(), location.to_string(), whole);
        assert_eq!(read(text), std::slice::from_ref(&expected));
        // Also between other lines.
        let found = read(&format!(
            "12:00:00 INFO up\n{text}\n12:00:01 INFO still up\n"
        ));
        assert_eq!(found, [expected]);
    }

    const JAVA: &str = "\
2026-12-04 14:02:11 ERROR [http-1] c.a.Orders - request 7 failed
java.lang.IllegalStateException: could not load order 7
\tat com.acme.Orders.wrap(Orders.java:51)
\tat org.springframework.web.Servlet.service(Servlet.java:897)
\tat java.base/java.lang.Thread.run(Thread.java:1583)
Caused by: java.sql.SQLException: timeout
after 30 s
\tat com.zaxxer.hikari.Pool.get(Pool.java:12) ~[HikariCP-5.0.jar!/:na]
\tat com.acme.Db$Query.run(Db.java:88)
\tat com.acme.Orders.wrap(Orders.java:47)
\tSuppressed: java.io.IOException: closed
\t\tat com.acme.Db.close(Db.java:99)
\t\t... 3 more
\t... 23 common frames omitted";

    #[test]
    fn java() {
        assert_trace(
            JAVA,
            "2026-12-04 14:02:11 ERROR [http-1] c.a.Orders - request 7 failed \
             java.lang.IllegalStateException: could not load order 7 \
             Caused by: java.sql.SQLException: timeout",
            "com.acme.Db$Query.run(Db.java:88)",
        );
        assert_trace(
            "Exception in thread \"main\" java.util.NoSuchElementException\n\
             \tat java.util.ArrayList$Itr.next(ArrayList.java:1052)\n\
             \tat com.acme.App.main(App.java:3)",
            "Exception in thread \"main\" java.util.NoSuchElementException",
            "com.acme.App.main(App.java:3)",
        );
        // The error is on the log line, and only libraries have frames.
        assert_trace(
            "ERROR worker died org.apache.kafka.common.KafkaException: no brokers\n\
             \tat java.util.Optional.get(Optional.java:1)\n\
             \tat org.apache.kafka.Client.poll(Client.java:5)",
            "ERROR worker died org.apache.kafka.common.KafkaException: no brokers",
            "org.apache.kafka.Client.poll(Client.java:5)",
        );
    }

    #[test]
    fn the_root_cause_without_frames_of_the_user_is_blamed_on_the_caller() {
        let trace = "java.lang.RuntimeException: java.net.ConnectException: refused\n\
             \tat com.acme.Http.get(Http.java:9)\n\
             Caused by: java.net.ConnectException: refused\n\
             \tat java.base/java.net.Socket.connect(Socket.java:1)\n\
             \t... 1 more";
        assert_trace(
            trace,
            "java.lang.RuntimeException: java.net.ConnectException: refused",
            "com.acme.Http.get(Http.java:9)",
        );
    }

    #[test]
    fn node() {
        assert_trace(
            "/app/src/orders.js:42\n    return order.id;\n                 ^\n\n\
             TypeError: Cannot read properties of undefined (reading 'id')\n\
             \x20   at Array.map (<anonymous>)\n\
             \x20   at async Orders.load [as run] (/app/src/orders.js:42:15)\n\
             \x20   at process.processTicksAndRejections (node:internal/process/task_queues:95:5)\n\
             \nNode.js v22.1.0",
            "TypeError: Cannot read properties of undefined (reading 'id')",
            "Orders.load [as run] (/app/src/orders.js:42:15)",
        );
        assert_trace(
            "Error: cart failed\n\
             \x20   at Cart.total (C:\\app\\cart.js:4:60)\n\
             \x20   at C:\\app\\main.js:1:2 {\n\
             \x20 code: 'E_CART',\n\
             \x20 [cause]: Error: connect ECONNREFUSED 10.0.0.1:5432\n\
             \x20     at Pool.connect (C:\\app\\node_modules\\pg\\index.js:1:9)\n\
             \x20     at open (C:\\app\\db.js:7:3) {\n\
             \x20   errno: -111\n\
             \x20 }\n\
             }",
            "Error: cart failed Caused by: Error: connect ECONNREFUSED 10.0.0.1:5432",
            "open (C:\\app\\db.js:7:3)",
        );
        // The first frame is also the last one.
        assert_trace(
            "Error: connect ECONNREFUSED 10.0.0.1:5432\n\
             \x20   at TCPConnectWrap.afterConnect [as oncomplete] (node:net:1555:16) {\n\
             \x20 errno: -111,\n\
             \x20 code: 'ECONNREFUSED'\n\
             }",
            "Error: connect ECONNREFUSED 10.0.0.1:5432",
            "",
        );
    }

    #[test]
    fn python() {
        let first = "Traceback (most recent call last):\n\
             \x20 File \"/app/orders.py\", line 5, in load\n\
             \x20   return db[i]\n\
             \x20          ~~^^^\n\
             \x20 File \"/usr/lib/python3.12/json/decoder.py\", line 337, in decode\n\
             KeyError: 'a'\n";
        let second = "Traceback (most recent call last):\n\
             \x20 File \"/app/main.py\", line 9, in <module>\n\
             \x20 [Previous line repeated 995 more times]\n\
             app.NotFound: order a";
        assert_trace(first.trim_end(), "KeyError: 'a'", "load (/app/orders.py:5)");
        assert_trace(
            &format!(
                "ERROR shop: failed\n{first}\nThe above exception was the direct cause of the \
                 following exception:\n\n{second}"
            ),
            "ERROR shop: failed app.NotFound: order a Caused by: KeyError: 'a'",
            "load (/app/orders.py:5)",
        );
        assert_trace(
            &format!(
                "{first}\nDuring handling of the above exception, another exception \
                 occurred:\n\n{second}"
            ),
            "app.NotFound: order a While handling: KeyError: 'a'",
            "/app/main.py:9",
        );
    }

    #[test]
    fn python_groups() {
        assert_trace(
            "  + Exception Group Traceback (most recent call last):\n\
             \x20 |   File \"/app/main.py\", line 25, in <module>\n\
             \x20 |     raise group\n\
             \x20 | ExceptionGroup: two (2 sub-exceptions)\n\
             \x20 +-+---------------- 1 ----------------\n\
             \x20   | Traceback (most recent call last):\n\
             \x20   |   File \"/app/main.py\", line 7, in work\n\
             \x20   | ValueError: a\n\
             \x20   +------------------------------------",
            "ExceptionGroup: two (2 sub-exceptions)",
            "work (/app/main.py:7)",
        );
    }

    #[test]
    fn rust() {
        assert_trace(
            "thread 'main' panicked at src/main.rs:42:5:\n\
             index out of bounds: the len is 3 but the index is 7\n\
             stack backtrace:\n\
             \x20  0: rust_begin_unwind\n\
             \x20            at /rustc/abc/library/std/src/panicking.rs:665:5\n\
             \x20  1: app::load\n\
             \x20            at ./src/load.rs:1:5\n\
             note: Some details are omitted, run with `RUST_BACKTRACE=full`.",
            "thread 'main' panicked at src/main.rs:42:5: index out of bounds: the len is 3 but \
             the index is 7",
            "src/main.rs:42:5",
        );
        assert_trace(
            "thread '<unnamed>' (71) panicked at /home/me/.cargo/registry/src/x/a.rs:1:2:\n\
             assertion `left == right` failed\n  left: 1\n right: 2\n\
             note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace",
            "thread '<unnamed>' (71) panicked at /home/me/.cargo/registry/src/x/a.rs:1:2: \
             assertion `left == right` failed",
            "/home/me/.cargo/registry/src/x/a.rs:1:2",
        );
        // Before Rust 1.73, and without a note.
        assert_trace(
            "thread 'main' panicked at 'no, not found', src/main.rs:3:4",
            "thread 'main' panicked at 'no, not found', src/main.rs:3:4",
            "src/main.rs:3:4",
        );
        assert_trace(
            "Error: starting up\n\nCaused by:\n    0: reading config\n    1: no such file\n\n\
             Stack backtrace:\n   0: anyhow::error::from\n\
             \x20            at /home/me/.cargo/registry/src/x/anyhow/src/lib.rs:1:1\n\
             \x20  1: shop::cfg\n             at ./src/main.rs:3:65\n   2: main",
            "Error: starting up Caused by: no such file",
            "shop::cfg (./src/main.rs:3:65)",
        );
    }

    #[test]
    fn prefixes() {
        let with = |prefix: &str| -> String {
            JAVA.lines()
                .map(|line| format!("{prefix}{line}\n"))
                .collect()
        };
        for prefix in [
            "web_1  | ",
            "\u{1b}[36mweb-1  | \u{1b}[0m",
            "[pod/web-7d9f/app] ",
            "web_1  | 2026-12-04T14:02:11.123456789Z ",
            "2026-12-04T14:02:11.123456789Z ",
            "2026-12-04T14:02:11.123456789Z stderr F ",
            "Dec  4 14:02:11 host app[71]: ",
        ] {
            let found = read(&with(prefix));
            assert_eq!(found.len(), 1, "{prefix}: {found:?}");
            let (headline, location, lines) = &found[0];
            assert!(headline.starts_with(prefix.trim_end()), "{headline}");
            assert!(headline.ends_with("Caused by: java.sql.SQLException: timeout"));
            assert_eq!(location, "com.acme.Db$Query.run(Db.java:88)");
            assert_eq!(*lines, JAVA.lines().count());
        }
        let docker: String = JAVA
            .lines()
            .map(|line| {
                let log = serde_json::json!(format!("{line}\n"));
                format!("{{\"log\":{log},\"stream\":\"stderr\",\"time\":\"x\"}}\n")
            })
            .collect();
        assert_eq!(read(&docker).len(), 1);
        assert_eq!(read(&docker)[0].1, "com.acme.Db$Query.run(Db.java:88)");
    }

    /// Groups and Rust errors have no frames that look like those of other languages.
    #[test]
    fn a_time_may_be_in_front_of_any_trace() {
        let group = "\
ERROR job failed
  + Exception Group Traceback (most recent call last):
  |   File \"/app/jobs.py\", line 7, in run
  |     raise ExceptionGroup(\"many\", errors)
  | ExceptionGroup: many (1 sub-exception)
  +-+---------------- 1 ----------------
    | ValueError: bad id
    +------------------------------------
";
        let anyhow = "\
Error: could not load config

Caused by:
    0: open file
    1: No such file or directory (os error 2)
";
        for text in [group, anyhow] {
            let plain = read(text);
            assert_eq!(plain.len(), 1, "{plain:?}");
            for prefix in [
                "2026-12-04T14:02:11.123456789Z ",
                "2026-12-04T14:02:11.123456789Z stderr F ",
                "Dec  4 14:02:11 host app[71]: ",
            ] {
                let lines = text.lines().map(|line| format!("{prefix}{line}\n"));
                let (error, location, n) = plain[0].clone();
                let expected = [(format!("{prefix}{error}"), location, n)];
                assert_eq!(read(&lines.collect::<String>()), expected);
            }
        }
    }

    /// Editors and other tools remove the space at the end of `app[71]: `, and the system journal
    /// leaves out empty lines.
    #[test]
    fn empty_lines_may_be_shorter_or_missing() {
        let text = "\
Traceback (most recent call last):
  File \"/app/orders.py\", line 4, in load
KeyError: 'id'

The above exception was the direct cause of the following exception:

Traceback (most recent call last):
  File \"/app/orders.py\", line 9, in handle
RuntimeError: no order
";
        for prefix in [
            "",
            "2026-12-04T14:02:11Z ",
            "2026-12-04T14:02:11Z stdout F ",
            "Dec  4 14:02:11 host app[71]: ",
            "[pod/web-7d9f/app] ",
        ] {
            for (keep_empty, n) in [(true, 9), (false, 7)] {
                let lines = text.lines().filter(|line| keep_empty || !line.is_empty());
                let lines = lines.map(|line| format!("{prefix}{line}").trim_end().to_string());
                let traces = read(&lines.collect::<Vec<_>>().join("\n"));
                let error = "RuntimeError: no order Caused by: KeyError: 'id'";
                let location = "load (/app/orders.py:4)".to_string();
                assert_eq!(traces, [(format!("{prefix}{error}"), location, n)]);
            }
        }
    }

    #[test]
    fn containers_may_write_at_the_same_time() {
        let web = JAVA.lines().map(|line| format!("web_1  | {line}\n"));
        let db = JAVA.lines().map(|line| format!("db_1   | {line}\n"));
        let mixed: String = web.zip(db).flat_map(|(a, b)| [a, b]).collect();
        let found = read(&mixed);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found.iter().all(|t| t.2 == JAVA.lines().count()));
    }

    #[test]
    fn a_thread_dump_is_not_an_error() {
        let lines = [
            "\"main\" #1 prio=5 os_prio=0 tid=0x1 nid=0x2 runnable",
            "   java.lang.Thread.State: RUNNABLE",
            "\tat com.acme.App.main(App.java:3)",
            "\t- locked <0x3> (a java.lang.Object)",
            "\tat com.acme.App.run(App.java:9)",
        ];
        let found = find(&lines);
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].lines.len(), found[0].is_error), (5, false));
    }

    /// The headline of every trace, and whether it is an error.
    fn errors(text: &str) -> Vec<(String, bool)> {
        let lines: Vec<&str> = text.lines().collect();
        let headline = |t: &Trace| (t.headline(&lines), t.is_error);
        find(&lines).iter().map(headline).collect()
    }

    const PYTHON_STACK: &str = "Stack (most recent call last):\n\
         \x20 File \"/app/main.py\", line 9, in <module>\n\
         \x20   load()\n\
         \x20 File \"/app/cache.py\", line 5, in load\n\
         \x20   logger.info(\"cache miss\", stack_info=True)";

    #[test]
    fn python_stack_info_is_part_of_the_line_above() {
        for line in [
            "12:00:00 INFO cache miss",
            "INFO:root:cache miss",
            "cache miss",
        ] {
            let text = format!("{line}\n{PYTHON_STACK}\n{line}");
            assert_eq!(errors(&text), [(line.to_string(), false)]);
            assert_eq!(read(&text)[0].1, "load (/app/cache.py:5)");
            assert_eq!(read(&text)[0].2, 6);
        }
        // After an error, it is where that was logged.
        let error = "ERROR failed\nTraceback (most recent call last):\n\
             \x20 File \"/app/orders.py\", line 5, in load\nKeyError: 'a'";
        let text = format!("{error}\n{PYTHON_STACK}\n12:00:00 INFO up");
        assert_eq!(errors(&text), [("ERROR failed KeyError: 'a'".into(), true)]);
        assert_eq!(read(&text)[0].1, "load (/app/orders.py:5)");
        assert_eq!(read(&text)[0].2, 9);
    }

    #[test]
    fn a_trace_below_a_quiet_line_is_an_error_only_if_it_names_one() {
        let frame = "\tat com.acme.App.main(App.java:3)";
        for (head, is_error) in [
            ("12:00:00 INFO who called this", false),
            ("12:00:00 [debug] who called this", false),
            ("12:00:00 WARN who called this", true),
            ("who called this", true),
            ("12:00:00 INFO retrying java.io.IOException: closed", true),
            ("12:00:00 INFO retrying\njava.io.IOException: closed", true),
        ] {
            let text = format!("{head}\n{frame}");
            assert_eq!(errors(&text)[0].1, is_error, "{head}");
        }
        let text =
            format!("INFO retrying\n{frame}\nCaused by: java.io.IOException: closed\n{frame}");
        assert!(errors(&text)[0].1);
    }

    #[test]
    fn other_lines_are_not_part_of_a_trace() {
        for text in [
            "ERROR failed to connect\nat 12:03 (local time)\n  at home (maybe)",
            "INFO meeting at com.acme (Berlin)\nat com.acme.x (soon)",
            "Caused by: a bug\nCaused by:\nnothing",
            "thread 'main' started\nThread 'x' panicked at dawn",
            "stack backtrace:\nnone",
            "  File \"x\" is missing\n  file.txt",
            "... 3 more\n\t... 3 more",
            "é\n\tat \n at (\n at )(\n at a.b()",
        ] {
            assert_eq!(read(text), [], "{text}");
        }
    }

    #[test]
    fn unfinished_traces_do_not_panic() {
        for text in [
            JAVA,
            "Traceback (most recent call last):\n  File \"a.py\", line 1, in b\n    x\nE: y\n\n\
             The above exception was the direct cause of the following exception:\n\n\
             Traceback (most recent call last):\n  File \"a.py\", line 1, in b\nE: y",
            "x.js:1\n ^\n\nError: a\n    at b (/c.js:1:2) {\n  [cause]: Error: d\n  }\n}\n\nNode.js v2",
            "Error: a\n\nCaused by:\n    0: b\n\nStack backtrace:\n   0: c::d\n             at e:1:2",
            "thread 'a' panicked at b:1:2:\nc\n\nnote: d\nstack backtrace:\n   0: e",
        ] {
            let lines: Vec<&str> = text.lines().collect();
            for start in 0..lines.len() {
                for end in start..=lines.len() {
                    let part = &lines[start..end];
                    for trace in find(part) {
                        assert!(trace.lines.iter().all(|i| *i < part.len()));
                        trace.headline(part);
                    }
                }
            }
        }
    }
}
