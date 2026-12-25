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
//! Error-like patterns come first in both lists.

use serde::Serialize;

use crate::blocks::Blocks;
use crate::drain::{parse_timed, Cluster, Config};
use crate::files::Logs;
use crate::places::{render_files, Files, Names, PatternFiles};
use crate::stamp::SECOND;
use crate::summary::{
    duration, fill, group_digits, max_chars, short_example, tokens, truncate, write_location,
    write_raw, SummaryOptions,
};
use crate::timeline::{read_samples, LogError, Moment, Slots, Timeline};

/// A pattern must have at least this many lines since then to count as more common.
const MIN_LINES: u64 = 5;
/// It must appear at least this many times as often.
const MIN_RATIO: f64 = 2.0;
/// The increase must be more than this many times the square root of the expected count.
const MIN_DEVIATIONS: f64 = 3.0;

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
    let mut blocks = Blocks::new(logs, config.chunk_lines);
    let (timeline, split, clusters) = parse_split(&mut blocks, since, config)?;
    let names = Names::of(blocks.logs());

    let total = |slot: usize| {
        clusters
            .iter()
            .filter_map(|c| Some(c.tally.as_ref()?.lines[slot]))
            .sum()
    };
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
    let length_ratio = |c: &Cluster| {
        let files = || {
            let files = c.places.counts.keys();
            files.filter_map(|&file| timeline.files[file])
        };
        let first = files().map(|(first, _)| first.instant()).min();
        let last = files().map(|(_, last)| last.instant()).max();
        millis(split.instant(), last.unwrap_or_default())
            / millis(first.unwrap_or_default(), split.instant())
    };

    let mut new = Vec::new();
    let mut more_common = Vec::new();
    for c in &clusters {
        let [before, after] = counts(c);
        let is_new = before == 0;
        let length_ratio = length_ratio(c);
        if after == 0 || !(is_new || is_more_common(before, after, length_ratio)) {
            continue;
        }
        let change = Change {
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
        };
        if is_new {
            new.push(change);
        } else {
            more_common.push(change);
        }
    }
    // Stable sorts: `clusters` is ordered by count.
    new.sort_by_key(|c| (!c.flagged, std::cmp::Reverse(c.after)));
    more_common.sort_by(|a, b| {
        let ratio = |c: &Change| c.ratio.unwrap_or_default();
        (!a.flagged)
            .cmp(&!b.flagged)
            .then(ratio(b).total_cmp(&ratio(a)))
    });

    let found = new.len() + more_common.len();
    let files = names.map(|names| names.files(&clusters, opts.max_tokens));
    let mut notes = blocks.logs().notes();
    notes.extend(timeline.notes.iter().cloned());
    let header_cost = tokens(380 + render_files(files.as_ref(), &notes).len());
    let budget = opts.max_tokens.saturating_sub(header_cost);
    let mut spent = 0;
    let (new, more_common) = pick(new, more_common, budget, &mut spent);
    Ok(Comparison {
        before: period(timeline.first, split, total(0)),
        after: period(split, timeline.last, total(1)),
        total_patterns: clusters.len(),
        omitted_patterns: found - new.len() - more_common.len(),
        new,
        more_common,
        estimated_tokens: spent + header_cost,
        files,
        notes,
    })
}

/// Parse a log and count every pattern before and since a time.
fn parse_split(
    blocks: &mut Blocks,
    since: &str,
    config: &Config,
) -> Result<(Timeline, Moment, Vec<Cluster>), LogError> {
    let samples = read_samples(blocks)?;
    let timeline = Timeline::read(blocks, &samples)?;
    let split = timeline.locate(since)?;
    let slots = Slots::split(split);
    let clusters = parse_timed(blocks, &samples, config, &timeline, &slots)?;
    Ok((timeline, split, clusters))
}

/// Lines before and since the split. Lines from files without times are neither.
fn counts(c: &Cluster) -> [u64; 2] {
    match c.tally.as_ref().map(|t| t.counts.as_slice()) {
        Some(&[before, after]) => [before, after],
        _ => [0, 0],
    }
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

/// Fit both lists into the budget. Errors of either kind go before everything else.
fn pick(
    new: Vec<Change>,
    more_common: Vec<Change>,
    budget: usize,
    spent: &mut usize,
) -> (Vec<Change>, Vec<Change>) {
    let split = new.len();
    let all: Vec<Change> = new.into_iter().chain(more_common).collect();
    let (errors, others): (Vec<usize>, Vec<usize>) = (0..all.len()).partition(|&i| all[i].flagged);

    let mut used = vec![false; all.len()];
    let mut chosen = Vec::new();
    for order in [errors, others] {
        fill(
            &order,
            |i| cost(&all[i]),
            &mut used,
            &mut chosen,
            spent,
            budget,
        );
    }
    let (mut new, mut more_common) = (Vec::new(), Vec::new());
    for (i, change) in all.into_iter().enumerate() {
        if used[i] {
            if i < split {
                &mut new
            } else {
                &mut more_common
            }
            .push(change);
        }
    }
    (new, more_common)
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
        write_location(&mut out, p.location.as_deref());
        write_example(&mut out, p);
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

    if c.omitted_patterns > 0 {
        let _ = writeln!(
            out,
            "\n({} more patterns omitted to fit the token budget; raise --max-tokens to see them)",
            c.omitted_patterns
        );
    }
    out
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
    let mut blocks = Blocks::new(logs, config.chunk_lines);
    let (timeline, split, clusters) = parse_split(&mut blocks, since, config)?;
    let names = Names::of(blocks.logs());
    Ok(clusters.iter().find(|c| c.id() == id).map(|c| {
        let [before, after] = counts(c);
        let mut out = format!(
            "[{}] {after}x since {}, {before}x before  {}\n",
            c.id(),
            timeline.format(split),
            c.template_string(),
        );
        write_location(&mut out, c.location());
        if let Some(names) = &names {
            out.push_str(&names.render_counts(c));
            out.push_str("\n\n");
            names.write_examples(&mut out, c);
        } else {
            out.push('\n');
            write_raw(&mut out, &c.examples);
        }
        out
    }))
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
            "1 of 3 patterns are new or more common",
            "Note: No times found, so not compared or shown with times: notes.txt\n",
            "Note: No time zone stated, so taken as Z: web.log\n",
            "first at 2026-12-04 15:50:00Z, line 1 of web.log  !! ",
        ] {
            assert!(text.contains(expected), "{expected:?} not in\n{text}");
        }
    }
}
