//! When each line of a log was written.
//!
//! [`stamp`](crate::stamp) reads one line at a time. This module turns the result into one
//! consistent timeline:
//!
//! - A line without a timestamp, such as part of a stack trace, gets the time of the line above.
//! - Dates that only appear in a few messages are ignored: a timestamp counts only if a fair
//!   share of the lines have one in the same place and format.
//! - A missing year or day follows from the order of the lines: `23:59:58` followed by
//!   `00:00:03` is the next day.
//! - A few times that are far from those around them come from a clock that was wrong, such as one
//!   that starts in 1970. Their lines get the time of the line above too, and a note says so.
//! - Times are kept as the log wrote them. A log that doesn't state its time zone is never
//!   converted.
//!
//! Files that are analyzed together are put on one timeline:
//!
//! - A file without a zone, or without a year, gets it from a file that states one.
//! - If the files use different zones, all times are converted to UTC.
//! - A file without timestamps has no times. Neither has one that shows only the time of day, if
//!   others show dates.

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::io;
use std::sync::Arc;

use crate::blocks::{changed, in_order, Blocks};
use crate::files::list;
use crate::filter::Filter;
use crate::sample::Sample;
use crate::stamp::{self, civil, with_year, Detail, Layout, Stamp, DAY, HOUR, MINUTE, SECOND};
use crate::summary::group_digits;

/// A layout must account for at least 1 in this many timestamps, or it is ignored.
const MIN_LAYOUT_SHARE: usize = 20;
/// At least 1 in this many lines must have a timestamp.
const MIN_STAMPED_SHARE: usize = 100;
/// At most this many buckets in [`Timeline::buckets`].
const MAX_BUCKETS: i64 = 12;
/// At most this many windows in [`Slots::windows`]: four days in windows of three minutes.
const MAX_WINDOWS: i64 = 2_000;
/// A log that changes its offset more often than this mixes time zones, so which one it used at
/// a given time has no answer.
const MAX_OFFSET_RUNS: usize = 100_000;

/// A step of more than this between two lines starts a new [`Run`].
const LONG_STEP: i64 = 30 * DAY;
/// Wrong times are at most 1 in this many. More of them are taken to be right.
const MIN_WRONG_SHARE: usize = 20;
/// Clocks that were never set start in 1970, and some a few years later. Logs don't.
const OLDEST_LOG: i64 = 10 * 365 * DAY;
/// Look for wrong times only in a file with fewer runs than this.
const MAX_RUNS: usize = 100_000;

/// Why a log's times could not be used. The message is meant for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeError(String);

impl fmt::Display for TimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TimeError {}

/// Why a log could not be analyzed.
#[derive(Debug)]
pub enum LogError {
    Read(io::Error),
    Time(TimeError),
    /// No line has the id of the request, or too many do.
    Id(String),
}

impl fmt::Display for LogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LogError::Read(e) => e.fmt(f),
            LogError::Time(e) => e.fmt(f),
            LogError::Id(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for LogError {}

impl From<io::Error> for LogError {
    fn from(e: io::Error) -> Self {
        LogError::Read(e)
    }
}

impl From<TimeError> for LogError {
    fn from(e: TimeError) -> Self {
        LogError::Time(e)
    }
}

/// A point in time, with the wall clock that the log showed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Moment {
    wall: i64,
    /// Minutes ahead of UTC. In one log, either every moment has it or none does.
    offset: Option<i16>,
}

impl Moment {
    /// Milliseconds, comparable between moments of the same log.
    pub fn instant(self) -> i64 {
        self.wall - i64::from(self.offset.unwrap_or(0)) * MINUTE
    }

    fn at(instant: i64, offset: Option<i16>) -> Self {
        Moment {
            wall: instant + i64::from(offset.unwrap_or(0)) * MINUTE,
            offset,
        }
    }
}

/// Reads the times of consecutive lines. A copy can go on from the same place.
#[derive(Debug, Clone)]
pub(crate) struct Clock {
    /// Where timestamps are in this log. Others are ignored.
    layouts: Arc<[Layout]>,
    /// Whether a date such as `04/12/26` starts with the day in this log, if it has any.
    day_first: Option<bool>,
    zone: Option<i16>,
    /// Convert everything to UTC.
    utc: bool,
    /// The last timestamp, or a date to start from.
    previous: Option<i64>,
    current: Option<Moment>,
    /// Instants from a wrong clock, as first and last of each group.
    wrong: Arc<[(i64, i64)]>,
}

impl Clock {
    /// Learn from a sample of the log where its timestamps are.
    fn learn(sample: &Sample) -> Option<LearnedClock> {
        let day_first = day_first(sample);
        let find = |line| stamp::find_as(line, day_first);
        let found: Vec<(Stamp, Layout)> = sample.lines().filter_map(find).collect();
        if found.is_empty() || found.len() < sample.len() / MIN_STAMPED_SHARE {
            return None;
        }
        let mut layouts: HashMap<Layout, usize> = HashMap::new();
        for (_, layout) in &found {
            *layouts.entry(*layout).or_default() += 1;
        }
        layouts.retain(|_, n| *n * MIN_LAYOUT_SHARE >= found.len());

        let stamps = || {
            found
                .iter()
                .filter(|(_, layout)| layouts.contains_key(layout))
                .map(|(stamp, _)| stamp)
        };
        let clock = Clock {
            layouts: layouts.keys().copied().collect(),
            day_first,
            // A line that doesn't state its zone is taken to be in the zone that others state.
            zone: stamps().find_map(|s| s.offset),
            utc: false,
            previous: stamps().find(|s| s.detail == Detail::Full).map(|s| s.wall),
            current: None,
            wrong: Arc::default(),
        };
        Some(LearnedClock {
            detail: stamps().map(|s| s.detail).max()?,
            offsets: stamps().filter_map(|s| s.offset).collect(),
            first: *stamps().next()?,
            clock,
        })
    }

