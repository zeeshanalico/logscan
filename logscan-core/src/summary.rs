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

use crate::drain::Cluster;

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
}

#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    pub total_lines: u64,
    pub total_patterns: usize,
    pub frequent: Vec<Pattern>,
    pub rare: Vec<Pattern>,
    pub omitted_patterns: usize,
    pub estimated_tokens: usize,
}

pub fn summarize(clusters: &[Cluster], opts: &SummaryOptions) -> Summary {
    let total: u64 = clusters.iter().map(|c| c.count).sum();
    let patterns: Vec<Pattern> = clusters.iter().map(|c| to_pattern(c, total)).collect();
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

    let header_cost = 40;
    let budget = opts.max_tokens.saturating_sub(header_cost);
    let mut used = vec![false; n];
    let mut spent = 0;
    let mut frequent_idx = Vec::new();
    let mut rare_idx = Vec::new();

    fill(
        &common_order,
        &patterns,
        &mut used,
        &mut frequent_idx,
        &mut spent,
        budget / 2,
        false,
    );
    fill(
        &rare_order,
        &patterns,
        &mut used,
        &mut rare_idx,
        &mut spent,
        budget,
        true,
    );
    fill(
        &by_count,
        &patterns,
        &mut used,
        &mut frequent_idx,
        &mut spent,
        budget,
        false,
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
    }
}

fn cost(p: &Pattern, with_example: bool) -> usize {
    let mut chars = p.template.len() + 30; // id, count, percent, padding
    if with_example {
        chars += p.example.as_ref().map_or(0, |e| e.len() + 10);
    }
    chars.div_ceil(4)
}

/// Take patterns in `order` while they fit within `limit`. One that is too big is skipped,
/// so it cannot hide smaller ones after it.
fn fill(
    order: &[usize],
    patterns: &[Pattern],
    used: &mut [bool],
    out: &mut Vec<usize>,
    spent: &mut usize,
    limit: usize,
    with_example: bool,
) {
    for &i in order {
        if used[i] {
            continue;
        }
        let c = cost(&patterns[i], with_example);
        if *spent + c > limit {
            continue;
        }
        used[i] = true;
        *spent += c;
        out.push(i);
    }
}

fn truncate(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => format!("{}…", &s[..idx]),
        None => s.to_string(),
    }
}

/// Group digits with commas: 1234567 -> "1,234,567".
fn group_digits(n: u64) -> String {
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
    fn truncate_is_char_safe() {
        assert_eq!(truncate("héllo", 2), "hé…");
        assert_eq!(truncate("hi", 5), "hi");
    }
}
