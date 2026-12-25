//! Token masking.
//!
//! Before grouping, each whitespace-separated token that contains a digit is
//! rewritten so that values which change on every line collapse to the same
//! placeholder. Composite tokens are split on separators so only the variable
//! part is masked:
//!
//! | input                  | output                 |
//! |------------------------|------------------------|
//! | `12ms`                 | `<NUM>`                |
//! | `1,204`                | `<NUM>`                |
//! | `8080,8443`            | `<NUM>,<NUM>`          |
//! | `/api/users/8812`      | `/api/users/<NUM>`     |
//! | `ip=10.0.4.17:8443`    | `ip=<IP>:<NUM>`        |
//! | `550e8400-e29b-41d4-…` | `<HEX>`                |
//! | `replica-3`            | `<ID>`                 |
//! | `18:01:47,978`         | `<NUM>:<NUM>:<NUM>`    |
//! | `Sun Dec 04`           | `<DAY> <MONTH> <NUM>`  |
//!
//! Commas separate values unless the whole comma-joined run is a number with
//! thousands separators. A list that happens to look like one (`80,443`) is
//! indistinguishable from it and is masked as a single number.
//!
//! The comma after the seconds of a time is a decimal comma, as log4j and Python's `logging`
//! write it. Read as thousands, `47,978` would be one number but `07,978` two, and the same
//! message would end up in two patterns.
//!
//! A group in square brackets near the start of a line, such as `[Sun Dec 04 04:47:44 2005]` or
//! the thread `[IPC Server handler 19 on 62270]`, is one token, so that its number of words
//! doesn't move the message behind it.
//!
//! A line without any space that has two or more `,`, `;` or `|` is a row of fields, as in a CSV
//! file: `10:00:01,INFO,bob,login`. Each field is a token, with the delimiter after it. As one
//! token, every row with another name would be a pattern of its own.
//!
//! Colour codes for terminals, such as `ESC[32m`, are left out first, so that they can't stick
//! to a level or a number.
//!
//! Tokens without digits are returned borrowed (no allocation), which is the
//! common case and keeps this hot path cheap.

use std::borrow::Cow;
use std::cmp::Reverse;

pub const NUM: &str = "<NUM>";
pub const IP: &str = "<IP>";
pub const HEX: &str = "<HEX>";
pub const ID: &str = "<ID>";

pub const DAY: &str = "<DAY>";
pub const MONTH: &str = "<MONTH>";

/// What can be between the fields of a row without spaces, in order of preference,
const DELIMITERS: [char; 3] = [',', ';', '|'];
/// if there are at least this many. `8080,8443` is more likely a list.
const MIN_DELIMITERS: usize = 2;

/// A bracketed group must open within this many tokens from the start of the line ...
const GROUP_START: usize = 6;
/// ... and have at most this many words.
const GROUP_WORDS: usize = 8;

const ESCAPE: u8 = 0x1b;

/// Leave out the escape sequences that terminals read as colours and cursor movements, such as
/// `ESC[32m`. They would stick to the words next to them, and hide a level such as `INFO`.
pub(crate) fn strip_colours(line: &str) -> Cow<'_, str> {
    let Some(first) = memchr::memchr(ESCAPE, line.as_bytes()) else {
        return Cow::Borrowed(line); // the usual case
    };
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    let mut at = Some(first);
    while let Some(i) = at {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let len = escape_len(rest.as_bytes()).unwrap_or_else(|| {
            out.push(char::from(ESCAPE)); // something else, so keep it
            1
        });
        rest = &rest[len..];
        at = memchr::memchr(ESCAPE, rest.as_bytes());
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// The length of the control sequence that the bytes start with: `ESC [`, parameters such as
/// `1;31`, and a final byte such as `m`.
fn escape_len(bytes: &[u8]) -> Option<usize> {
    if bytes.get(1) != Some(&b'[') {
        return None;
    }
    let parameters = bytes[2..].iter().take_while(|b| (0x20..=0x3f).contains(*b));
    let end = 2 + parameters.count();
    (0x40..=0x7e).contains(bytes.get(end)?).then_some(end + 1)
}

/// Split a line on whitespace and mask every token. Colour codes are left out.
pub fn tokenize(line: &str) -> Vec<Cow<'_, str>> {
    match strip_colours(line) {
        Cow::Borrowed(line) => tokenize_plain(line),
        Cow::Owned(line) => {
            let own = |token: Cow<str>| Cow::Owned(token.into_owned());
            tokenize_plain(&line).into_iter().map(own).collect()
        }
    }
}