    fn find(&self, line: &str) -> Option<Stamp> {
        stamp::find_as(line, self.day_first)
            .filter(|(_, layout)| self.layouts.contains(layout))
            .map(|(stamp, _)| stamp)
    }

    /// Go on to the next timestamp.
    fn advance(&mut self, stamp: Stamp) -> Moment {
        let wall = complete(stamp, self.previous);
        self.previous = Some(wall);
        let mut moment = Moment {
            wall,
            offset: self.zone.map(|zone| stamp.offset.unwrap_or(zone)),
        };
        if self.utc {
            moment = Moment::at(moment.instant(), Some(0));
        }
        if !is_within(&self.wrong, moment) {
            self.current = Some(moment);
        }
        moment
    }

    /// When the next line was written.
    pub fn read(&mut self, line: &str) -> Moment {
        if let Some(stamp) = self.find(line) {
            self.advance(stamp);
        }
        self.current
            .expect("a timeline's clocks start with a moment")
    }
}

/// Does a date such as `04/12/26` start with the day in this log, and not with the year? `None`
/// if the log has no such dates.
///
/// The year is the end that changes least. If both ends change as much, as in a log of one day,
/// it is the end that [`stamp::find`] takes for the year in the first of these lines.
fn day_first(sample: &Sample) -> Option<bool> {
    let mut years = [BTreeSet::new(), BTreeSet::new()];
    let mut first_line = None;
    for line in sample.lines() {
        let year = |day_first| {
            let (stamp, _) = stamp::find_as(line, Some(day_first))?;
            Some(civil(stamp.wall).0)
        };
        let read = [year(false), year(true)];
        // Other dates are the same either way.
        if read[0] != read[1] {
            first_line.get_or_insert(line);
            for (years, year) in years.iter_mut().zip(read) {
                years.extend(year);
            }
        }
    }
    let [year_first, day_first] = years.map(|years| years.len());
    let alone = || {
        let read = |day_first| stamp::find_as(first_line?, day_first);
        Some(read(None) == read(Some(true)))
    };
    match day_first.cmp(&year_first) {
        std::cmp::Ordering::Less => Some(true),
        std::cmp::Ordering::Greater => Some(false),
        std::cmp::Ordering::Equal => alone(),
    }
}

/// What the sample of a file says about its times.
struct LearnedClock {
    clock: Clock,
    detail: Detail,
    offsets: BTreeSet<i16>,
    first: Stamp,
}

/// The clocks of files that are analyzed together, which show times that can be compared.
struct Clocks {
    /// `None` for a file without usable times.
    of_file: Vec<Option<Clock>>,
    detail: Detail,
    /// About when each file starts.
    starts: Vec<Option<i64>>,
    notes: Vec<String>,
}

impl Clocks {
    /// `names` are those of the files, for the notes.
    fn learn(samples: &[Sample], names: &[&str]) -> Result<Self, TimeError> {
        let mut learned: Vec<Option<LearnedClock>> = samples.iter().map(Clock::learn).collect();
        let mut notes = Vec::new();
        let mut note = |about: &str, files: Vec<bool>| {
            let files: Vec<&str> = names
                .iter()
                .zip(files)
                .filter_map(|(name, is_meant)| is_meant.then_some(*name))
                .collect();
            if !files.is_empty() {
                notes.push(format!("{about}: {}", list(&files)));
            }
        };
        let all = |learned: &[Option<LearnedClock>], f: fn(&LearnedClock) -> bool| {
            let files = learned.iter().map(|l| l.as_ref().is_some_and(f));
            files.collect::<Vec<bool>>()
        };

        let Some(detail) = learned.iter().flatten().map(|l| l.detail).max() else {
            let logs = if samples.len() > 1 {
                "these logs"
            } else {
                "this log"
            };
            return Err(TimeError(format!(
                "no timestamps found in {logs}. Formats such as 2026-12-04T14:02:11Z, \
                 2026-12-04 14:02:11,123, 04/Dec/2026:14:02:11 +0000, Dec 4 14:02:11 and \
                 14:02:11 are read, near the start of the line or in a JSON time field"
            )));
        };
        note(
            "No times found, so not compared or shown with times",
            (learned.iter().zip(samples))
                .map(|(l, sample)| l.is_none() && sample.len() > 0)
                .collect(),
        );
        if detail > Detail::Time {
            note(
                "The times have no date, so not compared or shown with times",
                all(&learned, |l| l.detail == Detail::Time),
            );
            for l in &mut learned {
                *l = l.take().filter(|l| l.detail > Detail::Time);
            }
        } else if learned.iter().flatten().count() > 1 {
            note(
                "The times have no date, so these are taken to start on the same day",
                all(&learned, |_| true),
            );
        }

        let a_date = learned.iter().flatten().find_map(|l| l.clock.previous);
        let a_zone = learned.iter().flatten().find_map(|l| l.clock.zone);
        let all_offsets: BTreeSet<i16> =
            (learned.iter().flatten().flat_map(|l| &l.offsets).copied()).collect();
        let utc = samples.len() > 1 && all_offsets.len() > 1;
        if let Some(zone) = a_zone {
            note(
                &format!("No time zone stated, so taken as {}", format_zone(zone)),
                all(&learned, |l| l.clock.zone.is_none()),
            );
        }
        if utc {
            notes.push("The files use several time zones, so all times are in UTC".into());
        }
        for l in learned.iter_mut().flatten() {
            l.clock.previous = l.clock.previous.or(a_date);
            l.clock.zone = l.clock.zone.or(a_zone);
            l.clock.utc = utc;
        }
        let start = |l: &LearnedClock| l.clock.clone().advance(l.first).instant();
        Ok(Clocks {
            starts: learned.iter().map(|l| l.as_ref().map(start)).collect(),
            of_file: learned.into_iter().map(|l| l.map(|l| l.clock)).collect(),
            detail,
            notes,
        })
    }

