//! Reading the timestamp of one log line.
//!
//! | format                                             | example                           |
//! |----------------------------------------------------|-----------------------------------|
//! | ISO 8601 and its relatives                         | `2026-12-04T14:02:11.123+02:00`   |
//! | with a comma (log4j, Python)                       | `2026-12-04 14:02:11,123`         |
//! | compact                                            | `20261204T140211Z`                |
//! | two-digit year first (Spark)                       | `26/12/04 14:02:11`               |
//! | two-digit year last                                | `04/12/26 14:02:11`               |
//! | web server access logs, Tomcat                     | `04/Dec/2026:14:02:11 +0200`      |
//! | `ctime`, Apache errors                             | `Fri Dec  4 14:02:11 2026`        |
//! | `java.util.logging`                                | `Dec 04, 2026 2:02:11 PM`         |
//! | syslog, without a year                             | `Dec  4 14:02:11`                 |
//! | Android and klog, without a year                   | `12-04 14:02:11.123`, `I1204 ...` |
//! | time of day only                                   | `14:02:11.123`                    |
//! | any of these with AM or PM                         | `2026-12-04 2:02:11 PM`           |
//! | seconds or milliseconds since 1970                 | `1796392931.123`                  |
//!
//! `12/04/2026` is left alone, because it can mean April or December. A time after a number is
//! ignored for the same reason: that number may be a date that could not be read.
//!
//! In `04/12/26`, either end can be the year. The other lines of the log tell, so
//! [`timeline`](crate::timeline) says which one it is. A line on its own is read with the year
//! first, unless only the last number can be the year of a log (see [`FIRST_SHORT_YEAR`]). Then it
//! is taken as day, month and year.

use crate::json;

pub(crate) const SECOND: i64 = 1_000;
pub(crate) const MINUTE: i64 = 60 * SECOND;
pub(crate) const HOUR: i64 = 60 * MINUTE;
pub(crate) const DAY: i64 = 24 * HOUR;

/// A timestamp may start in one of this many leading words, e.g. after a level or a host.
const MAX_WORDS: usize = 5;
/// Stop looking for a timestamp after this many bytes.
const MAX_BYTES: usize = 200;

/// A year of two digits is at least this one. Spark, which writes the year first, is from 2010.
const FIRST_SHORT_YEAR: i64 = 10;

const MONTHS: [&[u8; 3]; 12] = [
    b"jan", b"feb", b"mar", b"apr", b"may", b"jun", b"jul", b"aug", b"sep", b"oct", b"nov", b"dec",
];

/// How much of the date a timestamp states. Ordered from least to most.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Detail {
    /// Only the time of day. `wall` is on day 0.
    Time,
    /// Month and day but no year. `wall` is in the leap year 2000.
    MonthDay,
    Full,
}

/// A timestamp as written in the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stamp {
    /// Milliseconds since 1970 of what the clock showed, ignoring the time zone.
    pub wall: i64,
    /// Minutes ahead of UTC, if stated.
    pub offset: Option<i16>,
    pub detail: Detail,
}

/// Where in a line a timestamp was found: its format, and how many words come before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Layout {
    format: Format,
    word: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Format {
    Json,
    Date(Detail),
    Epoch,
}

/// Find the timestamp of a log line.
pub(crate) fn find(line: &str) -> Option<(Stamp, Layout)> {
    find_as(line, None)
}

/// Find the timestamp of a line of a log in which a date such as `04/12/26` is known to start
/// with the day, or with the year. `None` if that is not known.
pub(crate) fn find_as(line: &str, day_first: Option<bool>) -> Option<(Stamp, Layout)> {
    let find_in_text = |text| find_in_text(text, day_first);
    let Some((prefix, time)) = json::time_field(line) else {
        return find_in_text(line);
    };
    let layout = Layout {
        format: Format::Json,
        word: 0,
    };
    let own = time.map(|stamp| (stamp, layout));
    // Docker and Kubernetes stamp every line, text or JSON, with one clock that states its zone.
    // The app's clock may be in another zone without saying so.
    match find_in_text(prefix) {
        Some((s, layout)) if s.detail == Detail::Full && s.offset.is_some() => Some((s, layout)),
        other => own.or(other),
    }
}