/// Like [`tokenize`], for a line without colour codes.
pub(crate) fn tokenize_plain(line: &str) -> Vec<Cow<'_, str>> {
    let mut out: Vec<Cow<'_, str>> = Vec::with_capacity(16);
    let mut words = Words::of(line).peekable();
    let mut previous = "";
    // Where an unfinished group starts in `out`, and how many brackets are open.
    let mut group: Option<(usize, i32)> = None;
    while let Some(word) = words.next() {
        let next = words.peek().copied().unwrap_or_default();
        out.push(mask_calendar(previous, word, next).unwrap_or_else(|| mask_token(word)));
        previous = word;

        if group.is_none() && out.len() <= GROUP_START && word.starts_with('[') {
            group = Some((out.len() - 1, 0));
        }
        if let Some((start, open)) = &mut group {
            *open += word.bytes().map(bracket).sum::<i32>();
            if *open <= 0 {
                if out.len() - *start > 1 {
                    let joined = out[*start..].join(" ");
                    out.truncate(*start);
                    out.push(Cow::Owned(joined));
                }
                group = None;
            } else if out.len() - *start >= GROUP_WORDS {
                group = None;
            }
        }
    }
    out
}

/// The words of a line. Those of a row without spaces, such as `10:00:01,INFO,bob,login`, are
/// its fields, each with the delimiter after it.
enum Words<'a> {
    Spaced(std::str::SplitWhitespace<'a>),
    Delimited(std::str::SplitInclusive<'a, char>),
}

impl<'a> Words<'a> {
    fn of(line: &'a str) -> Self {
        let row = line.trim();
        // Cheap check first: nearly every line has a space near its start.
        if row.bytes().any(|b| b == b' ' || b == b'\t') || row.contains(char::is_whitespace) {
            return Words::Spaced(line.split_whitespace());
        }
        let count = |delimiter: char| row.bytes().filter(|b| char::from(*b) == delimiter).count();
        // The first of the most frequent ones.
        let delimiter = DELIMITERS
            .iter()
            .copied()
            .max_by_key(|d| (count(*d), Reverse(*d)));
        match delimiter.filter(|d| count(*d) >= MIN_DELIMITERS) {
            Some(delimiter) => Words::Delimited(row.split_inclusive(delimiter)),
            None => Words::Spaced(line.split_whitespace()),
        }
    }
}

impl<'a> Iterator for Words<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        match self {
            Words::Spaced(words) => words.next(),
            Words::Delimited(fields) => fields.next(),
        }
    }
}

fn bracket(b: u8) -> i32 {
    i32::from(b == b'[') - i32::from(b == b']')
}

/// Mask the name of a day or month if the words around it show that it is part of a date:
/// `Dec 04`, `04 Dec`, `Sun Dec 04`, but not `May fail`.
fn mask_calendar(previous: &str, word: &str, next: &str) -> Option<Cow<'static, str>> {
    let name = word.trim_start_matches(['[', '(']);
    // Cheap check first: this runs for every word.
    if !(3..=10).contains(&name.len()) || !name.as_bytes()[0].is_ascii_uppercase() {
        return None;
    }
    let before = &word[..word.len() - name.len()];
    let name = name.trim_end_matches(',');
    let after = &word[before.len() + name.len()..];
    let next_is_number = next.starts_with(|c: char| c.is_ascii_digit());
    let placeholder = if is_month(name) {
        let previous_is_number = !previous.is_empty()
            && previous
                .trim_start_matches(['[', '('])
                .bytes()
                .all(|b| b.is_ascii_digit());
        (next_is_number || previous_is_number).then_some(MONTH)?
    } else if is_day(name) {
        (next_is_number || is_month(next)).then_some(DAY)?
    } else {
        return None;
    };
    Some(Cow::Owned(format!("{before}{placeholder}{after}")))
}

fn is_month(s: &str) -> bool {
    let rest = match s.as_bytes().get(..3) {
        Some(b"Jan") => "uary",
        Some(b"Feb") => "ruary",
        Some(b"Mar") => "ch",
        Some(b"Apr") => "il",
        Some(b"May") => "",
        Some(b"Jun") => "e",
        Some(b"Jul") => "y",
        Some(b"Aug") => "ust",
        Some(b"Sep") => "tember",
        Some(b"Oct") => "ober",
        Some(b"Nov") => "ember",
        Some(b"Dec") => "ember",
        _ => return false,
    };
    s.len() == 3 || s[3..] == *rest
}