    /// The order in which the files were written, as far as it is known.
    fn order(&self) -> Vec<usize> {
        let mut order: Vec<usize> = (0..self.starts.len()).collect();
        // Rotated logs that show only the time of day all seem to start on the same day.
        if self.detail > Detail::Time {
            order.sort_by_key(|&i| (self.starts[i].is_none(), self.starts[i]));
        }
        order
    }
}

/// Take a sample of every file, and put the files in the order in which they were written.
///
/// Every command does this, whether it uses the times or not, because the order of the lines can
/// have an effect on the patterns, and so on their ids.
pub(crate) fn read_samples(blocks: &mut Blocks) -> io::Result<Vec<Sample>> {
    let samples = Sample::read(blocks)?;
    if samples.len() < 2 {
        return Ok(samples);
    }
    let Ok(clocks) = Clocks::learn(&samples, &names(blocks)) else {
        return Ok(samples); // no times
    };
    let order = clocks.order();
    blocks.reorder(&order);
    Ok(in_order(samples, &order))
}

fn names<'b>(blocks: &'b Blocks) -> Vec<&'b str> {
    let files = blocks.logs().files.iter();
    files.map(|file| file.name.as_str()).collect()
}

/// Consecutive timestamps with the same offset.
struct OffsetRun {
    offset: Option<i16>,
    /// The latest time that the log's clock showed.
    last_wall: i64,
}

/// Consecutive timestamps of a file without a long step between them.
struct Run {
    /// The first and the last one in the file.
    start: Moment,
    end: Moment,
    /// The earliest and the latest one.
    first: Moment,
    last: Moment,
    count: usize,
    offsets: Vec<OffsetRun>,
}

impl Run {
    fn new(start: Moment) -> Self {
        Run {
            start,
            end: start,
            first: start,
            last: start,
            count: 0,
            offsets: Vec::new(),
        }
    }

    fn add(&mut self, moment: Moment) {
        self.end = moment;
        self.count += 1;
        if moment.instant() < self.first.instant() {
            self.first = moment;
        }
        if moment.instant() >= self.last.instant() {
            self.last = moment;
        }
        let run = self.offsets.last_mut();
        if let Some(run) = run.filter(|r| r.offset == moment.offset) {
            run.last_wall = run.last_wall.max(moment.wall);
        } else if self.offsets.len() < MAX_OFFSET_RUNS {
            self.offsets.push(OffsetRun {
                offset: moment.offset,
                last_wall: moment.wall,
            });
        }
    }
}

/// `groups` are first and last instants.
fn is_within(groups: &[(i64, i64)], moment: Moment) -> bool {
    let instant = moment.instant();
    (groups.iter()).any(|(first, last)| (*first..=*last).contains(&instant))
}

/// Find the times that a wrong clock wrote, as the first and last instant of each group.
///
/// They are few, far from all others, and either too old for a log or out of order: the lines
/// before and after them agree with each other, but not with them.
fn wrong_times(runs: &[Run]) -> Vec<(i64, i64)> {
    if runs.len() < 2 || runs.len() >= MAX_RUNS {
        return Vec::new();
    }
    let span = |run: &Run| (run.first.instant(), run.last.instant());
    let mut by_time: Vec<&Run> = runs.iter().collect();
    by_time.sort_by_key(|run| span(run));
    let mut groups: Vec<((i64, i64), usize)> = Vec::new();
    for run in by_time {
        let (first, last) = span(run);
        match groups.last_mut() {
            Some((group, count)) if first - group.1 <= LONG_STEP => {
                group.1 = group.1.max(last);
                *count += run.count;
            }
            _ => groups.push(((first, last), run.count)),
        }
    }
    let total: usize = runs.iter().map(|run| run.count).sum();
    let (few, many): (Vec<_>, Vec<_>) =
        (groups.into_iter()).partition(|(_, count)| count * MIN_WRONG_SHARE <= total);
    let is_common: Vec<bool> = (runs.iter())
        .map(|run| {
            many.iter()
                .any(|(group, _)| is_within(&[*group], run.first))
        })
        .collect();

    // The common run before each one, and the one after it.
    let mut before = vec![None; runs.len()];
    let mut after = vec![None; runs.len()];
    let mut nearest = None;
    for i in 0..runs.len() {
        before[i] = nearest;
        nearest = if is_common[i] { Some(i) } else { nearest };
    }
    nearest = None;
    for i in (0..runs.len()).rev() {
        after[i] = nearest;
        nearest = if is_common[i] { Some(i) } else { nearest };
    }
    let out_of_order = |i: usize| match (before[i], after[i]) {
        (Some(before), Some(after)) => {
            let (first, last) = span(&runs[i]);
            first < runs[before].end.instant() || last > runs[after].start.instant()
        }
        _ => false,
    };
    // In a log of a clock that was never set, all times are old.
    let is_recent = many.iter().any(|(group, _)| group.0 >= OLDEST_LOG);
    let mut wrong: Vec<(i64, i64)> = few.into_iter().map(|(group, _)| group).collect();
    wrong.retain(|&group| {
        is_recent && group.1 < OLDEST_LOG
            || (0..runs.len()).any(|i| is_within(&[group], runs[i].first) && out_of_order(i))
    });
    wrong
}

pub(crate) struct Timeline {
    /// How each block of each file starts, so that they can be read independently of each other.
    /// Empty for a file without times.
    clocks: Vec<Vec<Clock>>,
    offsets: Vec<OffsetRun>,
    pub first: Moment,
    pub last: Moment,
    /// The same for each file, if it has times.
    pub files: Vec<Option<(Moment, Moment)>>,
    /// How much of the date is known.
    detail: Detail,
    /// What the user should know about how the times of the files were read.
    pub notes: Vec<String>,
    /// Only lines from the first of these instants on and before the second are read.
    window: (Option<i64>, Option<i64>),
}

