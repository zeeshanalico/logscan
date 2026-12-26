//! What changed in a log since a given time, such as a deploy.
//!
//! The whole log is parsed once, so pattern ids are the same as in a summary. Every pattern's
//! lines are counted before and after the time. A pattern is reported if it is
//!
//! - **new**: it has no line before, or
//! - **more common**: it appears at least twice as often per minute as before, and by more than
//!   chance explains. Counts of independent events vary by about their square root, so the
//!   increase must be more than three times that.
//!
//! More common means more than the rest of the log, and more than ever:
//!
//! - If everything is written more often, because there is more traffic, a pattern must have
//!   grown twice as much as the other lines did.
//! - A job that writes its lines once a day is not more common on the day after the time. So the
//!   time before is divided into windows as long as the time since, and the pattern must have
//!   more lines now than in the busiest of them.
//!
//! A pattern can only be new if something is known about the time before. If all its files start
//! at the time or later, it is listed apart, as one with **no history**.
//!
//! Error-like patterns come first in all lists.

use serde::Serialize;

use crate::blocks::Blocks;
use crate::drain::{parse_timed, Cluster, Config};
use crate::files::Logs;
use crate::places::{render_files, Files, Names, PatternFiles};
use crate::stamp::SECOND;
use crate::summary::{
    duration, fill, group_digits, max_chars, short_example, tokens, truncate, write_location,
    Shown, SummaryOptions,
};
use crate::timeline::{read_samples, Filled, LogError, Moment, Slots, Timeline};

/// A pattern must have at least this many lines since then to count as more common.
const MIN_LINES: u64 = 5;
/// It must appear at least this many times as often.
const MIN_RATIO: f64 = 2.0;
/// The increase must be more than this many times the square root of the expected count.
const MIN_DEVIATIONS: f64 = 3.0;
/// The other lines say how much busier the log is only if there are this many before the time.
const MIN_OTHER_LINES: u64 = 100;

/// The part of the log before or after the given time.
#[derive(Debug, Clone, Serialize)]
pub struct Period {
    pub from: String,
    pub to: String,
    pub seconds: i64,
    pub lines: u64,
}