fn find_in_text(line: &str, day_first: Option<bool>) -> Option<(Stamp, Layout)> {
    let bytes = line.as_bytes();
    let mut words = 0;
    let mut at_boundary = true;
    let mut after_number = false; // does the word before start with a digit?
    let mut number = false; // does this word?
    let mut after_name = false; // is the word before the `|` of `web_1  | 14:02:11`?
    let mut i = 0;
    while i < bytes.len().min(MAX_BYTES) {
        let b = bytes[i];
        if b == 0x1b {
            // Skip a terminal color such as ESC[2m.
            let end = bytes[i..].iter().position(|&b| b == b'm')?;
            i += end + 1;
            at_boundary = true;
            continue;
        }
        if at_boundary && b.is_ascii_alphanumeric() {
            number |= b.is_ascii_digit();
            let mut cursor = Cursor {
                rest: &bytes[i..],
                day_first,
            };
            let (stamp, epoch) = match cursor.date_time(false) {
                Some(s) => (Some(s), false),
                None => (epoch(&bytes[i..]), true),
            };
            // Bare numbers and times deep in a line are more likely to be something else.
            let max_word = match stamp {
                Some(s) if s.detail == Detail::Time && after_number => 0,
                Some(s) if s.detail == Detail::Time && after_name => 3,
                Some(s) if !epoch && s.detail != Detail::Time => MAX_WORDS,
                _ => 2,
            };
            if let Some(stamp) = stamp.filter(|_| words < max_word) {
                let format = if epoch {
                    Format::Epoch
                } else {
                    Format::Date(stamp.detail)
                };
                let word = words as u8;
                return Some((stamp, Layout { format, word }));
            }
        }
        if b.is_ascii_whitespace() && !bytes[i + 1..].first().is_some_and(u8::is_ascii_whitespace) {
            words += 1;
            after_number = number;
            after_name = words == 2 && bytes[..i].trim_ascii_end().ends_with(b" |");
            number = false;
            if words == MAX_WORDS {
                return None;
            }
        }
        at_boundary = b.is_ascii_whitespace() || b"[(\"'=|>".contains(&b);
        i += 1;
    }
    None
}

/// Read a timestamp that a person typed: any format from the module docs, and the seconds or
/// the time of day may be missing.
pub(crate) fn parse_typed(s: &str) -> Option<Stamp> {
    let bytes = s.trim().as_bytes();
    let mut cursor = Cursor::new(bytes);
    if let Some(stamp) = cursor.date_time(true) {
        return cursor.rest.is_empty().then_some(stamp);
    }
    // The end is checked first, because `epoch` stops at the first word.
    if bytes.iter().all(|b| b.is_ascii_digit() || *b == b'.') {
        if let Some(stamp) = epoch(bytes) {
            return Some(stamp);
        }
    }
    let mut cursor = Cursor::new(bytes);
    let (wall, detail) = cursor.date()?;
    cursor.rest.is_empty().then_some(Stamp {
        wall,
        offset: None,
        detail,
    })
}

/// What follows a timestamp at the start of `s`.
pub(crate) fn strip(s: &str) -> Option<&str> {
    let mut cursor = Cursor::new(s.as_bytes());
    cursor.date_time(false)?;
    let rest = s.get(s.len() - cursor.rest.len()..)?;
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then_some(rest)
}

/// A timestamp in a JSON string.
pub(crate) fn parse_string(s: &str) -> Option<Stamp> {
    let bytes = s.trim().as_bytes();
    Cursor::new(bytes)
        .date_time(false)
        .or_else(|| from_epoch(s.trim().parse().ok()?))
}