impl Timeline {
    /// Read only the lines in the times of the filter from now on, as if the logs began and
    /// ended there.
    pub fn limit(&mut self, filter: &Filter) -> Result<(), TimeError> {
        let locate = |typed: &Option<String>| typed.as_deref().map(|t| self.find(t)).transpose();
        let (from, until) = (locate(&filter.from)?, locate(&filter.until)?);
        let note = match (from, until) {
            (None, None) => return Ok(()),
            (Some(from), Some(until)) if until.instant() <= from.instant() => {
                return Err(TimeError(format!(
                    "no lines are read: {} is not after {}",
                    self.format(until),
                    self.format(from)
                )));
            }
            (Some(from), Some(until)) => {
                format!("from {} until {}", self.format(from), self.format(until))
            }
            (Some(from), None) => format!("from {}", self.format(from)),
            (None, Some(until)) => format!("until {}", self.format(until)),
        };
        self.notes.push(format!("Only lines {note} were read."));
        // A time outside the log leaves its start or end as it is.
        let inside =
            |m: &Moment| m.instant() > self.first.instant() && m.instant() <= self.last.instant();
        let (start, end) = (from.filter(inside), until.filter(inside));
        if let Some(from) = start {
            self.first = from;
        }
        if let Some(until) = end {
            // The last time that a line can have.
            self.last = Moment {
                wall: until.wall - 1,
                ..until
            };
        }
        self.window = (from.map(Moment::instant), until.map(Moment::instant));
        Ok(())
    }

    /// Is a line of this time read?
    pub fn keeps(&self, moment: Moment) -> bool {
        let (from, until) = self.window;
        let instant = moment.instant();
        from.is_none_or(|from| instant >= from) && until.is_none_or(|until| instant < until)
    }

    /// Are lines left out by their time?
    pub fn is_limited(&self) -> bool {
        self.window != (None, None)
    }

    /// The samples must be from [`read_samples`] with the same blocks.
    pub fn read(blocks: &mut Blocks, samples: &[Sample]) -> Result<Self, LogError> {
        let Clocks {
            of_file: finders,
            detail,
            notes,
            ..
        } = Clocks::learn(samples, &names(blocks))?;
        let mut current = finders.clone();
        // With the number of runs before each block.
        let mut clocks: Vec<Vec<(Clock, usize)>> = vec![Vec::new(); finders.len()];
        let mut runs: Vec<Vec<Run>> = finders.iter().map(|_| Vec::new()).collect();
        blocks.each(
            |block| -> (usize, Vec<Stamp>) {
                let file = block.file;
                let Some(finder) = &finders[file] else {
                    return (file, Vec::new());
                };
                let lines = block.text.lines();
                let stamps = lines.filter_map(|line| finder.find(line)).collect();
                (file, stamps)
            },
            |(file, stamps)| {
                let Some(clock) = &mut current[file] else {
                    return;
                };
                let runs = &mut runs[file];
                clocks[file].push((clock.clone(), runs.len()));
                for stamp in stamps {
                    let moment = clock.advance(stamp);
                    let is_next = runs.last().is_some_and(|run| {
                        let step = moment.instant() - run.end.instant();
                        step.abs() <= LONG_STEP || runs.len() >= MAX_RUNS
                    });
                    if !is_next {
                        runs.push(Run::new(moment));
                    }
                    runs.last_mut().expect("there is a run").add(moment);
                }
            },
        )?;

        let mut offsets: Vec<OffsetRun> = Vec::new();
        let mut spans: Vec<Option<(Moment, Moment)>> = Vec::new();
        let mut settled: Vec<Vec<Clock>> = Vec::new();
        let mut ignored: Vec<(Moment, usize)> = Vec::new();
        for (runs, clocks) in runs.into_iter().zip(clocks) {
            // A year or a day that was filled in depends on the lines before.
            let wrong: Arc<[(i64, i64)]> = match detail {
                Detail::Full => wrong_times(&runs).into(),
                _ => Arc::default(),
            };
            let is_wrong = |run: &Run| is_within(&wrong, run.first);
            let right = || runs.iter().filter(|run| !is_wrong(run));
            let start = right().next().map(|run| run.start);
            if !clocks.is_empty() && start.is_none() {
                return Err(changed().into());
            }
            let first = right().map(|run| run.first).min_by_key(|m| m.instant());
            let last = right().map(|run| run.last).max_by_key(|m| m.instant());
            spans.push(first.zip(last));
            // The end of the last right run before each one.
            let mut end = start;
            let mut ends = vec![start];
            for run in &runs {
                if !is_wrong(run) {
                    end = Some(run.end);
                }
                ends.push(end);
            }
            let settle = |(mut clock, runs_before): (Clock, usize)| {
                if runs_before == 0 || is_wrong(&runs[runs_before - 1]) {
                    clock.current = ends[runs_before];
                }
                clock.wrong = wrong.clone();
                clock
            };
            settled.push(clocks.into_iter().map(settle).collect());
            ignored.extend(
                (runs.iter().filter(|run| is_wrong(run))).map(|run| (run.start, run.count)),
            );
            let right = (runs.into_iter()).filter(|run| !is_within(&wrong, run.first));
            offsets.extend(right.flat_map(|run| run.offsets));
        }

        // The samples had timestamps, so the logs have some too.
        let all = || spans.iter().flatten();
        let first = all().map(|(first, _)| *first).min_by_key(|m| m.instant());
        let last = all().map(|(_, last)| *last).max_by_key(|m| m.instant());
        let (first, last) = first.zip(last).ok_or_else(changed)?;
        let mut timeline = Timeline {
            clocks: settled,
            offsets,
            first,
            last,
            files: spans,
            detail,
            notes,
            window: (None, None),
        };
        if let Some((example, _)) = ignored.first() {
            let count: usize = ignored.iter().map(|(_, count)| count).sum();
            timeline.notes.push(format!(
                "{} with a time far from the lines around, such as {}. Taken as a wrong clock, so \
                 the time of the line above is used instead",
                if count == 1 {
                    "1 line".to_string()
                } else {
                    format!("{} lines", group_digits(count as u64))
                },
                timeline.format(*example)
            ));
        }
        Ok(timeline)
    }