fn is_day(s: &str) -> bool {
    let rest = match s.as_bytes().get(..3) {
        Some(b"Mon") => "day",
        Some(b"Tue") => "sday",
        Some(b"Wed") => "nesday",
        Some(b"Thu") => "rsday",
        Some(b"Fri") => "day",
        Some(b"Sat") => "urday",
        Some(b"Sun") => "day",
        _ => return false,
    };
    s.len() == 3 || s[3..] == *rest
}

/// Mask a single token. See the module docs for examples.
pub fn mask_token(tok: &str) -> Cow<'_, str> {
    if !has_digit(tok) {
        return Cow::Borrowed(tok);
    }
    let mut out = String::with_capacity(tok.len());
    let mut seg_start = 0;
    for (i, ch) in tok.char_indices() {
        if is_separator(ch) {
            mask_segment(&tok[..seg_start], &tok[seg_start..i], &mut out);
            out.push(ch);
            seg_start = i + ch.len_utf8();
        }
    }
    mask_segment(&tok[..seg_start], &tok[seg_start..], &mut out);
    Cow::Owned(out)
}

/// Mask a segment that may still contain commas, either as thousands
/// separators within one number, as a decimal comma after seconds or as separators between
/// values. `before` is the part of the token before the segment.
fn mask_segment(before: &str, seg: &str, out: &mut String) {
    if !seg.as_bytes().contains(&b',') {
        out.push_str(classify(before, seg)); // the usual case
        return;
    }
    // Trailing commas are punctuation: `processed 1,204, skipped 3`.
    let body = seg.trim_end_matches(',');
    let after_minutes = body.as_bytes().get(2) == Some(&b',') && ends_with_minutes(before);
    if after_minutes && is_decimal_comma(body) {
        if body[3..].bytes().all(|b| b.is_ascii_digit()) {
            out.push_str(NUM); // the usual case, without a copy
        } else {
            out.push_str(classify(before, &body.replace(',', ".")));
        }
    } else if !after_minutes && is_grouped_number(body) {
        out.push_str(NUM);
    } else {
        for (i, part) in body.split(',').enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(classify(before, part));
        }
    }
    out.push_str(&seg[body.len()..]);
}

/// Separators other than `,`, which [`mask_segment`] handles.
fn is_separator(c: char) -> bool {
    matches!(
        c,
        '=' | ':' | '/' | ';' | '(' | ')' | '[' | ']' | '{' | '}' | '"' | '\'' | '|'
    )
}

fn has_digit(s: &str) -> bool {
    s.bytes().any(|b| b.is_ascii_digit())
}

/// Return the placeholder for a segment, or the segment itself if it has no digits.
fn classify<'a>(before: &str, seg: &'a str) -> &'a str {
    if !has_digit(seg) {
        // `17/Jun/2026` in the access logs of web servers. The token has digits elsewhere.
        if before.ends_with('/') && is_month(seg) {
            MONTH
        } else {
            seg
        }
    } else if is_ipv4(seg) {
        IP
    } else if is_number(seg) {
        NUM
    } else if is_hex(seg) {
        HEX
    } else {
        ID
    }
}

fn is_ipv4(s: &str) -> bool {
    let mut parts = 0;
    for p in s.split('.') {
        parts += 1;
        if p.is_empty() || p.len() > 3 || !p.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
    }
    parts == 4
}

/// Does the text end with the hours and minutes of a time, such as `18:01:`?
fn ends_with_minutes(s: &str) -> bool {
    matches!(
        s.as_bytes(),
        [.., h, b':', m1, m2, b':'] if [h, m1, m2].iter().all(|b| b.is_ascii_digit())
    )
}

/// Two-digit seconds with a decimal comma, and perhaps a time zone: `47,978`, `07,978Z`, `47,978+0200`.
fn is_decimal_comma(s: &str) -> bool {
    s.split_once(',').is_some_and(|(seconds, fraction)| {
        seconds.len() == 2
            && seconds.bytes().all(|b| b.is_ascii_digit())
            && fraction.starts_with(|c: char| c.is_ascii_digit())
            && !fraction.contains(',')
    })
}

