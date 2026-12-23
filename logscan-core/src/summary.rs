//! Token-budgeted summaries.
//!
//! An AI agent can only read so much. Given all clusters, [`summarize`] picks what to
//! show within `max_tokens`:
//!
//! 1. Up to half the budget goes to the **most frequent** patterns (what the system
//!    normally does).
//! 2. The rest goes to **rare** patterns, error-looking ones first, each with one raw
//!    example line. Rare lines are where incidents hide.
//! 3. Any budget left over goes back to frequent patterns.
//!
//! Token cost is estimated as characters / 4, a common rule of thumb for English text.

use serde::Serialize;

use crate::drain::{parse_timed, Cluster, Config, Times};
use crate::stamp::SECOND;
use crate::timeline::{Slots, TimeError, Timeline};

const ERROR_WORDS: &[&str] = &[
    "error",
    "fatal",
    "panic",
    "exception",
    "fail",
    "timeout",
    "refused",
    "denied",
    "critical",
    "abort",
];

/// Does the text contain one of `ERROR_WORDS`, in any case?
pub(crate) fn looks_like_error(s: &str) -> bool {
    let bytes = s.as_bytes();
    (0..bytes.len()).any(|i| {
        ERROR_WORDS.iter().any(|w| {
            bytes[i..]
                .get(..w.len())
                .is_some_and(|b| b.eq_ignore_ascii_case(w.as_bytes()))
        })
    })
}

#[derive(Debug, Clone)]
pub struct SummaryOptions {
    pub max_tokens: usize,
    /// Patterns below this share of all lines (in percent) count as rare.
    pub rare_percent: f64,
}