    /// Reads the times of the lines in one block of a file, if it has any.
    pub fn clock(&self, file: usize, block: usize) -> Option<Clock> {
        let clocks = &self.clocks[file];
        // There are as many clocks as blocks, unless the log is changed while it is read.
        clocks.get(block).or(clocks.last()).cloned()
    }

    /// The time of the last line in one block of a file, unless it is the last block.
    pub fn end_of(&self, file: usize, block: usize) -> Option<Moment> {
        self.clocks[file].get(block + 1)?.current
    }

    /// Find the point in the log that a person means by `typed`.
    ///
    /// Parts that `typed` or the log leaves out are filled in from the log: `15:10` is the last
    /// time that the clock showed 15:10. Both sides of the point must have lines.
    pub fn locate(&self, typed: &str) -> Result<Moment, TimeError> {
        let error = |message: String| Err(TimeError(message));
        let found = self.find(typed)?;
        if found.instant() > self.last.instant() {
            return error(format!(
                "nothing to compare: the log ends at {}, before {}",
                self.format(self.last),
                self.format(found)
            ));
        }
        if found.instant() <= self.first.instant() {
            return error(format!(
                "nothing to compare: the log has no lines before {}, it starts at {}",
                self.format(found),
                self.format(self.first)
            ));
        }
        Ok(found)
    }

    /// The time that a person means by `typed`, which can be before or after the log.
    fn find(&self, typed: &str) -> Result<Moment, TimeError> {
        let error = |message: String| Err(TimeError(message));
        let Some(stamp) = stamp::parse_typed(typed) else {
            return error(format!(
                "can't read \"{typed}\" as a time. Write it like the log does, or like \
                 \"2026-12-04 15:10\", \"Dec 4 15:10\" or \"15:10\""
            ));
        };
        if stamp.offset.is_some() && self.first.offset.is_none() {
            return error(format!(
                "this log doesn't state its time zone, so \"{typed}\" can't be converted. Give \
                 the time as the log would show it, without a zone"
            ));
        }
        if self.detail == Detail::Time && stamp.detail != Detail::Time {
            return error(format!(
                "the times in this log have no date, so \"{typed}\" can't be found. Give only \
                 the time of day"
            ));
        }

        // Without a zone, compare what the clocks showed, so that a log which changes its offset
        // for daylight saving time still means what it says.
        let shift = i64::from(stamp.offset.unwrap_or(0)) * MINUTE;
        let position = |m: Moment| match stamp.offset {
            Some(_) => m.instant(),
            None => m.wall,
        };
        let (low, high) = (position(self.first), position(self.last));
        let candidates: Vec<i64> = match self.detail.min(stamp.detail) {
            Detail::Full => vec![stamp.wall],
            Detail::MonthDay => (civil(low).0 - 1..=civil(high).0 + 1)
                .map(|year| with_year(stamp.wall, year))
                .collect(),
            Detail::Time => (low.div_euclid(DAY) - 1..=high.div_euclid(DAY) + 1)
                .map(|day| day * DAY + stamp.wall)
                .collect(),
        };
        // The latest one inside the log, or else the nearest one.
        let target = candidates
            .into_iter()
            .map(|wall| wall - shift)
            .min_by_key(|t| ((low - t).max(t - high).max(0), -t))
            .expect("there is at least one candidate");
        let offset = self
            .offsets
            .iter()
            .map(|run| Moment {
                wall: run.last_wall,
                offset: run.offset,
            })
            .find(|last| position(*last) >= target)
            .unwrap_or(self.last)
            .offset;
        let found = match stamp.offset {
            Some(_) => Moment::at(target, offset),
            None => Moment {
                wall: target,
                offset,
            },
        };
        Ok(found)
    }

    /// Divide the log into at most [`MAX_BUCKETS`] parts of a round length.
    pub fn buckets(&self) -> Buckets {
        // Aligned to the wall clock, so that buckets start on the hour or at midnight.
        let zone = self.first.wall - self.first.instant();
        let (first, last) = (self.first.instant() + zone, self.last.instant() + zone);
        let widths = [1, 2, 5, 10, 15, 30]
            .iter()
            .map(|n| n * SECOND)
            .chain([1, 2, 5, 10, 15, 30].iter().map(|n| n * MINUTE))
            .chain([1, 2, 3, 6, 12].iter().map(|n| n * HOUR))
            .chain((0..).map(|n| DAY << n));
        for width in widths {
            let start = first.div_euclid(width);
            let count = last.div_euclid(width) - start + 1;
            if count <= MAX_BUCKETS {
                return Buckets {
                    start: Moment::at(start * width - zone, self.first.offset),
                    width,
                    count,
                };
            }
        }
        unreachable!("the widths grow without end")
    }

    /// The time as the log's clock showed it, to the second: `2026-12-04 14:02:11Z`.
    pub fn format(&self, moment: Moment) -> String {
        let (days, time) = (moment.wall.div_euclid(DAY), moment.wall.rem_euclid(DAY));
        let time = format!(
            "{:02}:{:02}:{:02}",
            time / HOUR,
            time / MINUTE % 60,
            time / SECOND % 60
        );
        let (year, month, day) = civil(moment.wall);
        let mut out = match self.detail {
            Detail::Full => format!("{year}-{month:02}-{day:02} {time}"),
            Detail::MonthDay => format!("{month:02}-{day:02} {time}"),
            Detail::Time => {
                let one_day = self.first.wall.div_euclid(DAY) == self.last.wall.div_euclid(DAY);
                match days - self.first.wall.div_euclid(DAY) + 1 {
                    _ if one_day => time,
                    n => format!("day {n} {time}"),
                }
            }
        };
        if let Some(offset) = moment.offset {
            out.push_str(&format_zone(offset));
        }
        out
    }
}

