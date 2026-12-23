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
//! - Times are kept as the log wrote them. A log that doesn't state its time zone is never
//!   converted.

use std::collections::HashMap;
use std::fmt;
use std::io::{self, Read, Seek};
use std::sync::Arc;

use crate::blocks::{changed, Blocks};
use crate::sample::Sample;
use crate::stamp::{self, civil, with_year, Detail, Layout, Stamp, DAY, HOUR, MINUTE, SECOND};

/// A layout must account for at least 1 in this many timestamps, or it is ignored.
const MIN_LAYOUT_SHARE: usize = 20;
/// At least 1 in this many lines must have a timestamp.
const MIN_STAMPED_SHARE: usize = 100;
/// At most this many buckets in [`Timeline::buckets`].
const MAX_BUCKETS: i64 = 12;
/// A log that changes its offset more often than this mixes time zones, so which one it used at
/// a given time has no answer.
const MAX_OFFSET_RUNS: usize = 100_000;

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
}

impl fmt::Display for LogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LogError::Read(e) => e.fmt(f),
            LogError::Time(e) => e.fmt(f),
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
    zone: Option<i16>,
    /// The last timestamp, or a date to start from.
    previous: Option<i64>,
    current: Option<Moment>,
}

impl Clock {
    /// Learn from a sample of the log where its timestamps are.
    fn new(sample: &Sample) -> Result<(Self, Detail), TimeError> {
        let found: Vec<(Stamp, Layout)> = sample.lines().filter_map(stamp::find).collect();
        if found.is_empty() || found.len() < sample.len() / MIN_STAMPED_SHARE {
            return Err(TimeError(
                "no timestamps found in this log. Formats such as 2026-12-04T14:02:11Z, \
                 2026-12-04 14:02:11,123, 04/Dec/2026:14:02:11 +0000, Dec 4 14:02:11 and \
                 14:02:11 are read, near the start of the line or in a JSON time field"
                    .into(),
            ));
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
            // A line that doesn't state its zone is taken to be in the zone that others state.
            zone: stamps().find_map(|s| s.offset),
            previous: stamps().find(|s| s.detail == Detail::Full).map(|s| s.wall),
            current: None,
        };
        let detail = stamps().map(|s| s.detail).max().unwrap_or(Detail::Time);
        Ok((clock, detail))
    }

    fn find(&self, line: &str) -> Option<Stamp> {
        stamp::find(line)
            .filter(|(_, layout)| self.layouts.contains(layout))
            .map(|(stamp, _)| stamp)
    }

    fn advance(&mut self, stamp: Stamp) -> Moment {
        let wall = complete(stamp, self.previous);
        self.previous = Some(wall);
        let moment = Moment {
            wall,
            offset: self.zone.map(|zone| stamp.offset.unwrap_or(zone)),
        };
        self.current = Some(moment);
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

/// Consecutive timestamps with the same offset.
struct OffsetRun {
    offset: Option<i16>,
    /// The latest time that the log's clock showed.
    last_wall: i64,
}

pub(crate) struct Timeline {
    /// How each block starts, so that they can be read independently of each other.
    clocks: Vec<Clock>,
    offsets: Vec<OffsetRun>,
    pub first: Moment,
    pub last: Moment,
    /// How much of the date is known.
    detail: Detail,
}

impl Timeline {
    pub fn read<R: Read + Seek + Send>(
        blocks: &mut Blocks<R>,
        sample: &Sample,
    ) -> Result<Self, LogError> {
        let (mut clock, detail) = Clock::new(sample)?;
        let finder = clock.clone();
        let mut clocks: Vec<Clock> = Vec::new();
        let mut offsets: Vec<OffsetRun> = Vec::new();
        let mut start = None;
        let mut span: Option<(Moment, Moment)> = None;
        blocks.each(
            |block| -> Vec<Stamp> {
                let text = block.into_text();
                text.lines().filter_map(|line| finder.find(line)).collect()
            },
            |stamps| {
                clocks.push(clock.clone());
                for stamp in stamps {
                    let moment = clock.advance(stamp);
                    start.get_or_insert(moment);
                    let (first, last) = span.get_or_insert((moment, moment));
                    if moment.instant() < first.instant() {
                        *first = moment;
                    }
                    if moment.instant() >= last.instant() {
                        *last = moment;
                    }
                    let run = offsets.last_mut().filter(|r| r.offset == moment.offset);
                    if let Some(run) = run {
                        run.last_wall = run.last_wall.max(moment.wall);
                    } else if offsets.len() < MAX_OFFSET_RUNS {
                        offsets.push(OffsetRun {
                            offset: moment.offset,
                            last_wall: moment.wall,
                        });
                    }
                }
            },
        )?;

        // The sample had timestamps, so the log has some too.
        let (first, last) = span.ok_or_else(changed)?;
        for clock in &mut clocks {
            clock.current = clock.current.or(start);
        }
        Ok(Timeline {
            clocks,
            offsets,
            first,
            last,
            detail,
        })
    }

    /// Reads the times of the lines in one block.
    pub fn clock(&self, block: usize) -> Clock {
        // There are as many clocks as blocks, unless the log is changed while it is read.
        let last = self.clocks.len() - 1;
        self.clocks[block.min(last)].clone()
    }

    /// Find the point in the log that a person means by `typed`.
    ///
    /// Parts that `typed` or the log leaves out are filled in from the log: `15:10` is the last
    /// time that the clock showed 15:10. Both sides of the point must have lines.
    pub fn locate(&self, typed: &str) -> Result<Moment, TimeError> {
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
        match moment.offset {
            None => {}
            Some(0) => out.push('Z'),
            Some(o) => {
                let sign = if o < 0 { '-' } else { '+' };
                out.push_str(&format!("{sign}{:02}:{:02}", o.abs() / 60, o.abs() % 60));
            }
        }
        out
    }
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

    /// Slot 0 is before `at`, slot 1 is from `at` on and has all the examples.
    pub fn split(at: Moment) -> Self {
        Slots {
            edges: vec![at.instant()],
            examples_from: 1,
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
    /// Entries per slot. A stack trace is one entry with many lines.
    pub counts: Vec<u64>,
    /// Lines per slot.
    pub lines: Vec<u64>,
}

impl Tally {
    pub fn new(moment: Moment, slots: usize) -> Self {
        Tally {
            first: moment,
            last: moment,
            counts: vec![0; slots],
            lines: vec![0; slots],
        }
    }

    pub fn add(&mut self, moment: Moment, slot: usize, lines: u64) {
        self.widen(moment, moment);
        self.counts[slot] += 1;
        self.lines[slot] += lines;
    }

    pub fn merge(&mut self, other: &Tally) {
        self.widen(other.first, other.last);
        for (mine, theirs) in self.counts.iter_mut().zip(&other.counts) {
            *mine += theirs;
        }
        for (mine, theirs) in self.lines.iter_mut().zip(&other.lines) {
            *mine += theirs;
        }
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
    use std::io::Cursor;

    fn try_read(text: &str, block_lines: usize) -> Result<Timeline, LogError> {
        let mut blocks = Blocks::new(Cursor::new(text), block_lines);
        Timeline::read(&mut blocks, &Sample::of(text))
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
                let mut clock = timeline.clock(i);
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
}
