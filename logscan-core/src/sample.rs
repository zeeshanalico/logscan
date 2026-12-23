//! A random sample of a log's lines, to learn what most of them look like.

use std::io::{self, Read, Seek};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::blocks::Blocks;

const MAX_LINES: usize = 10_000;

/// [`MAX_LINES`] lines, or all of them if the log is shorter.
///
/// Every line has a rank, which looks random but depends only on its number. The sample has the
/// lines with the lowest ranks, so it can be taken in one pass, without knowing the length of
/// the log.
pub(crate) struct Sample {
    /// Ordered by line number once the sample is finished.
    lines: Vec<Line>,
    /// Lines with a higher rank are not in the sample.
    max_rank: u64,
}

struct Line {
    number: usize,
    rank: u64,
    text: String,
}

impl Sample {
    fn new(max_rank: u64) -> Self {
        Sample {
            lines: Vec::new(),
            max_rank,
        }
    }

    pub fn of(text: &str) -> Self {
        let mut sample = Sample::new(u64::MAX);
        sample.add_text(text, 0);
        sample.finish();
        sample
    }

    pub fn read<R: Read + Seek + Send>(blocks: &mut Blocks<R>) -> io::Result<Self> {
        let mut sample = Sample::new(u64::MAX);
        // Lets the blocks leave out most lines that the sample would drop.
        let max_rank = AtomicU64::new(u64::MAX);
        blocks.each(
            |block| {
                let mut part = Sample::new(max_rank.load(Ordering::Relaxed));
                let first_line = block.first_line;
                part.add_text(&block.into_text(), first_line);
                part
            },
            |part| {
                sample.lines.extend(part.lines);
                sample.shrink();
                max_rank.store(sample.max_rank, Ordering::Relaxed);
            },
        )?;
        sample.finish();
        Ok(sample)
    }

    pub fn lines(&self) -> impl Iterator<Item = &str> {
        self.lines.iter().map(|line| line.text.as_str())
    }

    pub fn len(&self) -> usize {
        self.lines.len()
    }

    fn add_text(&mut self, text: &str, first_line: usize) {
        for (i, line) in text.lines().enumerate() {
            let number = first_line + i;
            let rank = rank(number);
            if rank > self.max_rank {
                continue;
            }
            self.lines.push(Line {
                number,
                rank,
                text: line.to_string(),
            });
            // Not after every line, because it looks at the whole sample.
            if self.lines.len() == 2 * MAX_LINES {
                self.shrink();
            }
        }
    }

    fn shrink(&mut self) {
        if self.lines.len() > MAX_LINES {
            let last = MAX_LINES - 1;
            self.lines.select_nth_unstable_by_key(last, |l| l.rank);
            self.lines.truncate(MAX_LINES);
            self.max_rank = self.lines[last].rank;
        }
    }

    fn finish(&mut self) {
        self.shrink();
        self.lines.sort_unstable_by_key(|l| l.number);
    }
}

/// A hash of the line number. A pattern in the numbers themselves could match a sequence of
/// lines that repeats.
fn rank(line: usize) -> u64 {
    // SplitMix64. No two numbers have the same hash.
    let mut h = (line as u64).wrapping_add(0x9e37_79b9_7f4a_7c15);
    h = (h ^ (h >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h = (h ^ (h >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn numbers(n: usize) -> String {
        (0..n).map(|i| format!("{i}\n")).collect()
    }

    #[test]
    fn a_short_log_is_its_own_sample() {
        let text = numbers(MAX_LINES);
        assert!(Sample::of(&text).lines().eq(text.lines()));
    }

    #[test]
    fn a_long_log_is_sampled_evenly() {
        let sample = Sample::of(&numbers(200_000));
        assert_eq!(sample.len(), MAX_LINES);
        let line = |s: &str| s.parse::<usize>().unwrap();
        for (what, n) in [
            (
                "in the first half",
                sample.lines().filter(|s| line(s) < 100_000).count(),
            ),
            (
                "even",
                sample.lines().filter(|s| line(s).is_multiple_of(2)).count(),
            ),
        ] {
            let share = n as f64 / sample.len() as f64;
            assert!((0.45..0.55).contains(&share), "{what}: {share}");
        }
    }

    #[test]
    fn blocks_do_not_change_the_sample() {
        let text = numbers(60_000);
        let whole = Sample::of(&text);
        for max_lines in [700, 25_000] {
            let mut blocks = Blocks::new(Cursor::new(&text), max_lines);
            let sample = Sample::read(&mut blocks).unwrap();
            assert!(sample.lines().eq(whole.lines()), "{max_lines}");
        }
    }
}