/// Seconds, milliseconds, microseconds or nanoseconds since 1970, told apart by their size.
/// Covers 2001 to 2128 and is never a small number such as a duration.
pub(crate) fn from_epoch(n: f64) -> Option<Stamp> {
    let ms = [1e3, 1.0, 1e-3, 1e-6]
        .into_iter()
        .map(|to_ms| n * to_ms)
        .find(|ms| (1e12..5e12).contains(ms))?;
    Some(Stamp {
        wall: ms.round() as i64,
        offset: Some(0),
        detail: Detail::Full,
    })
}

/// A word that is a number of seconds or milliseconds since 1970.
fn epoch(s: &[u8]) -> Option<Stamp> {
    let len = s
        .iter()
        .take_while(|b| b.is_ascii_digit() || **b == b'.')
        .count();
    let digits = s.iter().take_while(|b| b.is_ascii_digit()).count();
    if !(digits == 10 || (digits == 13 && len == 13)) || !ends_word(&s[len..]) {
        return None;
    }
    from_epoch(std::str::from_utf8(&s[..len]).ok()?.parse().ok()?)
}

fn ends_word(rest: &[u8]) -> bool {
    !rest
        .first()
        .is_some_and(|b| b.is_ascii_alphanumeric() || b"-_/".contains(b))
}

/// Reads from the front of `rest`. A method that returns `None` may have read part of it, so
/// alternatives are tried on a copy.
#[derive(Clone, Copy)]
struct Cursor<'a> {
    rest: &'a [u8],
    /// Whether `04/12/26` starts with the day, if the log has told.
    day_first: Option<bool>,
}

impl<'a> Cursor<'a> {
    fn new(rest: &'a [u8]) -> Self {
        Cursor {
            rest,
            day_first: None,
        }
    }

    /// Run `f`, and undo what it read if it fails.
    fn attempt<T>(&mut self, f: impl FnOnce(&mut Self) -> Option<T>) -> Option<T> {
        let mut copy = *self;
        let value = f(&mut copy)?;
        *self = copy;
        Some(value)
    }

    /// Exactly `len` digits.
    fn digits(&mut self, len: usize) -> Option<i64> {
        let (digits, rest) = self.rest.split_at_checked(len)?;
        let mut n = 0;
        for d in digits {
            n = n * 10 + i64::from(d.is_ascii_digit().then(|| d - b'0')?);
        }
        self.rest = rest;
        Some(n)
    }

    /// One of the bytes in `set`.
    fn one_of(&mut self, set: &[u8]) -> Option<u8> {
        let (&b, rest) = self.rest.split_first()?;
        set.contains(&b).then(|| {
            self.rest = rest;
            b
        })
    }

    fn spaces(&mut self) -> Option<()> {
        self.one_of(b" ")?;
        while self.one_of(b" ").is_some() {}
        Some(())
    }

    fn month_name(&mut self) -> Option<i64> {
        let (name, rest) = self.rest.split_at_checked(3)?;
        let i = MONTHS.iter().position(|m| name.eq_ignore_ascii_case(*m))?;
        self.rest = rest;
        Some(i as i64 + 1)
    }

