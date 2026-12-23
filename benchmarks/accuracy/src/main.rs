//! Prints, as JSON, which pattern each line of a log went to and which patterns the summary shows.
//!
//!     logscan-probe <log> <max_tokens>...
//!
//! It uses the published `logscan-core` with the same defaults and calls as `logscan summarize`.

use std::collections::HashMap;

use logscan_core::{parse_parallel, render_text, summarize, Cluster, Config, SummaryOptions};
use serde_json::json;

fn main() {
    let mut args = std::env::args().skip(1);
    let path = args
        .next()
        .expect("usage: logscan-probe <log> <max_tokens>...");
    let budgets: Vec<usize> = args
        .map(|a| a.parse().expect("max_tokens must be a number"))
        .collect();
    let bytes = std::fs::read(&path).expect("can't read the log");
    let text = String::from_utf8_lossy(&bytes);

    let clusters = parse_parallel(&text, &Config::default());
    let line_patterns = line_patterns(&text, &clusters);
    let index: HashMap<_, usize> = clusters
        .iter()
        .enumerate()
        .map(|(i, c)| ((c.id(), c.first_line), i))
        .collect();

    let summaries: Vec<_> = budgets
        .iter()
        .map(|&max_tokens| {
            let summary = summarize(
                &clusters,
                &SummaryOptions {
                    max_tokens,
                    ..Default::default()
                },
            );
            let indexes = |patterns: &[logscan_core::Pattern]| -> Vec<usize> {
                patterns
                    .iter()
                    .map(|p| index[&(p.id.clone(), p.first_line)])
                    .collect()
            };
            json!({
                "max_tokens": max_tokens,
                "frequent": indexes(&summary.frequent),
                "rare": indexes(&summary.rare),
                "text": render_text(&summary),
            })
        })
        .collect();

    let patterns: Vec<_> = clusters
        .iter()
        .map(|c| {
            json!({
                "template": c.template_string(),
                "lines": c.lines,
                "first_line": c.first_line,
            })
        })
        .collect();
    println!(
        "{}",
        json!({"patterns": patterns, "line_patterns": line_patterns, "summaries": summaries})
    );
}

/// The index in `clusters` of the pattern that each line joined, or `None` for a blank line.
///
/// logscan keeps example lines but not their numbers. So this groups the log a second time with
/// each line's number written after it in spaces and tabs, which logscan ignores, and reads the
/// numbers back from the examples.
fn line_patterns(text: &str, clusters: &[Cluster]) -> Vec<Option<usize>> {
    let mut tagged = String::new();
    let mut lines = 0;
    for (i, line) in text.lines().enumerate() {
        tagged.push_str(line.trim_end());
        tagged.push('\r'); // marks where the number starts
        tagged.extend((0..usize::BITS).map(|bit| if i >> bit & 1 == 1 { '\t' } else { ' ' }));
        tagged.push('\n');
        lines += 1;
    }
    let config = Config {
        max_examples: usize::MAX,
        ..Config::default()
    };
    let tagged_clusters = parse_parallel(&tagged, &config);
    assert_eq!(tagged_clusters.len(), clusters.len());

    let mut out = vec![None; lines];
    for (index, (tagged, original)) in tagged_clusters.iter().zip(clusters).enumerate() {
        assert_eq!(tagged.template, original.template);
        assert_eq!(tagged.count, original.count);
        assert_eq!(tagged.count, tagged.examples.len() as u64);
        // An example is a line, or all lines of a stack trace.
        for example in tagged.examples.iter().flat_map(|e| e.split('\n')) {
            let (_, number) = example.rsplit_once('\r').expect("a tagged line");
            let line = number
                .bytes()
                .enumerate()
                .fold(0, |n, (bit, b)| n | usize::from(b == b'\t') << bit);
            out[line] = Some(index);
        }
    }
    out
}