/// `Z` or `+02:00`
fn format_zone(offset: i16) -> String {
    if offset == 0 {
        return "Z".into();
    }
    let sign = if offset < 0 { '-' } else { '+' };
    format!("{sign}{:02}:{:02}", offset.abs() / 60, offset.abs() % 60)
}

/// Fill in the year or day that a timestamp leaves out, given the time of the line before it.
fn complete(stamp: Stamp, previous: Option<i64>) -> i64 {
    let wall = stamp.wall;
    match (stamp.detail, previous) {
        (Detail::Full, _) | (Detail::Time, None) => wall,
        (Detail::MonthDay, None) => {
            // 2000 has a February 29. The first February of the log must fall in it.
            if civil(wall).1 >= 3 {
                with_year(wall, 1999)
            } else {
                wall
            }
        }
        (Detail::MonthDay, Some(previous)) => {
            let year = civil(previous).0;
            (year - 1..=year + 1)
                .map(|y| with_year(wall, y))
                .min_by_key(|w| w.abs_diff(previous))
                .expect("three candidates")
        }
        (Detail::Time, Some(previous)) => {
            // Threads may write lines slightly out of order. A bigger step back is a new day.
            let earliest = previous - HOUR;
            earliest + (wall - earliest).rem_euclid(DAY)
        }
    }
}

/// Equal parts of a log's time span.
pub(crate) struct Buckets {
    pub start: Moment,
    pub width: i64,
    count: i64,
}

/// Divides the lines of a log into consecutive slots of time.
pub(crate) struct Slots {
    /// Instants at which the second, third, ... slot starts.
    edges: Vec<i64>,
    /// Keep example lines only from this slot on.
    pub examples_from: usize,
}

impl Slots {
    pub fn buckets(buckets: &Buckets) -> Self {
        let start = buckets.start.instant();
        Slots {
            edges: (1..buckets.count)
                .map(|i| start + i * buckets.width)
                .collect(),
            examples_from: 0,
        }
    }

    /// The last slot is from `at` on and has all the examples. The slots before it are windows
    /// of half its length, back to `first`. Any two of them that follow each other are a time as
    /// long as the last slot, and something shorter than a window is whole in one such pair,
    /// wherever it starts. If there would be more than [`MAX_WINDOWS`], slot 0 has the time
    /// before them, and else it is empty.
    pub fn windows(first: Moment, at: Moment, last: Moment) -> Self {
        let at = at.instant();
        let width = ((last.instant() - at) / 2).max(1);
        let before = (at - first.instant()).max(0);
        let count = ((before + width - 1) / width).min(MAX_WINDOWS);
        let edges: Vec<i64> = (0..=count).rev().map(|i| at - i * width).collect();
        Slots {
            examples_from: edges.len(),
            edges,
        }
    }

    pub fn len(&self) -> usize {
        self.edges.len() + 1
    }

    pub fn of(&self, moment: Moment) -> usize {
        self.edges.partition_point(|edge| *edge <= moment.instant())
    }
}

/// When the lines of one pattern were written.
#[derive(Debug, Clone)]
pub(crate) struct Tally {
    pub first: Moment,
    pub last: Moment,
    /// How many slots there are.
    slots: usize,
    /// The slots that have lines, in order. There can be thousands of slots, and every line
    /// starts as a tally of its own, so the empty ones are left out.
    filled: Vec<Filled>,
}

/// What one slot of a [`Tally`] has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Filled {
    pub slot: usize,
    /// Entries. A stack trace is one entry with many lines.
    pub count: u64,
    pub lines: u64,
}

impl Tally {
    pub fn new(moment: Moment, slots: usize) -> Self {
        Tally {
            first: moment,
            last: moment,
            slots,
            filled: Vec::new(),
        }
    }

    pub fn add(&mut self, moment: Moment, slot: usize, lines: u64) {
        self.widen(moment, moment);
        let count = 1;
        self.fill(Filled { slot, count, lines });
    }

    pub fn merge(&mut self, other: &Tally) {
        self.widen(other.first, other.last);
        for more in &other.filled {
            self.fill(*more);
        }
    }

    fn fill(&mut self, more: Filled) {
        match self.filled.binary_search_by_key(&more.slot, |f| f.slot) {
            Ok(i) => {
                self.filled[i].count += more.count;
                self.filled[i].lines += more.lines;
            }
            Err(i) => self.filled.insert(i, more),
        }
    }

    /// How many slots there are, with or without lines.
    pub fn slots(&self) -> usize {
        self.slots
    }

    /// The slots that have lines, in order.
    pub fn filled(&self) -> &[Filled] {
        &self.filled
    }

    /// Entries in every slot.
    pub fn counts(&self) -> Vec<u64> {
        let mut counts = vec![0; self.slots];
        for filled in &self.filled {
            counts[filled.slot] = filled.count;
        }
        counts
    }