    /// A date and a time, or a time alone. With `short`, the seconds may be missing.
    fn date_time(&mut self, short: bool) -> Option<Stamp> {
        // Most words are neither, so reject them cheaply.
        if !self.rest.get(..2)?.iter().any(u8::is_ascii_digit)
            && !self.rest[0].is_ascii_alphabetic()
        {
            return None;
        }
        let parts = self.attempt(|c| {
            let (mut date, mut detail) = c.date()?;
            c.attempt(|c| c.one_of(b"T:-").map(drop)).or_else(|| {
                c.one_of(b",");
                c.spaces()
            })?;
            let compact = |c: &mut Self| {
                let time = c.digits(2)? * HOUR + c.digits(2)? * MINUTE + c.digits(2)? * SECOND;
                (time < DAY).then_some(time)
            };
            let time = c
                .attempt(|c| c.time(short, 1))
                .or_else(|| c.attempt(compact))?;
            let mut offset = c.offset();
            // ctime puts the year last: `Dec  4 14:02:11 2026`, or `14:02:11 UTC 2026`.
            if detail == Detail::MonthDay {
                let year = c.attempt(|c| {
                    c.spaces()?;
                    c.digits(4)
                        .filter(|y| (1970..2100).contains(y) && ends_word(c.rest))
                });
                if let Some(year) = year {
                    let (_, month, day) = civil(date);
                    date = days(year, month, day)? * DAY;
                    detail = Detail::Full;
                    offset = offset.or_else(|| c.offset());
                }
            }
            Some((date + time, offset, detail))
        });
        let (wall, offset, detail) = parts.or_else(|| {
            self.attempt(|c| {
                let time = c.time(short, 2)?;
                Some((time, c.offset(), Detail::Time))
            })
        })?;
        (!self.rest.first().is_some_and(u8::is_ascii_alphanumeric)).then_some(Stamp {
            wall,
            offset,
            detail,
        })
    }

    /// Milliseconds since 1970 of the start of a day.
    fn date(&mut self) -> Option<(i64, Detail)> {
        let full = |year, month, day| Some((days(year, month, day)? * DAY, Detail::Full));
        let month_day = |month, day| Some((days(2000, month, day)? * DAY, Detail::MonthDay));
        let year = |y: i64| (1970..2100).contains(&y).then_some(y);

        // 2026-12-04, 2026/12/04, 2026.12.04
        self.attempt(|c| {
            let y = year(c.digits(4)?)?;
            let sep = c.one_of(b"-/.")?;
            let m = c.digits(2)?;
            c.one_of(&[sep])?;
            full(y, m, c.digits(2)?)
        })
        // 20261204
        .or_else(|| self.attempt(|c| full(year(c.digits(4)?)?, c.digits(2)?, c.digits(2)?)))
        // 26/12/04, or 04/12/26
        .or_else(|| {
            self.attempt(|c| {
                let first = c.digits(2)?;
                c.one_of(b"/")?;
                let m = c.digits(2)?;
                c.one_of(b"/")?;
                let last = c.digits(2)?;
                c.rest.first().is_none_or(|b| *b == b' ').then_some(())?;
                let only_last_is_a_year = first < FIRST_SHORT_YEAR && last >= FIRST_SHORT_YEAR;
                if c.day_first.unwrap_or(only_last_is_a_year) {
                    full(2000 + last, m, first)
                } else {
                    full(2000 + first, m, last)
                }
            })
        })
        // 04/Dec/2026, 04-Dec-2026
        .or_else(|| {
            self.attempt(|c| {
                let d = c.digits(2)?;
                let sep = c.one_of(b"-/")?;
                let m = c.month_name()?;
                c.one_of(&[sep])?;
                full(year(c.digits(4)?)?, m, d)
            })
        })
        // 12-04
        .or_else(|| {
            self.attempt(|c| {
                let m = c.digits(2)?;
                c.one_of(b"-")?;
                let d = c.digits(2)?;
                c.rest.first().is_none_or(|b| *b == b' ').then_some(())?;
                month_day(m, d)
            })
        })
        // I1204, from klog
        .or_else(|| {
            self.attempt(|c| {
                c.one_of(b"IWEF")?;
                let (m, d) = (c.digits(2)?, c.digits(2)?);
                c.rest.first().is_some_and(|b| *b == b' ').then_some(())?;
                month_day(m, d)
            })
        })
        // Dec  4, Fri Dec 04, Dec 4 2026
        .or_else(|| {
            self.attempt(|c| {
                let weekday_and_month = |c: &mut Self| {
                    let (weekday, rest) = c.rest.split_at_checked(3)?;
                    c.rest = rest;
                    c.spaces()?;
                    weekday
                        .iter()
                        .all(u8::is_ascii_alphabetic)
                        .then(|| c.month_name())?
                };
                let m = c.attempt(weekday_and_month).or_else(|| c.month_name())?;
                c.spaces()?;
                let d = c.up_to_two_digits(1)?;
                let y = c.attempt(|c| {
                    c.one_of(b",");
                    c.spaces()?;
                    let y = year(c.digits(4)?)?;
                    ends_word(c.rest).then_some(y)
                });
                match y {
                    Some(y) => full(y, m, d),
                    None => month_day(m, d),
                }
            })
        })
    }