/// A pattern that is new or more common.
#[derive(Debug, Clone, Serialize)]
pub struct Change {
    pub id: String,
    pub template: String,
    /// The lines contain an error-like word (error, panic, timeout, ...).
    pub flagged: bool,
    /// For a stack trace, the line of code that caused the error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    /// Lines before the given time, and since then.
    pub before: u64,
    pub after: u64,
    /// How many times as often per minute it appears since then. `None` if it is new.
    pub ratio: Option<f64>,
    /// When and where the pattern first appeared in the whole log.
    pub first: String,
    pub first_line: usize,
    /// Set if several files were read. `first_line` is in the first one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<PatternFiles>,
    /// The first line since the given time.
    pub example: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Comparison {
    pub before: Period,
    pub after: Period,
    pub total_patterns: usize,
    pub new: Vec<Change>,
    pub more_common: Vec<Change>,
    /// Patterns that only files have which start at the given time or later. Nothing is known
    /// about the time before, so they are neither new nor more common.
    pub no_history: Vec<Change>,
    /// How many of those there are. Not all may fit the token budget.
    pub no_history_patterns: usize,
    /// New and more common patterns that did not fit the token budget.
    pub omitted_patterns: usize,
    pub estimated_tokens: usize,
    /// Set if several files were read, or a folder.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<Files>,
    /// What the reader should know about how the log was read, such as files that were left out.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// Parse a log and find the patterns that are new or more common since a time, written as in the
/// log or like `2026-12-04 15:10`, `Dec 4 15:10` or `15:10`. The log is the raw bytes of a file,
/// which may be larger than memory, as for [`parse_reader`](crate::parse_reader).
///
/// Several logs are compared together. Those without timestamps are left out.
///
/// Fails if the log has no timestamps, or if the time is not inside the log.
pub fn compare<'a>(
    logs: impl Into<Logs<'a>>,
    since: &str,
    config: &Config,
    opts: &SummaryOptions,
) -> Result<Comparison, LogError> {
    Ok(SplitLogs::read(logs, since, config)?.compare(opts))
}

/// Logs that were parsed, with every pattern counted before and since a time. They can be
/// compared, and the lines of their patterns shown, without reading them again.
pub struct SplitLogs {
    timeline: Timeline,
    split: Moment,
    clusters: Vec<Cluster>,
    names: Option<Names>,
    notes: Vec<String>,
    max_examples: usize,
}

impl SplitLogs {
    /// Parse the logs. The time is written as for [`compare`], which says when this fails.
    /// `config.max_examples` is the most lines that [`examples`](Self::examples) can give.
    pub fn read<'a>(
        logs: impl Into<Logs<'a>>,
        since: &str,
        config: &Config,
    ) -> Result<Self, LogError> {
        let mut blocks = Blocks::new(logs, config.chunk_lines);
        let (timeline, split, clusters) = parse_split(&mut blocks, since, config)?;
        let mut notes = blocks.logs().notes();
        notes.extend(timeline.notes.iter().cloned());
        notes.extend(config.filter.note());
        Ok(SplitLogs {
            names: Names::of(blocks.logs()),
            timeline,
            split,
            clusters,
            notes,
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

    /// The patterns that are new or more common since the time.
    pub fn compare(&self, opts: &SummaryOptions) -> Comparison {
        let SplitLogs {
            timeline,
            clusters,
            names,
            ..
        } = self;
        let split = self.split;

        let counted: Vec<Counts> = clusters.iter().map(counts).collect();
        let total = |slot: usize| counted.iter().map(|n| n.lines[slot]).sum();
        let period = |from, to, lines| Period {
            from: timeline.format(from),
            to: timeline.format(to),
            // Rounded, or 14:00:00.123 to 14:05:00 would be 4m 59s.
            seconds: (to.instant() - from.instant() + SECOND / 2) / SECOND,
            lines,
        };
        // A period can be shorter than the log's clock can tell, but not zero.
        let millis = |from: i64, to: i64| (to - from).max(SECOND) as f64;
        // A pattern can only appear while its files were written. One may go back much further than
        // another, because log rotation keeps more of it.
        let spans = |c: &Cluster| -> Vec<(i64, i64)> {
            let files = c.places.counts.keys();
            let spans = files.filter_map(|&file| timeline.files[file]);
            spans
                .map(|(first, last)| (first.instant(), last.instant()))
                .collect()
        };
        let length_ratio = |c: &Cluster| {
            let first = spans(c).iter().map(|(first, _)| *first).min();
            let last = spans(c).iter().map(|(_, last)| *last).max();
            millis(split.instant(), last.unwrap_or_default())
                / millis(first.unwrap_or_default(), split.instant())
        };
        let has_history = |c: &Cluster, n: &Counts| {
            n.before > 0 || spans(c).iter().any(|(first, _)| *first < split.instant())
        };
        // Lines of the patterns that could have been written before the time, in both periods.
        let mut known = [0, 0];
        for (c, n) in clusters.iter().zip(&counted) {
            if has_history(c, n) {
                known[0] += n.lines[0];
                known[1] += n.lines[1];
            }
        }
        // How many times as many other lines there are since the time. `None` if they are too few
        // to tell.
        let volume_ratio = |n: &Counts| {
            let [before, after] = [0, 1].map(|slot| known[slot] - n.lines[slot]);
            (before >= MIN_OTHER_LINES).then_some(after as f64 / before as f64)
        };

        let mut new = Vec::new();
        let mut more_common = Vec::new();
        let mut no_history = Vec::new();
        for (c, n) in clusters.iter().zip(&counted) {
            let Counts { before, after, .. } = *n;
            if after == 0 {
                continue;
            }
            let is_new = before == 0;
            let length_ratio = length_ratio(c);
            let list = if !has_history(c, n) {
                &mut no_history
            } else if is_new {
                &mut new
            } else {
                let expected_ratio = length_ratio.max(volume_ratio(n).unwrap_or(0.0));
                if !is_more_common(before, after, expected_ratio) || !is_more_than(n.peak, after) {
                    continue;
                }
                &mut more_common
            };
            list.push(Change {
                id: c.id(),
                flagged: c.flagged,
                template: truncate(&c.template_string(), max_chars(c)),
                location: c.location().map(str::to_string),
                before,
                after,
                ratio: (!is_new).then_some(after as f64 / (before as f64 * length_ratio)),
                first: c
                    .tally
                    .as_ref()
                    .map(|t| timeline.format(t.first))
                    .unwrap_or_default(),
                first_line: c.first_line,
                files: names.as_ref().map(|names| names.pattern(c)),
                example: c.examples.first().map(|e| short_example(c, e)),
            });
        }
        // Stable sorts: `clusters` is ordered by count.
        for list in [&mut new, &mut no_history] {
            list.sort_by_key(|c| (!c.flagged, std::cmp::Reverse(c.after)));
        }
        more_common.sort_by(|a, b| {
            let ratio = |c: &Change| c.ratio.unwrap_or_default();
            (!a.flagged)
                .cmp(&!b.flagged)
                .then(ratio(b).total_cmp(&ratio(a)))
        });

        let found = new.len() + more_common.len();
        let no_history_patterns = no_history.len();
        let files = names
            .as_ref()
            .map(|names| names.files(clusters, opts.max_tokens));
        let notes = self.notes.clone();
        // The first lines, headings and the note on what was left out.
        let headings = if no_history.is_empty() { 380 } else { 500 };
        let header_cost = tokens(headings + render_files(files.as_ref(), &notes).len());
        let budget = opts.max_tokens.saturating_sub(header_cost);
        let mut spent = 0;
        let [new, more_common, no_history] =
            pick([new, more_common, no_history], budget, &mut spent);
        Comparison {
            before: period(timeline.first, split, total(0)),
            after: period(split, timeline.last, total(1)),
            total_patterns: clusters.len(),
            omitted_patterns: found - new.len() - more_common.len(),
            new,
            more_common,
            no_history,
            no_history_patterns,
            estimated_tokens: spent + header_cost,
            files,
            notes,
        }
    }

    /// Raw lines of one pattern since the time, `count` of them at most and no more than were
    /// kept. `None` if no pattern has that id.
    pub fn examples(&self, id: &str, count: usize) -> Option<Shown> {
        let c = self.clusters.iter().find(|c| c.id() == id)?;
        let Counts { before, after, .. } = counts(c);
        let mut head = format!(
            "[{}] {after}x since {}, {before}x before  {}\n",
            c.id(),
            self.timeline.format(self.split),
            c.template_string(),
        );
        write_location(&mut head, c.location());
        if let Some(names) = &self.names {
            head.push_str(&names.render_counts(c));
            head.push('\n');
        }
        head.push('\n');
        Some(Shown::of(head, c, count, self.names.as_ref()))
    }
}

/// Parse a log and count every pattern before and since a time.
fn parse_split(
    blocks: &mut Blocks,
    since: &str,
    config: &Config,
) -> Result<(Timeline, Moment, Vec<Cluster>), LogError> {
    let samples = read_samples(blocks)?;
    let mut timeline = Timeline::read(blocks, &samples)?;
    timeline.limit(&config.filter)?;
    let split = timeline.locate(since)?;
    let slots = Slots::windows(timeline.first, split, timeline.last);
    let clusters = parse_timed(blocks, &samples, config, &timeline, &slots)?;
    Ok((timeline, split, clusters))
}

/// The lines of one pattern before and since the split. Lines from files without times are
/// neither.
#[derive(Debug, Clone, Copy, Default)]
struct Counts {
    /// Entries. A stack trace is one entry with many lines.
    before: u64,
    after: u64,
    /// Lines before and since.
    lines: [u64; 2],
    /// The most entries in a time before the split that is as long as the time since.
    peak: u64,
}

/// Count what [`parse_split`] put into the windows of [`Slots::windows`].
fn counts(c: &Cluster) -> Counts {
    let mut n = Counts::default();
    let Some(tally) = &c.tally else {
        return n;
    };
    let since = tally.slots() - 1;
    // The window before this one, if it has lines.
    let mut previous = None;
    for filled in tally.filled() {
        if filled.slot == since {
            (n.after, n.lines[1]) = (filled.count, filled.lines);
            continue;
        }
        n.before += filled.count;
        n.lines[0] += filled.lines;
        // Slot 0 is not a window.
        if filled.slot > 0 {
            let before = previous.filter(|p: &Filled| p.slot + 1 == filled.slot);
            n.peak = n.peak.max(filled.count + before.map_or(0, |p| p.count));
            previous = Some(*filled);
        }
    }
    n
}

/// `length_ratio` is the length of the time since the split, relative to the time before.
fn is_more_common(before: u64, after: u64, length_ratio: f64) -> bool {
    // One more than was seen, because a rare pattern may have been missed by luck.
    let expected = (before + 1) as f64 * length_ratio;
    let after_count = after as f64;
    after >= MIN_LINES
        && after_count >= MIN_RATIO * before as f64 * length_ratio
        && after_count - expected > MIN_DEVIATIONS * expected.sqrt()
}

/// Are there more lines since the split than in the busiest time of the same length before it,
/// and by more than chance explains?
fn is_more_than(peak: u64, after: u64) -> bool {
    let expected = (peak + 1) as f64;
    after as f64 - expected > MIN_DEVIATIONS * expected.sqrt()
}

/// Fit the lists into the budget. Errors of any kind go before everything else, and patterns
/// without a history after the others, because less is known about them.
fn pick(lists: [Vec<Change>; 3], budget: usize, spent: &mut usize) -> [Vec<Change>; 3] {
    const NO_HISTORY: usize = 2;
    let all: Vec<(usize, Change)> = (lists.into_iter().enumerate())
        .flat_map(|(list, changes)| changes.into_iter().map(move |c| (list, c)))
        .collect();
    let order = |flagged: bool, no_history: bool| -> Vec<usize> {
        let is_meant = |i: &usize| {
            let (list, change) = &all[*i];
            change.flagged == flagged && (*list == NO_HISTORY) == no_history
        };
        (0..all.len()).filter(is_meant).collect()
    };

    let mut used = vec![false; all.len()];
    let mut chosen = Vec::new();
    for (flagged, no_history) in [(true, false), (true, true), (false, false), (false, true)] {
        fill(
            &order(flagged, no_history),
            |i| cost(&all[i].1),
            &mut used,
            &mut chosen,
            spent,
            budget,
        );
    }
    let mut picked: [Vec<Change>; 3] = Default::default();
    for ((list, change), used) in all.into_iter().zip(used) {
        if used {
            picked[list].push(change);
        }
    }
    picked
}

fn cost(c: &Change) -> usize {
    let example = c.example.as_ref().map_or(0, |e| e.len() + 12);
    let location = c.location.as_ref().map_or(0, |l| l.len() + 18);
    let place = c.files.as_ref().map_or(0, |f| f.describe_first().len());
    tokens(c.template.len() + example + location + place + 84)
}

/// Plain-text rendering for terminals and for pasting into an AI prompt.
pub fn render_comparison(c: &Comparison) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for (name, p) in [("Before:", &c.before), ("Since: ", &c.after)] {
        let _ = writeln!(
            out,
            "{name} {} to {} ({}), {} lines, {}",
            p.from,
            p.to,
            duration(p.seconds),
            group_digits(p.lines),
            rate(p.lines, p.seconds)
        );
    }
    let shown = c.new.len() + c.more_common.len();
    let changed = shown + c.omitted_patterns;
    let _ = writeln!(
        out,
        "{changed} of {} patterns are new or more common (showing {shown}, ~{} tokens)",
        c.total_patterns, c.estimated_tokens
    );

    out.push_str(&render_files(c.files.as_ref(), &c.notes));

    if !c.new.is_empty() {
        let _ = writeln!(out, "\nNew:");
    }
    for p in &c.new {
        write_first(&mut out, p);
    }

    if !c.more_common.is_empty() {
        let _ = writeln!(out, "\nMore common:");
    }
    for p in &c.more_common {
        let _ = writeln!(
            out,
            "  [{}] {:>11}x  {} before, now {} as often{}  {}{}",
            p.id,
            group_digits(p.after),
            group_digits(p.before),
            times(p.ratio.unwrap_or_default()),
            (p.files.as_ref()).map_or(String::new(), |f| format!(", {}", f.describe())),
            if p.flagged { "!! " } else { "" },
            p.template
        );
        write_location(&mut out, p.location.as_deref());
        write_example(&mut out, p);
    }

    if c.no_history_patterns > 0 {
        let _ = writeln!(
            out,
            "\nNo history before {}, because their files start later ({}{}):",
            c.after.from,
            match c.no_history_patterns {
                1 => "1 pattern".to_string(),
                n => format!("{} patterns", group_digits(n as u64)),
            },
            match c.no_history.len() {
                shown if shown < c.no_history_patterns => format!(", showing {shown}"),
                _ => String::new(),
            }
        );
    }
    for p in &c.no_history {
        write_first(&mut out, p);
    }

    if c.omitted_patterns > 0 {
        let _ = writeln!(
            out,
            "\n({} more patterns omitted to fit the token budget; raise --max-tokens to see them)",
            c.omitted_patterns
        );
    }
    out
}

/// A pattern that has no lines before the time, with where it first appeared.
fn write_first(out: &mut String, p: &Change) {
    use std::fmt::Write;
    let _ = writeln!(
        out,
        "  [{}] {:>11}x  first at {}, line {}{}  {}{}",
        p.id,
        group_digits(p.after),
        p.first,
        group_digits(p.first_line as u64),
        (p.files.as_ref()).map_or(String::new(), PatternFiles::describe_first),
        if p.flagged { "!! " } else { "" },
        p.template
    );
    write_location(out, p.location.as_deref());
    write_example(out, p);
}

fn write_example(out: &mut String, c: &Change) {
    if let Some(example) = &c.example {
        out.push_str(&format!("      e.g. {example}\n"));
    }
}

/// `2.3x`, `140x`
fn times(ratio: f64) -> String {
    if ratio < 9.95 {
        format!("{ratio:.1}x")
    } else {
        format!("{}x", group_digits(ratio.round() as u64))
    }
}

/// Lines per minute, or per hour or day if they are rarer than that.
fn rate(lines: u64, seconds: i64) -> String {
    let per_second = lines as f64 / seconds.max(1) as f64;
    let (n, unit) = [(60.0, "minute"), (3_600.0, "hour")]
        .into_iter()
        .map(|(length, unit)| (per_second * length, unit))
        .find(|(n, _)| *n >= 1.0)
        .unwrap_or((per_second * 86_400.0, "day"));
    if n < 9.95 {
        format!("{n:.1} per {unit}")
    } else {
        format!("{} per {unit}", group_digits(n.round() as u64))
    }
}

/// Raw example lines of one pattern since a time, or `None` if no pattern has that id.
/// `config.max_examples` is the number of lines.
pub fn examples_since<'a>(
    logs: impl Into<Logs<'a>>,
    id: &str,
    since: &str,
    config: &Config,
) -> Result<Option<String>, LogError> {
    let shown = SplitLogs::read(logs, since, config)?.examples(id, config.max_examples);
    Ok(shown.map(|shown| shown.text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// Two days before a deploy at noon and three hours after it. Requests double in the
    /// daytime. The deploy brings a panic and makes a rare timeout frequent.
    fn deploy_log() -> String {
        let mut text = String::new();
        for minute in 0..(2 * 24 + 3) * 60 {
            let (day, hour) = (2 + (minute / 60 + 12) / 24, (minute / 60 + 12) % 24);
            let time = format!("2026-12-{day:02}T{hour:02}:{:02}", minute % 60);
            let deployed = minute >= 2 * 24 * 60;
            for second in 0..if (8..20).contains(&hour) { 6 } else { 3 } {
                text.push_str(&format!(
                    "{time}:{second:02}Z INFO GET /users/{minute} 200\n"
                ));
            }
            if minute % 400 == 0 || (deployed && minute % 3 == 0) {
                text.push_str(&format!(
                    "{time}:30Z ERROR query timeout after {minute}ms\n"
                ));
            }
            if minute % 60 == 0 {
                text.push_str(&format!("{time}:40Z INFO cleanup finished\n"));
            }
            if minute == 2 * 24 * 60 + 7 {
                text.push_str(&format!("{time}:41Z INFO new cache warmed up fully\n"));
                text.push_str(&format!("{time}:50Z FATAL worker panic\n"));
            }
        }
        text
    }

    fn compared(max_tokens: usize) -> Comparison {
        let config = Config {
            chunk_lines: 500,
            ..Config::default()
        };
        let opts = SummaryOptions {
            max_tokens,
            ..Default::default()
        };
        compare(
            Cursor::new(deploy_log()),
            "2026-12-04 12:00",
            &config,
            &opts,
        )
        .unwrap()
    }

    fn templates(changes: &[Change]) -> Vec<&str> {
        changes
            .iter()
            .map(|c| c.template.split_once(' ').unwrap().1)
            .collect()
    }

    #[test]
    fn new_and_more_common_patterns_are_found() {
        let c = compared(2_000);
        assert_eq!(
            templates(&c.new),
            ["FATAL worker panic", "INFO new cache warmed up fully"]
        );
        assert_eq!(
            templates(&c.more_common),
            ["ERROR query timeout after <NUM>"]
        );
        let timeout = &c.more_common[0];
        assert_eq!((timeout.before, timeout.after), (8, 60));
        assert_eq!(timeout.ratio.unwrap().round(), 121.0);
        // The example is from after the deploy, although the pattern is older.
        assert!(timeout
            .example
            .as_deref()
            .unwrap()
            .starts_with("2026-12-04T12:00:30Z"));
        assert_eq!(c.new[0].first, "2026-12-04 12:07:50Z");
        assert_eq!((c.total_patterns, c.omitted_patterns), (5, 0));
    }

    #[test]
    fn the_comparison_is_rendered() {
        let text = render_comparison(&compared(2_000));
        for expected in [
            "Before: 2026-12-02 12:00:00Z to 2026-12-04 12:00:00Z (2d), 13,016 lines, 4.5 per minute\n",
            "Since:  2026-12-04 12:00:00Z to 2026-12-04 14:59:05Z (2h 59m), 1,145 lines, 6.4 per minute\n",
            "3 of 5 patterns are new or more common (showing 3, ",
            "1x  first at 2026-12-04 12:07:50Z, line 13,070  !! <ID>:<NUM>:<NUM> FATAL worker panic\n",
            "60x  8 before, now 121x as often  !! <ID>:<NUM>:<NUM> ERROR query timeout after <NUM>\n",
        ] {
            assert!(text.contains(expected), "{expected:?} not in\n{text}");
        }
    }

    #[test]
    fn errors_come_first_when_the_budget_is_small() {
        let c = compared(300);
        assert!(c.estimated_tokens <= 300);
        assert_eq!(templates(&c.new), ["FATAL worker panic"]);
        assert_eq!(c.more_common.len(), 1);
        assert_eq!(c.omitted_patterns, 1);
    }

    #[test]
    fn small_or_unsurprising_increases_are_not_reported() {
        for (before, after, length_ratio, expected) in [
            (100, 100, 1.0, false),
            (100, 199, 1.0, false),
            (100, 210, 1.0, true),
            // One line, then three: could be luck.
            (1, 3, 1.0, false),
            (1, 9, 1.0, true),
            // As frequent as before, over a much longer time.
            (10, 1_000, 100.0, false),
            // Seen once before a short window: 5 lines in a tenth of the time.
            (1, 5, 0.1, true),
        ] {
            assert_eq!(
                is_more_common(before, after, length_ratio),
                expected,
                "{before} -> {after}, {length_ratio}"
            );
        }
    }

    #[test]
    fn examples_are_from_after_the_time() {
        let config = Config {
            max_examples: 2,
            ..Config::default()
        };
        let id = &compared(2_000).more_common[0].id;
        let text = examples_since(Cursor::new(deploy_log()), id, "12:00", &config)
            .unwrap()
            .unwrap();
        assert_eq!(
            text,
            format!(
                "[{id}] 60x since 2026-12-04 12:00:00Z, 8x before  \
                 <ID>:<NUM>:<NUM> ERROR query timeout after <NUM>\n\n  \
                 2026-12-04T12:00:30Z ERROR query timeout after 2880ms\n  \
                 2026-12-04T12:03:30Z ERROR query timeout after 2883ms\n"
            )
        );
        let missing = examples_since(Cursor::new(deploy_log()), "00000000", "12:00", &config);
        assert_eq!(missing.unwrap(), None);
    }

    #[test]
    fn a_file_that_starts_later_does_not_make_its_patterns_more_common() {
        let lines = |hours: std::ops::Range<usize>, name: &str| -> String {
            hours
                .flat_map(|hour| (0..60).map(move |minute| (hour, minute)))
                .map(|(hour, minute)| format!("2026-12-04T{hour:02}:{minute:02}:00Z INFO {name}\n"))
                .collect()
        };
        let mut logs = Logs::default();
        for (name, text) in [
            ("old", lines(0..20, "health check passed")),
            ("new", lines(14..20, "queue is empty, waiting for jobs")),
        ] {
            logs.add_reader(name, Cursor::new(text.into_bytes()))
                .unwrap();
        }
        let config = Config::default();
        let c = compare(logs, "15:00", &config, &SummaryOptions::default()).unwrap();
        assert_eq!(c.total_patterns, 2);
        assert!(c.more_common.is_empty(), "{:?}", c.more_common);
    }

    fn compared_files(files: &[(&str, String)], since: &str) -> Comparison {
        let mut logs = Logs::default();
        for (name, text) in files {
            logs.add_reader(*name, Cursor::new(text.clone().into_bytes()))
                .unwrap();
        }
        let opts = SummaryOptions::default();
        compare(logs, since, &Config::default(), &opts).unwrap()
    }

    #[test]
    fn a_pattern_of_a_file_that_starts_after_the_time_is_not_new() {
        // Five days of one service, and the last 90 minutes of another.
        let mut old = String::new();
        for minute in (0..5 * 24 * 60).step_by(10) {
            let (day, hour) = (1 + minute / 1440, minute / 60 % 24);
            let time = format!("2026-12-{day:02}T{hour:02}:{:02}:00Z", minute % 60);
            old += &format!("{time} INFO health check {minute} passed\n");
            if minute >= 5 * 24 * 60 - 60 {
                old += &format!("{time} ERROR disk quota exceeded for user {minute}\n");
            }
        }
        let late: String = (0..90)
            .map(|i| {
                let time = format!("2026-12-05T{}:{:02}:30Z", 22 + i / 60, i % 60);
                format!("{time} INFO billing heartbeat ok\n{time} ERROR ledger {i} is locked\n")
            })
            .collect();
        let files = [("a.log", old), ("b.log", late)];
        let c = compared_files(&files, "2026-12-05 22:00");
        assert_eq!(
            templates(&c.new),
            ["ERROR disk quota exceeded for user <NUM>"]
        );
        assert!(c.more_common.is_empty(), "{:?}", c.more_common);
        assert_eq!(
            templates(&c.no_history),
            ["ERROR ledger <NUM> is locked", "INFO billing heartbeat ok"]
        );
        assert_eq!((c.no_history_patterns, c.omitted_patterns), (2, 0));
        let heartbeat = &c.no_history[1];
        assert_eq!(
            (heartbeat.before, heartbeat.after, heartbeat.ratio),
            (0, 90, None)
        );

        let text = render_comparison(&c);
        for expected in [
            "1 of 4 patterns are new or more common (showing 1, ",
            "\nNo history before 2026-12-05 22:00:00Z, because their files start later (2 patterns):\n",
            "90x  first at 2026-12-05 22:00:30Z, line 1 of b.log  <ID>:<NUM>:<NUM> INFO billing heartbeat ok\n",
        ] {
            assert!(text.contains(expected), "{expected:?} not in\n{text}");
        }
        let json = serde_json::to_value(&c).unwrap();
        assert_eq!(json["no_history"][1]["after"], 90);
        assert_eq!(json["no_history_patterns"], 2);
    }

    #[test]
    fn more_traffic_with_the_same_mix_is_not_more_common() {
        // Six hours, then one hour with three times as many lines of every kind, and a deadlock
        // that comes far more often.
        let mut text = String::new();
        for minute in 0..7 * 60 {
            let time = format!("2026-12-04T{:02}:{:02}", 8 + minute / 60, minute % 60);
            let busy = minute >= 6 * 60;
            for i in 0..if busy { 3 } else { 1 } {
                for second in 0..6 {
                    let second = i * 20 + second;
                    text += &format!("{time}:{second:02}Z INFO GET /users/{minute} 200\n");
                }
                text += &format!("{time}:{:02}Z INFO cache {minute} refreshed\n", i * 20 + 7);
                if minute % 10 == 0 {
                    text += &format!(
                        "{time}:{:02}Z ERROR upstream timeout after {minute}ms\n",
                        i * 20 + 8
                    );
                }
            }
            if minute % 60 == 0 || busy {
                text += &format!("{time}:59Z ERROR db deadlock on row {minute}\n");
            }
        }
        let c = compared_files(&[("app.log", text)], "14:00");
        assert_eq!(
            templates(&c.more_common),
            ["ERROR db deadlock on row <NUM>"]
        );
        assert!(c.new.is_empty());
    }

    #[test]
    fn a_burst_that_comes_every_day_is_not_more_common() {
        // A backup at 03:00 of every day. The log ends after the fourth one.
        let mut text = String::new();
        for minute in 0..3 * 24 * 60 + 3 * 60 + 5 {
            let (day, hour) = (1 + minute / 1440, minute / 60 % 24);
            let time = format!("2026-12-{day:02}T{hour:02}:{:02}", minute % 60);
            text += &format!("{time}:00Z INFO tick {minute}\n");
            if (hour, minute % 60) == (3, 0) {
                for i in 0..50 {
                    text += &format!("{time}:{i:02}Z INFO backup copied chunk {i}\n");
                }
                for i in 0..if day == 4 { 20 } else { 1 } {
                    text += &format!("{time}:{:02}Z ERROR backup target lost {i}\n", 50 + i % 10);
                }
            }
        }
        let c = compared_files(&[("app.log", text)], "2026-12-04 02:55");
        assert_eq!(
            templates(&c.more_common),
            ["ERROR backup target lost <NUM>"]
        );
        assert!(c.new.is_empty());
    }

    #[test]
    fn several_files_are_compared_together() {
        let api: String = (0..60)
            .map(|i| format!("2026-12-04T15:{i:02}:00Z INFO job done\n"))
            .collect();
        let mut logs = Logs::default();
        for (name, text) in [
            ("api.log", api.as_str()),
            ("web.log", "2026-12-04 15:50:00 ERROR page lost\n"),
            ("notes.txt", "ERROR is not about a time\n"),
        ] {
            let input = Cursor::new(text.as_bytes().to_vec());
            logs.add_reader(name, input).unwrap();
        }
        let config = Config::default();
        let c = compare(logs, "15:30", &config, &SummaryOptions::default()).unwrap();
        assert_eq!((c.before.lines, c.after.lines), (30, 31));
        let text = render_comparison(&c);
        for expected in [
            // web.log starts after the time, so its error is not known to be new.
            "0 of 3 patterns are new or more common",
            "Note: No times found, so not compared or shown with times: notes.txt\n",
            "Note: No time zone stated, so taken as Z: web.log\n",
            "\nNo history before 2026-12-04 15:30:00Z, because their files start later (1 pattern):\n",
            "first at 2026-12-04 15:50:00Z, line 1 of web.log  !! ",
        ] {
            assert!(text.contains(expected), "{expected:?} not in\n{text}");
        }
    }

    #[test]
    fn a_log_split_once_gives_the_same_comparison_and_lines_as_reading_it_again() {
        let config = |max_examples| Config {
            chunk_lines: 500,
            max_examples,
            ..Config::default()
        };
        let log = || Cursor::new(deploy_log());
        let split = SplitLogs::read(log(), "2026-12-04 12:00", &config(10)).unwrap();
        assert_eq!(split.max_examples(), 10);

        let opts = SummaryOptions::default();
        let again = compare(log(), "2026-12-04 12:00", &config(3), &opts).unwrap();
        let json = |comparison: &Comparison| serde_json::to_string(comparison).unwrap();
        assert_eq!(json(&split.compare(&opts)), json(&again));

        let ids = again.new.iter().chain(&again.more_common).map(|c| &c.id);
        for id in ids {
            for count in [1, 3] {
                let again = examples_since(log(), id, "2026-12-04 12:00", &config(count));
                let shown = split.examples(id, count).map(|shown| shown.text);
                assert_eq!(shown, again.unwrap(), "{count} of {id}");
            }
        }
        assert_eq!(split.examples("00000000", 3), None);
    }

    #[test]
    fn pages_of_a_pattern_since_a_time_follow_each_other() {
        let config = |after: Option<String>| Config {
            chunk_lines: 500,
            max_examples: 8,
            examples_after: after,
            ..Config::default()
        };
        let log = deploy_log();
        let read = |after| SplitLogs::read(Cursor::new(log.clone()), "12:00", &config(after));
        let changes = read(None).unwrap().compare(&SummaryOptions::default());
        let change = changes.more_common.first().unwrap();

        let mut found: Vec<String> = Vec::new();
        let mut after = None;
        loop {
            let shown = read(after).unwrap().examples(&change.id, 7).unwrap();
            let lines = shown.text.lines().filter(|line| line.starts_with("  2026"));
            found.extend(lines.map(|line| line.trim().to_string()));
            after = shown.next;
            if after.is_none() {
                break;
            }
        }
        assert_eq!(found.len() as u64, change.after);
        let in_the_log = log.lines().filter(|line| found.iter().any(|f| f == line));
        assert_eq!(found, in_the_log.collect::<Vec<_>>());
    }

    #[test]
    fn a_comparison_can_end_before_the_log_does() {
        let config = Config {
            filter: crate::Filter {
                until: Some("2026-12-04 12:30".into()),
                grep: vec!["timeout".into()],
                ..crate::Filter::default()
            },
            ..Config::default()
        };
        let split = SplitLogs::read(Cursor::new(deploy_log()), "2026-12-04 12:00", &config);
        let changes = split.unwrap().compare(&SummaryOptions::default());
        // One in three minutes since the deploy, for half an hour.
        let timeouts = changes.more_common.first().unwrap();
        assert_eq!(timeouts.after, 10);
        assert_eq!(changes.after.lines, 10);
        let notes = changes.notes.join("\n");
        assert!(
            notes.contains("Only lines that contain \"timeout\" were read."),
            "{notes}"
        );
        assert!(
            notes.contains("Only lines until 2026-12-04 12:30:00Z were read."),
            "{notes}"
        );
    }
}
