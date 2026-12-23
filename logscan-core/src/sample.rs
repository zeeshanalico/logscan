//! A random sample of a log's lines, to learn what most of them look like.

use std::io;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::blocks::Blocks;

const MAX_LINES: usize = 10_000;
/// For several files, their samples have about this many lines together,
const MAX_TOTAL_LINES: usize = 50_000;
/// but each has at least this many.
const MIN_LINES: usize = 200;

/// [`MAX_LINES`] lines, or all of them if the log is shorter. Fewer if there are many files.
///
/// Every line has a rank, which looks random but depends only on its number. The sample has the
/// lines with the lowest ranks, so it can be taken in one pass, without knowing the length of
/// the log.
pub(crate) struct Sample {
    /// Ordered by line number once the sample is finished.
    lines: Vec<Line>,
    max_lines: usize,
    /// Lines with a higher rank are not in the sample.
    max_rank: u64,
}

struct Line {
    number: usize,
    rank: u64,
    text: String,
}

impl Sample {
    fn new(max_lines: usize, max_rank: u64) -> Self {
        Sample {
            lines: Vec::new(),
            max_lines,
            max_rank,
        }
    }

    pub fn of(text: &str) -> Self {
        let mut sample = Sample::new(MAX_LINES, u64::MAX);
        sample.add_text(text, 0);
        sample.finish();
        sample
    }

    /// A sample of every file.
    pub fn read(blocks: &mut Blocks) -> io::Result<Vec<Self>> {
        let files = blocks.logs().files.len();
        let max_lines = (MAX_TOTAL_LINES / files.max(1)).clamp(MIN_LINES, MAX_LINES);
        let mut samples: Vec<Sample> = (0..files)
            .map(|_| Sample::new(max_lines, u64::MAX))
            .collect();
        // Lets the blocks leave out most lines that the samples would drop.
        let max_ranks: Vec<AtomicU64> = (0..files).map(|_| AtomicU64::new(u64::MAX)).collect();
        blocks.each(
            |block| {
                let (file, first_line) = (block.file, block.first_line);
                let mut part = Sample::new(max_lines, max_ranks[file].load(Ordering::Relaxed));
                part.add_text(&block.into_text(), first_line);
                (file, part)
            },
            |(file, part)| {
                let sample = &mut samples[file];
                sample.lines.extend(part.lines);
                sample.shrink();
                max_ranks[file].store(sample.max_rank, Ordering::Relaxed);
            },
        )?;
        samples.iter_mut().for_each(Sample::finish);
        Ok(samples)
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
            if self.lines.len() == 2 * self.max_lines {
                self.shrink();
            }
        }
    }

    fn shrink(&mut self) {
        if self.lines.len() > self.max_lines {
            let last = self.max_lines - 1;
            self.lines.select_nth_unstable_by_key(last, |l| l.rank);
            self.lines.truncate(self.max_lines);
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
            assert!(sample[0].lines().eq(whole.lines()), "{max_lines}");
        }
    }
}