    /// One or two digits, or exactly two if `min` is 2.
    fn up_to_two_digits(&mut self, min: usize) -> Option<i64> {
        self.attempt(|c| c.digits(2))
            .or_else(|| self.attempt(|c| c.digits(1).filter(|_| min == 1)))
    }

    /// `14:02:11` with an optional fraction after `.`, `,` or `:`. Minutes and seconds have at
    /// least `min` digits.
    fn time(&mut self, short: bool, min: usize) -> Option<i64> {
        let h = self.up_to_two_digits(1)?;
        self.one_of(b":")?;
        let m = self.up_to_two_digits(min)?;
        let s = self.attempt(|c| {
            c.one_of(b":")?;
            c.up_to_two_digits(min)
        });
        let s = if short { s.unwrap_or(0) } else { s? };
        // 60 is a leap second.
        if h > 23 || m > 59 || s > 60 {
            return None;
        }
        let ms = self.attempt(|c| {
            c.one_of(b".,:")?;
            let len = c.rest.iter().take_while(|b| b.is_ascii_digit()).count();
            let mut padded = [b'0'; 3];
            let kept = len.min(3);
            padded[..kept].copy_from_slice(&c.rest[..kept]);
            c.rest = &c.rest[len..];
            (len > 0).then(|| Cursor::new(&padded).digits(3))?
        });
        let h = match self.attempt(Self::is_afternoon) {
            Some(afternoon) if (1..=12).contains(&h) => h % 12 + if afternoon { 12 } else { 0 },
            _ => h,
        };
        Some(h * HOUR + m * MINUTE + s.min(59) * SECOND + ms.unwrap_or(0))
    }

    /// Reads `AM` or `PM`, in either case, with or without a space before it. `am` is also a
    /// word, but as one it would only be misread after 12 o'clock.
    fn is_afternoon(&mut self) -> Option<bool> {
        self.spaces();
        // Recent versions of Java write a narrow space that doesn't break.
        if let Some(rest) = self.rest.strip_prefix("\u{202f}".as_bytes()) {
            self.rest = rest;
        }
        let (half, rest) = self.rest.split_at_checked(2)?;
        let afternoon = match half {
            b"AM" | b"am" => false,
            b"PM" | b"pm" => true,
            _ => return None,
        };
        self.rest = rest;
        ends_word(rest).then_some(afternoon)
    }

    /// `Z`, `+02:00`, `+0200`, ` +0200`, `+02` or ` UTC`. Other zone names are not unique, so
    /// they count as not stated.
    fn offset(&mut self) -> Option<i16> {
        self.attempt(|c| {
            let spaced = c.spaces().is_some();
            for name in [&b"UTC"[..], b"GMT", b"Z"] {
                if let Some(rest) = c.rest.strip_prefix(name) {
                    c.rest = rest;
                    return ends_word(c.rest).then_some(0);
                }
            }
            let sign = if c.one_of(b"+-")? == b'-' { -1 } else { 1 };
            let h = c.digits(2)?;
            let m = c.attempt(|c| {
                c.one_of(b":");
                c.digits(2)
            });
            // In `14:02:11 -12 ...`, the number is not a time zone.
            if (spaced && m.is_none()) || h > 14 || m.is_some_and(|m| m > 59) || !ends_word(c.rest)
            {
                return None;
            }
            Some(sign * (h * 60 + m.unwrap_or(0)) as i16)
        })
    }
}