    fn widen(&mut self, first: Moment, last: Moment) {
        if first.instant() < self.first.instant() {
            self.first = first;
        }
        if last.instant() > self.last.instant() {
            self.last = last;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::Logs;
    use std::io::Cursor;

    fn try_read(text: &str, block_lines: usize) -> Result<Timeline, LogError> {
        let mut blocks = Blocks::new(Cursor::new(text), block_lines);
        Timeline::read(&mut blocks, &[Sample::of(text)])
    }

    fn read(text: &str) -> Timeline {
        try_read(text, 1_000).unwrap()
    }

    /// The time of every line, which must not depend on where blocks end.
    fn times(text: &str) -> Vec<String> {
        let lines: Vec<&str> = text.lines().collect();
        let [whole, parts] = [lines.len(), 2].map(|block_lines| {
            let timeline = try_read(text, block_lines).unwrap();
            let mut times = Vec::new();
            for (i, block) in lines.chunks(block_lines).enumerate() {
                let mut clock = timeline.clock(0, i).unwrap();
                times.extend(block.iter().map(|line| timeline.format(clock.read(line))));
            }
            times
        });
        assert_eq!(whole, parts);
        whole
    }

    fn located(text: &str, typed: &str) -> String {
        let timeline = read(text);
        match timeline.locate(typed) {
            Ok(moment) => timeline.format(moment),
            Err(e) => e.to_string(),
        }
    }

    fn day_with(at: usize, line: &str) -> String {
        let mut lines: Vec<String> = (0..60)
            .map(|i| format!("2026-12-04T14:{i:02}:00Z tick"))
            .collect();
        lines.insert(at, line.to_string());
        lines.join("\n")
    }

    #[test]
    fn a_wrong_clock_is_ignored() {
        for time in ["1970-01-01T00:00:03Z", "2038-01-19T03:14:07Z"] {
            let text = day_with(30, &format!("{time} boot"));
            assert_eq!(times(&text)[29..32].join(" "), {
                "2026-12-04 14:29:00Z 2026-12-04 14:29:00Z 2026-12-04 14:30:00Z"
            });
            let timeline = read(&text);
            assert_eq!(timeline.format(timeline.first), "2026-12-04 14:00:00Z");
            assert_eq!(timeline.format(timeline.last), "2026-12-04 14:59:00Z");
            assert_eq!(timeline.notes.len(), 1);
            assert!(
                timeline.notes[0].starts_with("1 line with a time far from"),
                "{:?}",
                timeline.notes
            );
            assert_eq!(located(&text, "15:10"), {
                "nothing to compare: the log ends at 2026-12-04 14:59:00Z, before \
                 2026-12-04 15:10:00Z"
            });
        }
        // The clock is set soon after the start.
        let text = day_with(0, "1970-01-01T00:00:03Z boot");
        assert_eq!(times(&text)[0], "2026-12-04 14:00:00Z");
        let text = day_with(60, "1970-01-01T00:00:03Z boot");
        assert_eq!(times(&text)[60], "2026-12-04 14:59:00Z");
    }

    #[test]
    fn short_dates_are_read_the_same_way_in_the_whole_file() {
        let days = |line: fn(usize) -> String| -> String { (3..=20).map(line).collect() };
        // Day, month and year. Alone, the line of the 15th could as well be from 2015.
        let text = days(|day| format!("{day:02}/12/26 14:02:11 INFO up\n"));
        let all = times(&text);
        assert_eq!(all[0], "2026-12-03 14:02:11");
        assert_eq!(all[12], "2026-12-15 14:02:11");
        assert_eq!(all[17], "2026-12-20 14:02:11");
        // Year, month and day, also in an old log.
        let text = days(|day| format!("09/12/{day:02} 14:02:11 INFO up\n"));
        let all = times(&text);
        assert_eq!(all[0], "2009-12-03 14:02:11");
        assert_eq!(all[17], "2009-12-20 14:02:11");
    }

    #[test]
    fn times_that_may_be_right_are_kept() {
        // Old lines of a quiet log, in order.
        let text = day_with(0, "2024-02-03T10:00:00Z installed");
        assert_eq!(times(&text)[0], "2024-02-03 10:00:00Z");
        // The clock was never set.
        let text = day_with(0, "1970-01-01T00:00:03Z boot").replace("2026-12", "1970-03");
        assert_eq!(times(&text)[0], "1970-01-01 00:00:03Z");
        // Too many to be a mistake.
        let old = "2025-01-01T00:00:00Z import\n".repeat(10);
        let text = day_with(30, old.trim_end());
        assert_eq!(times(&text)[30], "2025-01-01 00:00:00Z");
        assert!(read(&text).notes.is_empty());
    }

    #[test]
    fn lines_without_a_time_get_the_one_above() {
        assert_eq!(
            times(
                "starting\nup\nready\n2026-12-04 14:02:11 ERROR x\n  at y\n2026-12-04 14:02:12 up"
            ),
            [
                "2026-12-04 14:02:11",
                "2026-12-04 14:02:11",
                "2026-12-04 14:02:11",
                "2026-12-04 14:02:11",
                "2026-12-04 14:02:11",
                "2026-12-04 14:02:12",
            ]
        );
    }

    #[test]
    fn dates_inside_messages_are_ignored() {
        let mut text = "2026-12-04 14:02:11 INFO up\n".repeat(50);
        text.push_str("valid until 2036-01-01 00:00:00\n");
        assert_eq!(read(&text).last, read(&text).first);
    }

    #[test]
    fn midnight_and_new_year_are_found_from_the_order() {
        assert_eq!(
            times("18:00:00 a\n09:00:00 b\n08:59:59 c\n23:59:59 d\n00:00:01 e\n23:59:59 f"),
            [
                "day 1 18:00:00",
                "day 2 09:00:00",
                "day 2 08:59:59",
                "day 2 23:59:59",
                "day 3 00:00:01",
                "day 2 23:59:59",
            ]
        );
        let text = "Dec 31 23:59:59 web a\nJan  1 00:00:01 web b\nFeb 29 10:00:00 web c";
        let timeline = read(text);
        assert!(timeline.first.instant() < timeline.last.instant());
        assert_eq!(times(text)[1..], ["01-01 00:00:01", "02-29 10:00:00"]);
    }

    #[test]
    fn no_timestamps_is_an_error() {
        for text in ["", "INFO up\nINFO down\n"] {
            let error = try_read(text, 10).err().unwrap().to_string();
            assert!(error.starts_with("no timestamps found"), "{error}");
        }
    }

    #[test]
    fn typed_times_are_completed_from_the_log() {
        let log = "2026-12-03T10:00:00Z a\n2026-12-05T12:00:00Z b";
        for (typed, expected) in [
            ("2026-12-04 15:10", "2026-12-04 15:10:00Z"),
            ("2026-12-04T15:10:00+05:00", "2026-12-04 10:10:00Z"),
            ("Dec 4 15:10", "2026-12-04 15:10:00Z"),
            ("11:00", "2026-12-05 11:00:00Z"),
            ("15:10", "2026-12-04 15:10:00Z"),
        ] {
            assert_eq!(located(log, typed), expected, "{typed}");
        }

        let syslog = "Dec 30 10:00:00 web a\nJan  2 10:00:00 web b";
        assert_eq!(located(syslog, "2027-01-01"), "01-01 00:00:00");
        assert_eq!(located(syslog, "Dec 31 09:30"), "12-31 09:30:00");
        assert_eq!(located("23:00:00 a\n01:00:00 b", "0:30"), "day 2 00:30:00");
    }

    #[test]
    fn a_log_that_changes_its_offset_is_read_by_its_own_clock() {
        // Clocks went back by an hour at 03:00.
        let log = "2026-10-25T01:00:00+02:00 a\n2026-10-25T09:00:00+01:00 b\n\
                   2026-10-25T12:00:00+01:00 c";
        assert_eq!(located(log, "08:00"), "2026-10-25 08:00:00+01:00");
        assert_eq!(located(log, "07:00Z"), "2026-10-25 08:00:00+01:00");
    }

    #[test]
    fn times_that_cannot_be_used_are_explained() {
        let log = "2026-12-04 14:00:00 a\n2026-12-04 16:00:00 b";
        for (log, typed, message) in [
            (log, "noon", "can't read \"noon\""),
            (log, "15:10Z", "doesn't state its time zone"),
            (log, "17:00", "ends at 2026-12-04 16:00:00, before"),
            (log, "2026-12-04", "no lines before 2026-12-04 00:00:00"),
            ("14:00:00 a\n16:00:00 b", "Dec 4 15:10", "have no date"),
        ] {
            let error = located(log, typed);
            assert!(error.contains(message), "{typed}: {error}");
        }
    }

    #[test]
    fn buckets_are_round_and_cover_the_log() {
        for (last, start, seconds, count) in [
            ("2026-12-04 14:03:07", "2026-12-04 14:03:07", 1, 1),
            ("2026-12-04 15:58:00", "2026-12-04 14:00:00", 600, 12),
            ("2026-12-09 01:00:00", "2026-12-04 12:00:00", 43_200, 10),
            ("2027-12-04 00:00:00", "2026-10-10 00:00:00", 64 * 86_400, 7),
        ] {
            let text = format!("2026-12-04 14:03:07 a\n{last} b");
            let timeline = read(&text);
            let buckets = timeline.buckets();
            assert_eq!(
                (
                    timeline.format(buckets.start).as_str(),
                    buckets.width / SECOND,
                    buckets.count
                ),
                (start, seconds, count),
                "{last}"
            );
            let slots = Slots::buckets(&buckets);
            assert_eq!(slots.of(timeline.first), 0);
            assert_eq!(slots.of(timeline.last), slots.len() - 1);
        }
    }

    /// The order of the files and the timeline of logs that are read together.
    fn read_files(files: &[(&str, &str)]) -> (Vec<String>, Result<Timeline, LogError>) {
        let mut logs = Logs::default();
        for (name, text) in files {
            let input = Cursor::new(text.as_bytes().to_vec());
            logs.add_reader(*name, input).unwrap();
        }
        let mut blocks = Blocks::new(logs, 2);
        let samples = read_samples(&mut blocks).unwrap();
        let names = names(&blocks).into_iter().map(String::from).collect();
        (names, Timeline::read(&mut blocks, &samples))
    }

    fn span(timeline: &Timeline) -> (String, String) {
        (
            timeline.format(timeline.first),
            timeline.format(timeline.last),
        )
    }

    #[test]
    fn rotated_logs_are_read_oldest_first() {
        let (names, timeline) = read_files(&[
            ("app.log", "Jan  1 00:10:00 c\nJan  1 00:20:00 d\n"),
            ("notes", "no time\n"),
            ("app.log.1", "Dec 31 23:40:00 a\nJan  1 00:01:00 b\n"),
        ]);
        assert_eq!(names, ["app.log.1", "app.log", "notes"]);
        let timeline = timeline.unwrap();
        let expected = ("12-31 23:40:00".into(), "01-01 00:20:00".into());
        assert_eq!(span(&timeline), expected);
        assert!(timeline.clock(2, 0).is_none());
        assert_eq!(
            timeline.notes,
            ["No times found, so not compared or shown with times: notes"]
        );
    }

    #[test]
    fn files_with_different_zones_are_shown_in_utc() {
        let (_, timeline) = read_files(&[
            ("a", "2026-12-04 14:00:00+02:00 x\n"),
            ("b", "2026-12-04T11:00:00Z x\n"),
            ("c", "2026-12-04 15:00:00 x\n"),
        ]);
        let timeline = timeline.unwrap();
        // The zone of c is taken from a file that states one.
        let expected = ("2026-12-04 11:00:00Z".into(), "2026-12-04 15:00:00Z".into());
        assert_eq!(span(&timeline), expected);
        assert_eq!(
            timeline.notes,
            [
                "No time zone stated, so taken as Z: c",
                "The files use several time zones, so all times are in UTC",
            ]
        );
        let found = timeline.locate("11:30").unwrap();
        assert_eq!(timeline.format(found), "2026-12-04 11:30:00Z");
    }

    #[test]
    fn missing_dates_come_from_other_files_or_the_file_is_left_out() {
        let (names, timeline) = read_files(&[
            ("time", "14:00:00 x\n"),
            ("syslog", "Dec  4 14:00:00 x\n"),
            ("app", "2026-12-03 14:00:00 x\n"),
        ]);
        assert_eq!(names, ["app", "syslog", "time"]);
        let timeline = timeline.unwrap();
        let expected = ("2026-12-03 14:00:00".into(), "2026-12-04 14:00:00".into());
        assert_eq!(span(&timeline), expected);
        assert_eq!(
            timeline.notes,
            ["The times have no date, so not compared or shown with times: time"]
        );

        let (_, timeline) = read_files(&[("a", "x\n"), ("b", "y\n")]);
        let error = timeline.err().unwrap().to_string();
        assert!(error.starts_with("no timestamps found in these logs."));
    }
}