impl Default for SummaryOptions {
    fn default() -> Self {
        SummaryOptions {
            max_tokens: 2_000,
            rare_percent: 0.1,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Pattern {
    pub id: String,
    pub template: String,
    pub count: u64,
    pub percent: f64,
    pub first_line: usize,
    /// Template contains an error-like word (error, panic, timeout, ...).
    pub flagged: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub example: Option<String>,
    /// Set by [`summarize_with_times`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub times: Option<PatternTimes>,
}

/// When the lines of one pattern were written.
#[derive(Debug, Clone, Serialize)]
pub struct PatternTimes {
    pub first: String,
    pub last: String,
    /// Lines in each of the equal parts of the log that [`LogTimes`] describes.
    pub counts: Vec<u64>,
}

/// The time span of a log. Times are written as the log's own clock showed them.
#[derive(Debug, Clone, Serialize)]
pub struct LogTimes {
    pub first: String,
    pub last: String,
    /// When the first of [`PatternTimes::counts`] starts, and how long each one is.
    pub counts_from: String,
    pub counts_seconds: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    pub total_lines: u64,
    pub total_patterns: usize,
    pub frequent: Vec<Pattern>,
    pub rare: Vec<Pattern>,
    pub omitted_patterns: usize,
    pub estimated_tokens: usize,
    /// Set by [`summarize_with_times`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub times: Option<LogTimes>,
}

pub fn summarize(clusters: &[Cluster], opts: &SummaryOptions) -> Summary {
    let total: u64 = clusters.iter().map(|c| c.count).sum();
    let patterns = clusters.iter().map(|c| to_pattern(c, total)).collect();
    pick(patterns, None, opts)
}

/// Parse a log and summarize it, with the times at which each pattern was written.
/// Fails if the log has no timestamps that can be read.
pub fn summarize_with_times(
    text: &str,
    config: &Config,
    opts: &SummaryOptions,
) -> Result<Summary, TimeError> {
    let lines: Vec<&str> = text.lines().collect();
    let timeline = Timeline::read(&lines)?;
    let buckets = timeline.buckets();
    let times = Times {
        timeline: &timeline,
        slots: &Slots::buckets(&buckets),
    };
    let clusters = parse_timed(&lines, config, times);

    let total: u64 = clusters.iter().map(|c| c.count).sum();
    let patterns = clusters
        .iter()
        .map(|c| Pattern {
            times: c.tally.as_ref().map(|t| PatternTimes {
                first: timeline.format(t.first),
                last: timeline.format(t.last),
                counts: t.counts.clone(),
            }),
            ..to_pattern(c, total)
        })
        .collect();
    let log_times = LogTimes {
        first: timeline.format(timeline.first),
        last: timeline.format(timeline.last),
        counts_from: timeline.format(buckets.start),
        counts_seconds: buckets.width / SECOND,
    };
    Ok(pick(patterns, Some(log_times), opts))
}

/// Choose the patterns that fit the budget. `patterns` must be sorted like
/// [`crate::Drain::into_clusters`] does.
fn pick(patterns: Vec<Pattern>, times: Option<LogTimes>, opts: &SummaryOptions) -> Summary {
    let total = patterns.iter().map(|p| p.count).sum();
    let n = patterns.len();

    let mut by_count: Vec<usize> = (0..n).collect();
    by_count.sort_by(|&a, &b| patterns[b].count.cmp(&patterns[a].count));

    let mut rare_order: Vec<usize> = (0..n)
        .filter(|&i| patterns[i].percent < opts.rare_percent)
        .collect();
    rare_order.sort_by_key(|&i| {
        (
            !patterns[i].flagged,
            patterns[i].count,
            patterns[i].first_line,
        )
    });

    // The first pass must skip rare patterns, or they would be listed as frequent and
    // lose their example line.
    let common_order: Vec<usize> = by_count
        .iter()
        .copied()
        .filter(|&i| patterns[i].percent >= opts.rare_percent)
        .collect();

    let header_cost = if times.is_some() { 75 } else { 40 };
    let budget = opts.max_tokens.saturating_sub(header_cost);
    let mut used = vec![false; n];
    let mut spent = 0;
    let mut frequent_idx = Vec::new();
    let mut rare_idx = Vec::new();

    fill(
        &common_order,
        |i| cost(&patterns[i], false),
        &mut used,
        &mut frequent_idx,
        &mut spent,
        budget / 2,
    );
    fill(
        &rare_order,
        |i| cost(&patterns[i], true),
        &mut used,
        &mut rare_idx,
        &mut spent,
        budget,
    );
    fill(
        &by_count,
        |i| cost(&patterns[i], false),
        &mut used,
        &mut frequent_idx,
        &mut spent,
        budget,
    );

    let frequent: Vec<Pattern> = frequent_idx
        .iter()
        .map(|&i| Pattern {
            example: None,
            ..patterns[i].clone()
        })
        .collect();
    let rare: Vec<Pattern> = rare_idx.iter().map(|&i| patterns[i].clone()).collect();
    let shown = frequent.len() + rare.len();

    Summary {
        total_lines: total,
        total_patterns: n,
        frequent,
        rare,
        omitted_patterns: n - shown,
        estimated_tokens: spent + header_cost,
        times,
    }
}

fn to_pattern(c: &Cluster, total: u64) -> Pattern {
    let template = c.template_string();
    Pattern {
        id: c.id(),
        flagged: looks_like_error(&template),
        percent: if total == 0 {
            0.0
        } else {
            c.count as f64 * 100.0 / total as f64
        },
        count: c.count,
        first_line: c.first_line,
        example: c.examples.first().map(|e| truncate(e, 200)),
        template,
        times: None,
    }
}

fn cost(p: &Pattern, with_example: bool) -> usize {
    let mut chars = p.template.len() + 30; // id, count, percent, padding
    if with_example {
        chars += p.example.as_ref().map_or(0, |e| e.len() + 10);
    }
    if let Some(t) = &p.times {
        chars += t.first.len() + t.last.len() + 10;
        // Digits are the worst case for the rule of thumb: a space and up to 3 digits per token.
        chars += t
            .counts
            .iter()
            .map(|n| 1 + n.to_string().len().max(3))
            .sum::<usize>();
    }
    chars.div_ceil(4)
}

/// Take indices in `order` while their costs fit within `limit`. One that is too big is skipped,
/// so it cannot hide smaller ones after it.
pub(crate) fn fill(
    order: &[usize],
    cost: impl Fn(usize) -> usize,
    used: &mut [bool],
    out: &mut Vec<usize>,
    spent: &mut usize,
    limit: usize,
) {
    for &i in order {
        if used[i] {
            continue;
        }
        let c = cost(i);
        if *spent + c > limit {
            continue;
        }
        used[i] = true;
        *spent += c;
        out.push(i);
    }
}

pub(crate) fn truncate(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => format!("{}…", &s[..idx]),
        None => s.to_string(),
    }
}

/// Group digits with commas: 1234567 -> "1,234,567".
pub(crate) fn group_digits(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Plain-text rendering for terminals and for pasting into an AI prompt.
pub fn render_text(s: &Summary) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let shown = s.frequent.len() + s.rare.len();
    let _ = writeln!(
        out,
        "{} lines -> {} patterns (showing {}, ~{} tokens)",
        group_digits(s.total_lines),
        s.total_patterns,
        shown,
        s.estimated_tokens
    );
    if let Some(t) = &s.times {
        let _ = writeln!(
            out,
            "Written from {} to {}. After each |: lines per {}, from {}",
            t.first,
            t.last,
            duration(t.counts_seconds),
            short_time(&t.counts_from, t),
        );
    }
    let write_times = |out: &mut String, p: &Pattern| {
        let (Some(log), Some(t)) = (&s.times, &p.times) else {
            return;
        };
        let (first, last) = (short_time(&t.first, log), short_time(&t.last, log));
        let _ = if first == last {
            writeln!(out, "      at {first}")
        } else {
            let counts: Vec<String> = t.counts.iter().map(u64::to_string).collect();
            writeln!(out, "      {first} to {last} | {}", counts.join(" "))
        };
    };

    if !s.frequent.is_empty() {
        let _ = writeln!(out, "\nMost frequent:");
        for p in &s.frequent {
            let _ = writeln!(
                out,
                "  [{}] {:>11}x {:>5.1}%  {}{}",
                p.id,
                group_digits(p.count),
                p.percent,
                if p.flagged { "!! " } else { "" },
                p.template
            );
            write_times(&mut out, p);
        }
    }

    if !s.rare.is_empty() {
        let _ = writeln!(out, "\nRare (possible anomalies):");
        for p in &s.rare {
            let _ = writeln!(
                out,
                "  [{}] {:>11}x  first at line {}  {}{}",
                p.id,
                group_digits(p.count),
                group_digits(p.first_line as u64),
                if p.flagged { "!! " } else { "" },
                p.template
            );
            write_times(&mut out, p);
            if let Some(ex) = &p.example {
                let _ = writeln!(out, "      e.g. {ex}");
            }
        }
    }

    if s.omitted_patterns > 0 {
        let _ = writeln!(
            out,
            "\n({} more patterns omitted to fit the token budget; raise --max-tokens to see them)",
            s.omitted_patterns
        );
    }
    out
}

/// Leave out what the first line of the output already says: the time zone, and the date if the
/// whole log has the same one.
fn short_time(time: &str, log: &LogTimes) -> String {
    let date = |t: &str| t.rsplit_once(' ').map(|(date, _)| date.to_string());
    let clock = time.rsplit(' ').next().unwrap_or_default();
    let clock = clock.get(..8).unwrap_or(clock);
    match date(time) {
        Some(d) if date(&log.first) != date(&log.last) => format!("{d} {clock}"),
        _ => clock.to_string(),
    }
}

/// `90` seconds -> `1m 30s`. Only the two largest units are shown.
pub(crate) fn duration(seconds: i64) -> String {
    let parts = [
        (seconds / 86_400, "d"),
        (seconds / 3_600 % 24, "h"),
        (seconds / 60 % 60, "m"),
        (seconds % 60, "s"),
    ];
    let first = parts.iter().position(|(n, _)| *n > 0).unwrap_or(3);
    let shown: Vec<String> = parts[first..]
        .iter()
        .take(2)
        .filter(|(n, _)| *n > 0)
        .map(|(n, unit)| format!("{n}{unit}"))
        .collect();
    if shown.is_empty() {
        return "0s".into();
    }
    shown.join(" ")
}

/// Accept pattern ids the way `render_text` prints them: `[3FA2C91B]` -> `3fa2c91b`.
pub fn normalize_id(id: &str) -> String {
    id.trim_matches(|c: char| c == '[' || c == ']')
        .to_ascii_lowercase()
}

/// Plain-text rendering of one pattern and its raw example lines.
pub fn render_examples(c: &Cluster) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(out, "[{}] {}x  {}", c.id(), c.count, c.template_string());
    let _ = writeln!(out, "first seen at line {}\n", c.first_line);
    for ex in &c.examples {
        let _ = writeln!(out, "  {ex}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drain::{parse, Config};

    #[test]
    fn rare_errors_survive_a_tiny_budget() {
        let mut text = String::new();
        for i in 0..2_000 {
            text.push_str(&format!("t INFO GET /users/{i} 200 {}ms\n", i % 50));
            text.push_str(&format!("t INFO job {i} completed\n"));
            text.push_str(&format!("t DEBUG cache hit key={i}\n"));
        }
        text.push_str("t FATAL worker panic: index out of range at src/handler.rs:88\n");

        let clusters = parse(&text, &Config::default());
        let s = summarize(
            &clusters,
            &SummaryOptions {
                max_tokens: 150,
                ..Default::default()
            },
        );

        assert_eq!(s.total_lines, 6_001);
        assert_eq!(s.rare.len(), 1);
        assert!(s.rare[0].flagged);
        assert!(s.rare[0]
            .example
            .as_deref()
            .unwrap()
            .contains("handler.rs:88"));
        assert!(s.estimated_tokens <= 150);
    }

    /// 2,000 routine lines, one very long ERROR line, then one short FATAL line.
    fn log_with_long_error() -> String {
        let mut text = "t INFO heartbeat ok\n".repeat(2_000);
        text.push_str("t ERROR query failed:");
        for _ in 0..2_000 {
            text.push_str(" column");
        }
        text.push_str("\nt FATAL worker panic: index out of range\n");
        text
    }

    #[test]
    fn long_rare_line_does_not_hide_later_errors() {
        let clusters = parse(&log_with_long_error(), &Config::default());
        for max_tokens in [150, 2_000] {
            let s = summarize(
                &clusters,
                &SummaryOptions {
                    max_tokens,
                    ..Default::default()
                },
            );

            assert_eq!(s.frequent.len(), 1, "max_tokens={max_tokens}");
            assert_eq!(s.rare.len(), 1, "max_tokens={max_tokens}");
            assert!(s.rare[0].template.contains("FATAL"));
            assert!(s.rare[0].example.is_some());
            assert_eq!(s.omitted_patterns, 1);
            assert!(s.estimated_tokens <= max_tokens);
        }
    }

    #[test]
    fn ids_are_accepted_as_printed() {
        assert_eq!(normalize_id("[3FA2C91B]"), "3fa2c91b");
        assert_eq!(normalize_id("3fa2c91b"), "3fa2c91b");
    }

    #[test]
    fn examples_are_rendered_raw() {
        let clusters = parse("INFO job 1 done\nINFO job 2 done\n", &Config::default());
        let id = clusters[0].id();
        assert_eq!(
            render_examples(&clusters[0]),
            format!("[{id}] 2x  INFO job <NUM> done\nfirst seen at line 1\n\n  INFO job 1 done\n  INFO job 2 done\n")
        );
    }

    #[test]
    fn digits_are_grouped() {
        assert_eq!(group_digits(0), "0");
        assert_eq!(group_digits(999), "999");
        assert_eq!(group_digits(1_234_567), "1,234,567");
    }

    #[test]
    fn durations_have_at_most_two_units() {
        for (seconds, expected) in [
            (0, "0s"),
            (90, "1m 30s"),
            (600, "10m"),
            (3_605, "1h"),
            (90_061, "1d 1h"),
        ] {
            assert_eq!(duration(seconds), expected);
        }
    }

    /// 12 hours of routine lines, with a burst of timeouts and one panic.
    fn log_with_times() -> String {
        let mut text = String::new();
        for minute in 0..720 {
            let time = format!("2026-12-04 {:02}:{:02}", 8 + minute / 60, minute % 60);
            text.push_str(&format!("{time}:01,500 INFO job {minute} done\n"));
            if (300..310).contains(&minute) {
                text.push_str(&format!("{time}:07,047 ERROR query timeout after 5s\n"));
            }
            if minute == 305 {
                text.push_str(&format!("{time}:09,000 FATAL worker panic\n  at main.rs\n"));
            }
        }
        text
    }

    #[test]
    fn times_show_when_each_pattern_was_written() {
        let s = summarize_with_times(
            &log_with_times(),
            &Config::default(),
            &SummaryOptions::default(),
        )
        .unwrap();
        let log = s.times.as_ref().unwrap();
        assert_eq!(log.first, "2026-12-04 08:00:01");
        assert_eq!(log.last, "2026-12-04 19:59:01");
        assert_eq!(log.counts_from, "2026-12-04 08:00:00");
        assert_eq!(log.counts_seconds, 3_600);

        let text = render_text(&s);
        for expected in [
            "19:59:01. After each |: lines per 1h, from 08:00:00\n",
            "INFO job <NUM> done\n      08:00:01 to 19:59:01 | 60 60 60 60 60 60 60 60 60 60 60 60\n",
            "timeout after <NUM>\n      13:00:07 to 13:09:07 | 0 0 0 0 0 10 0 0 0 0 0 0\n",
            "FATAL worker panic\n      at 13:05:09\n",
            // A line without a time belongs to the one above.
            "at main.rs\n      at 13:05:09\n",
        ] {
            assert!(text.contains(expected), "{expected:?} not in\n{text}");
        }
    }

    #[test]
    fn times_change_neither_the_patterns_nor_the_plain_summary() {
        let text = log_with_times();
        let config = Config {
            chunk_lines: 100,
            ..Config::default()
        };
        let opts = SummaryOptions::default();
        let plain = summarize(&crate::parse(&text, &config), &opts);
        let timed = summarize_with_times(&text, &config, &opts).unwrap();
        assert!(!serde_json::to_string(&plain).unwrap().contains("times"));

        let describe = |s: &Summary| {
            let patterns = s.frequent.iter().chain(&s.rare);
            let mut all: Vec<_> = patterns
                .map(|p| (p.id.clone(), p.count, p.first_line))
                .collect();
            all.sort();
            all
        };
        assert_eq!(describe(&plain), describe(&timed));
        for p in timed.frequent.iter().chain(&timed.rare) {
            let counts = &p.times.as_ref().unwrap().counts;
            assert_eq!(counts.iter().sum::<u64>(), p.count);
        }
    }

    #[test]
    fn truncate_is_char_safe() {
        assert_eq!(truncate("héllo", 2), "hé…");
        assert_eq!(truncate("hi", 5), "hi");
    }
}