/// Days from 1970-01-01 to a date, or `None` if there is no such date.
fn days(year: i64, month: i64, day: i64) -> Option<i64> {
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let length = match month {
        2 => 28 + i64::from(leap),
        4 | 6 | 9 | 11 => 30,
        1..=12 => 31,
        _ => return None,
    };
    if !(1..=length).contains(&day) {
        return None;
    }
    // http://howardhinnant.github.io/date_algorithms.html#days_from_civil
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    Some(era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468)
}

/// Year, month and day of a wall time. The inverse of [`days`].
pub(crate) fn civil(wall: i64) -> (i64, i64, i64) {
    let z = wall.div_euclid(DAY) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, doy - (153 * mp + 2) / 5 + 1)
}

/// The same day and time in another year. February 29 becomes 28 if that year has none.
pub(crate) fn with_year(wall: i64, year: i64) -> i64 {
    let (_, month, day) = civil(wall);
    let date = days(year, month, day).or_else(|| days(year, month, day - 1));
    date.expect("the day before February 29 exists every year") * DAY + wall.rem_euclid(DAY)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-12-04 14:02:11
    const WALL: i64 = 1_796_392_931_000;

    fn found(line: &str) -> (i64, Option<i16>, Detail) {
        let (s, _) = find(line).unwrap_or_else(|| panic!("no timestamp in {line}"));
        (s.wall, s.offset, s.detail)
    }

    #[test]
    fn full_timestamps() {
        for (line, ms, offset) in [
            ("2026-12-04T14:02:11.123Z INFO up", 123, Some(0)),
            ("2026-12-04T14:02:11.123456789+02:00 up", 123, Some(120)),
            ("2026-12-04 14:02:11,978 INFO [main] up", 978, None),
            ("2026-12-04 14:02:11,078 - INFO up", 78, None),
            ("2026/12/04 14:02:11 [error] 7#7: up", 0, None),
            ("[2026-12-04 14:02:11 +0530] [7] [INFO] up", 0, Some(330)),
            ("2026-12-04 14:02:11.5 UTC [7] LOG: up", 500, Some(0)),
            ("2026-12-04 14:02:11.5+02 up", 500, Some(120)),
            ("2026-12-04 14:02:11 CET up", 0, None),
            ("2026-12-04 14:02:11 -12 degrees", 0, None),
            ("2026-12-04 14:02:11, Info CBS", 0, None),
            ("20261204-14:02:11:606|Step", 606, None),
            ("20261204-14:2:11:606|Step", 606, None),
            ("20261204T140211Z up", 0, Some(0)),
            ("26/12/04 14:02:11 INFO spark.Context: up", 0, None),
            (
                "10.0.0.1 - bob [04/Dec/2026:14:02:11 -0700] \"GET / HTTP/1.1\" 200 5",
                0,
                Some(-420),
            ),
            ("04-Dec-2026 14:02:11.123 INFO [main] up", 123, None),
            ("[Fri Dec 04 14:02:11 2026] [error] up", 0, None),
            ("[Fri Dec 04 14:02:11.123456 2026] [error] up", 123, None),
            ("Fri Dec  4 14:02:11 UTC 2026 up", 0, Some(0)),
            ("Dec 4 2026 14:02:11 router: up", 0, None),
            ("Dec 04, 2026 2:02:11 PM com.acme.Orders load", 0, None),
            ("Dec 4, 2026, 2:02:11 PM com.acme.Orders load", 0, None),
            (
                "Dec 4, 2026, 2:02:11\u{202f}PM com.acme.Orders load",
                0,
                None,
            ),
            ("1796392931.123 up", 123, Some(0)),
            ("- 1796392931 2005.06.03 R02 up", 0, Some(0)),
            ("INFO 2026-12-04 14:02:11 up", 0, None),
            ("<34>1 2026-12-04T14:02:11Z host app - up", 0, Some(0)),
            ("web_1  | 2026-12-04T14:02:11Z up", 0, Some(0)),
            (
                "time=\"2026-12-04T14:02:11Z\" level=info msg=up",
                0,
                Some(0),
            ),
            ("\u{1b}[2m2026-12-04T14:02:11Z\u{1b}[0m INFO up", 0, Some(0)),
            // The file name in front has a date of its own.
            (
                "nova.log.2017-05-16_13:53:08 2026-12-04 14:02:11.008 25746 INFO up",
                8,
                None,
            ),
            // JSON
            (r#"{"time":"2026-12-04T14:02:11Z","msg":"up"}"#, 0, Some(0)),
            (r#"{"ts":1796392931.5,"msg":"up"}"#, 500, Some(0)),
            (r#"{"time":1796392931005,"msg":"up"}"#, 5, Some(0)),
            (r#"{"timeUnixNano":"1796392931005000000"}"#, 5, Some(0)),
            (r#"{"asctime":"2026-12-04 14:02:11,007"}"#, 7, None),
        ] {
            assert_eq!(found(line), (WALL + ms, offset, Detail::Full), "{line}");
        }
    }

    #[test]
    fn am_and_pm() {
        let hour = |line: &str| found(line).0.rem_euclid(DAY) / HOUR;
        for (line, expected) in [
            ("2026-12-04 2:02:11 PM INFO up", 14),
            ("2026-12-04 02:02:11.123 PM up", 14),
            ("2026-12-04 2:02:11 AM up", 2),
            ("2026-12-04 12:02:11 AM up", 0),
            ("2026-12-04 12:02:11 PM up", 12),
            ("2026-12-04 2:02:11pm up", 14),
            ("[2:02:11 PM] up", 14),
            // Words, and a clock that has 24 hours.
            ("2026-12-04 02:02:11 PMC up", 2),
            ("2026-12-04 14:02:11 PM up", 14),
        ] {
            assert_eq!(hour(line), expected, "{line}");
        }
        for typed in [
            "2026-12-04 2:02 PM",
            "2026-12-04 2:02 pm",
            "2026-12-04 2:02pm",
        ] {
            let stamp = parse_typed(typed).unwrap();
            assert_eq!(stamp.wall, WALL - 11 * SECOND, "{typed}");
        }
    }

    #[test]
    fn lowercase_am_and_pm_after_a_space_are_read() {
        let hour = |line: &str| found(line).0.rem_euclid(DAY) / HOUR;
        for (line, expected) in [
            ("2026-12-04 2:02:11 pm INFO up", 14),
            ("2026-12-04 12:02:11 am INFO up", 0),
            ("[2:02:11 pm] up", 14),
            // Not at the end of a word.
            ("2026-12-04 02:02:11 pm2 up", 2),
        ] {
            assert_eq!(hour(line), expected, "{line}");
        }
    }

    #[test]
    fn a_short_date_that_ends_with_its_year_is_not_from_2004() {
        let line = "04/12/26 14:02:11 INFO up";
        assert_eq!(found(line), (WALL, None, Detail::Full));
        assert_eq!(parse_typed("04/12/26 14:02:11").unwrap().wall, WALL);
        // Either number can be the year, so it is the first one, as in Spark.
        let date = |line: &str| civil(found(line).0);
        assert_eq!(date("15/12/26 14:02:11 INFO up"), (2015, 12, 26));
        // The log says which one it is.
        let read = |day_first| find_as(line, Some(day_first)).unwrap().0;
        assert_eq!(civil(read(false).wall), (2004, 12, 26));
        assert_eq!(read(true).wall, WALL);
    }

    #[test]
    fn json_after_a_prefix() {
        for (line, ms, offset) in [
            (
                r#"web_1  | {"time":"2026-12-04T14:02:11Z","msg":"up"}"#,
                0,
                Some(0),
            ),
            // The zone is only stated in front.
            (
                r#"web_1  | 2026-12-04T14:02:11.005Z {"time":"2026-12-04 16:02:11","msg":"up"}"#,
                5,
                Some(0),
            ),
            (
                r#"2026-12-04T14:02:11.005Z stdout F {"msg":"up"}"#,
                5,
                Some(0),
            ),
            // syslog leaves out the year.
            (
                r#"Dec  4 14:02:10 host app[71]: {"time":"2026-12-04T14:02:11Z","msg":"up"}"#,
                0,
                Some(0),
            ),
        ] {
            assert_eq!(found(line), (WALL + ms, offset, Detail::Full), "{line}");
        }
        let line = r#"Dec  4 14:02:11 host app[71]: {"msg":"up"}"#;
        assert_eq!(found(line).2, Detail::MonthDay);
    }

    #[test]
    fn partial_timestamps() {
        let wall = with_year(WALL, 2000);
        for line in [
            "Dec  4 14:02:11 web sshd[7]: up",
            "Dec 04 14:02:11 web sshd[7]: up",
            "12-04 14:02:11.000  1702  2395 D Tag: up",
            "I1204 14:02:11.000000       1 main.go:12] up",
        ] {
            assert_eq!(found(line), (wall, None, Detail::MonthDay), "{line}");
        }
        for line in [
            "14:02:11,123 INFO up",
            "web_1  | 14:02:11,123 INFO up",
            "[14:02:11.123] up",
            "INFO 14:02:11.123 up",
        ] {
            let expected = (WALL % DAY + 123, None, Detail::Time);
            assert_eq!(found(line), expected, "{line}");
        }
    }

    #[test]
    fn other_numbers_are_not_timestamps() {
        for line in [
            "",
            "INFO started",
            "    at com.example.Main.run(Main.java:88)",
            "12/04/2026 14:02:11 day or month first?",
            "2026-13-04 14:02:11 no such month",
            "2026-02-29 14:02:11x no such day",
            "10:99:11 no such minute",
            "2026-12-04 a date alone",
            "order 1234567 shipped",
            "12345678901 too long",
            "see the notes that were written on 2026-12-04 14:02:11",
            "it took about 00:12:33 to finish",
            r#"{"level":"info","msg":"2026-12-04 14:02:11"}"#,
            r#"{"time":12,"msg":"took 12 ms"}"#,
            "é",
        ] {
            assert_eq!(find(line), None, "{line}");
        }
    }

    #[test]
    fn typed_times_may_be_shorter() {
        for (s, wall, detail) in [
            ("2026-12-04T14:02:11", WALL, Detail::Full),
            ("2026-12-04 14:02", WALL - 11_000, Detail::Full),
            (" 2026-12-04 ", WALL - WALL % DAY, Detail::Full),
            ("1796392931", WALL, Detail::Full),
            (
                "Dec 4 14:02",
                with_year(WALL, 2000) - 11_000,
                Detail::MonthDay,
            ),
            ("14:02", WALL % DAY - 11_000, Detail::Time),
            ("9:05", 9 * HOUR + 5 * MINUTE, Detail::Time),
        ] {
            let stamp = parse_typed(s).unwrap_or_else(|| panic!("{s}"));
            assert_eq!((stamp.wall, stamp.detail), (wall, detail), "{s}");
        }
        assert_eq!(parse_typed("14:02+02:00").unwrap().offset, Some(120));
        for s in [
            "",
            "yesterday",
            "14",
            "14:02 or so",
            "2026-12-04 noon",
            "04/12/2026",
        ] {
            assert_eq!(parse_typed(s), None, "{s}");
        }
    }

    #[test]
    fn civil_is_the_inverse_of_days() {
        for day in (-1_000..60_000).step_by(17) {
            let (y, m, d) = civil(day * DAY);
            assert_eq!(days(y, m, d), Some(day));
        }
        assert_eq!(civil(WALL), (2026, 12, 4));
        assert_eq!(
            civil(with_year(days(2000, 2, 29).unwrap() * DAY, 2001)),
            (2001, 2, 28)
        );
    }
}