/// A number with thousands separators: `1,204`, `-1,204,000.5`, `1,204ms`.
fn is_grouped_number(s: &str) -> bool {
    let Some((head, tail)) = s.split_once(',') else {
        return false;
    };
    let head = head.strip_prefix(['-', '+']).unwrap_or(head);
    let mut groups = tail.split(',');
    let last = groups.next_back().unwrap_or_default();
    let all_digits = |g: &str| g.bytes().all(|b| b.is_ascii_digit());
    // The last group may carry a fraction and a unit after its three digits.
    let last_digits = last.bytes().take_while(u8::is_ascii_digit).count();

    (1..=3).contains(&head.len())
        && all_digits(head)
        && !head.starts_with('0')
        && groups.all(|g| g.len() == 3 && all_digits(g))
        && last_digits == 3
        && is_number(last)
}

/// A number with an optional short unit: `42`, `-3.5`, `12ms`, `45%`, `1.5GB`.
fn is_number(s: &str) -> bool {
    let s = s.strip_prefix(|c: char| c == '-' || c == '+').unwrap_or(s);
    let num_end = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(num_end);
    has_digit(num) && unit.len() <= 3 && unit.chars().all(|c| c.is_ascii_alphabetic() || c == '%')
}

/// Hex ids and UUIDs: at least 6 chars of hex digits (dashes allowed).
fn is_hex(s: &str) -> bool {
    let s = s.strip_prefix("0x").unwrap_or(s);
    s.len() >= 6 && s.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_words_are_borrowed_unchanged() {
        assert!(matches!(mask_token("hello"), Cow::Borrowed("hello")));
    }

    #[test]
    fn numbers_with_units() {
        for t in ["200", "12ms", "-3.5", "1,204", "45%", "1.5GB"] {
            assert_eq!(mask_token(t), NUM, "token {t}");
        }
    }

    #[test]
    fn thousands_separators_stay_in_one_number() {
        for t in ["-1,204", "12,345,678", "1,204.5", "1,204ms"] {
            assert_eq!(mask_token(t), NUM, "token {t}");
        }
        assert_eq!(mask_token("rows=1,204,"), "rows=<NUM>,");
        assert_eq!(mask_token("(1,204/5,000)"), "(<NUM>/<NUM>)");
    }

    #[test]
    fn comma_separated_values_stay_separate() {
        assert_eq!(mask_token("1,2,3"), "<NUM>,<NUM>,<NUM>");
        assert_eq!(mask_token("8080,8443"), "<NUM>,<NUM>");
        assert_eq!(mask_token("1,204,88"), "<NUM>,<NUM>,<NUM>");
        assert_eq!(mask_token("0,100"), "<NUM>,<NUM>");
        assert_eq!(mask_token("a=1,b=204"), "a=<NUM>,b=<NUM>");
        assert_eq!(mask_token("10.0.4.17,200"), "<IP>,<NUM>");
        assert_eq!(mask_token(",5,,x,"), ",<NUM>,,x,");
    }

    #[test]
    fn decimal_commas_in_times_mask_consistently() {
        for t in [
            "18:01:47,978",
            "18:01:07,978",
            "9:01:00,000",
            "18:01:47.978",
        ] {
            assert_eq!(mask_token(t), "<NUM>:<NUM>:<NUM>", "token {t}");
        }
        assert_eq!(mask_token("[18:01:07,978]"), "[<NUM>:<NUM>:<NUM>]");
        assert_eq!(mask_token("18:01:07,978,"), "<NUM>:<NUM>:<NUM>,");
        for (a, b) in [
            ("2026-12-04T18:01:47,978Z", "2026-12-04T18:01:07,012Z"),
            ("18:01:47,978+0200", "18:01:07,012+0200"),
            // Comma-separated columns after a time.
            ("18:01:47,978,204", "18:01:07,978,204"),
            ("18:01:47,978,INFO", "18:01:07,9,INFO"),
        ] {
            assert_eq!(mask_token(a), mask_token(b), "tokens {a} {b}");
        }
        assert_eq!(mask_token("18:01:47,INFO"), "<NUM>:<NUM>:<NUM>,INFO");
        // Not after a time.
        assert_eq!(mask_token("10.0.4.17:8080,8443"), "<IP>:<NUM>,<NUM>");
        assert_eq!(mask_token("total:1,204"), "total:<NUM>");
    }

    fn masked(line: &str) -> String {
        tokenize(line).join(" ")
    }

    #[test]
    fn days_and_months_are_masked_in_dates_only() {
        for (line, expected) in [
            ("Jun 14 combo", "<MONTH> <NUM> combo"),
            ("Jul  2 combo", "<MONTH> <NUM> combo"),
            ("at Sun Jul 17 2005", "at <DAY> <MONTH> <NUM> <NUM>"),
            ("Sun, 04 Dec 2005", "<DAY>, <NUM> <MONTH> <NUM>"),
            ("Sunday 4 December", "<DAY> <NUM> <MONTH>"),
            (
                "[17/Jun/2026:10:00:01 +0000] x",
                "[<NUM>/<MONTH>/<NUM>:<NUM>:<NUM>:<NUM> <NUM>] x",
            ),
            ("May fail on Sun hardware", "May fail on Sun hardware"),
            ("Marked 7 rows", "Marked <NUM> rows"),
        ] {
            assert_eq!(masked(line), expected);
        }
    }

    #[test]
    fn colour_codes_are_left_out() {
        for (line, expected) in [
            ("\x1b[32mINFO\x1b[0m job 7 done", "INFO job <NUM> done"),
            ("\x1b[1;31mERROR\x1b[0m: disk full", "ERROR: disk full"),
            ("\x1b[2K\x1b[38;5;208mWARN\x1b[m slow", "WARN slow"),
            // Not a colour code, and cut off.
            ("price [32m] \x1b", "price [<NUM>] \x1b"),
        ] {
            assert_eq!(masked(line), expected);
        }
        assert!(matches!(strip_colours("INFO up"), Cow::Borrowed(_)));
    }

    #[test]
    fn a_line_without_spaces_is_split_at_its_delimiters() {
        for (line, expected) in [
            (
                "2026-12-04T10:00:01,INFO,alice,login",
                "<ID>:<NUM>:<NUM>, INFO, alice, login",
            ),
            (
                "10:00:01;WARN;;disk 91%",
                "<NUM>:<NUM>:<NUM>;WARN;;disk <NUM>",
            ),
            (
                "  10:00:01;WARN;;disk;91%",
                "<NUM>:<NUM>:<NUM>; WARN; ; disk; <NUM>",
            ),
            ("a|b,c|d", "a| b,c| d"),
            // Too few fields to tell, or a list in a message.
            ("8080,8443", "<NUM>,<NUM>"),
            (
                "ports 80,443,8080 are open",
                "ports <NUM>,<NUM>,<NUM> are open",
            ),
        ] {
            assert_eq!(masked(line), expected);
        }
    }

    #[test]
    fn a_bracketed_group_near_the_start_is_one_token() {
        let count = |line| tokenize(line).len();
        assert_eq!(count("[Sun Dec 04 04:47:44 2005] [error] down"), 3);
        assert_eq!(count("10:00:00 INFO [main] up"), 4);
        assert_eq!(count("10:00:00 INFO [IPC handler 19 on 62270] up"), 4);
        assert_eq!(count("[a [b c] d] up"), 2);
        // Never closed, or too long to be a field.
        assert_eq!(count("[a b c"), 3);
        assert_eq!(count("[a b c d e f g h i] up"), 10);
        assert_eq!(count("1 2 3 4 5 6 [a b]"), 8);
    }

    #[test]
    fn paths_keep_their_static_parts() {
        assert_eq!(mask_token("/api/users/8812"), "/api/users/<NUM>");
        assert_eq!(mask_token("src/handler.rs:88"), "src/handler.rs:<NUM>");
    }

    #[test]
    fn key_value_pairs_and_ips() {
        assert_eq!(mask_token("ip=10.0.4.17"), "ip=<IP>");
        assert_eq!(
            mask_token("(upstream=10.0.4.17:8443)"),
            "(upstream=<IP>:<NUM>)"
        );
    }

    #[test]
    fn hex_and_uuids() {
        assert_eq!(mask_token("0x7ffee4a1"), HEX);
        assert_eq!(mask_token("550e8400-e29b-41d4-a716-446655440000"), HEX);
    }

    #[test]
    fn other_tokens_with_digits_are_ids() {
        assert_eq!(mask_token("replica-3"), ID);
    }

    #[test]
    fn timestamps_mask_consistently() {
        assert_eq!(
            mask_token("2026-12-04T14:02:11.123Z"),
            mask_token("2026-12-05T09:59:00.001Z")
        );
    }
}
