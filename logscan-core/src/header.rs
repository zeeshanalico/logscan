//! Detecting the header that a log's lines share.
//!
//! Many logs start every line with the same few words once numbers are masked, e.g.
//! `Dec <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]:`. Counted as matching words, they make
//! any two short messages look alike, and they fill the bucket key with words that tell
//! nothing apart. So Drain skips them and compares only what follows.
//!
//! The header is the longest run of leading tokens that more than half of the lines share,
//! as long as lines of several lengths follow it. The second condition stops the header from
//! growing into the message when most lines say the same thing.
//!
//! A line skips as much of the header as it has. In a log where most lines are `INFO`, an
//! `ERROR` line still skips the timestamp before the level.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use crate::drain::WILDCARD;
use crate::fnv::Fnv;
use crate::json::tokenize_json;
use crate::mask::tokenize;

/// Lines looked at to find the header.
const SAMPLE_LINES: usize = 10_000;
/// A header must be followed by lines of at least this many different lengths.
const MIN_LENGTHS: usize = 3;

type Tokens<'a> = Vec<Cow<'a, str>>;

/// The default is an empty header: nothing is skipped.
#[derive(Default)]
pub(crate) struct Header {
    tokens: Vec<String>,
    /// Bucket paths (see [`Header::path`]) followed by too many different words for the next
    /// one to be part of the key: it is more likely a value, such as a user name.
    variable: HashSet<u64>,
}

impl Header {
    /// Find the header of a log. `depth` is `Config::prefix_depth`.
    pub fn detect(lines: &[&str], depth: usize) -> Self {
        let sample = sample(lines);
        let mut header = Header {
            tokens: shared_tokens(&sample),
            variable: HashSet::new(),
        };
        if header.tokens.is_empty() {
            return header;
        }
        for d in 0..depth {
            let mut next_words: HashMap<u64, (usize, HashSet<&str>)> = HashMap::new();
            for line in &sample {
                let skip = header.skip(line);
                let Some(word) = line.get(skip + d).filter(|_| skip > 0) else {
                    continue;
                };
                let (count, words) = next_words.entry(header.path(line, skip, d)).or_default();
                *count += 1;
                words.insert(word);
            }
            header.variable.extend(
                next_words
                    .into_iter()
                    .filter(|(_, (count, words))| words.len() > (count / 8).clamp(10, 100))
                    .map(|(path, _)| path),
            );
        }
        header
    }

    /// How many leading tokens of this line belong to the header.
    pub fn skip<T: AsRef<str>>(&self, tokens: &[T]) -> usize {
        self.tokens
            .iter()
            .zip(tokens)
            .take_while(|(h, t)| h.as_str() == (*t).as_ref())
            .count()
    }

    /// Hash of the first `depth` tokens after the header, leaving out variable ones.
    pub fn path<T: AsRef<str>>(&self, tokens: &[T], skip: usize, depth: usize) -> u64 {
        let mut h = Fnv::new();
        h.write(&(skip as u64).to_le_bytes());
        for t in tokens[skip..].iter().take(depth) {
            let t = if self.variable.contains(&h.finish()) {
                WILDCARD
            } else {
                t.as_ref()
            };
            h.write(t.as_bytes());
            h.write(&[0xff]); // separator so ["ab","c"] != ["a","bc"]
        }
        h.finish()
    }
}

/// Tokens of up to `SAMPLE_LINES` text lines, spread over the whole log. JSON lines are left
/// out, because they are already reduced to their level and message.
fn sample<'a>(lines: &[&'a str]) -> Vec<Tokens<'a>> {
    let step = lines.len().div_ceil(SAMPLE_LINES).max(1);
    lines
        .chunks(step)
        .enumerate()
        .filter_map(|(i, chunk)| {
            // A fixed offset could hit the same line of a repeating sequence every time.
            let mut h = Fnv::new();
            h.write(&(i as u64).to_le_bytes());
            let line = chunk[(h.finish() % chunk.len() as u64) as usize];
            let tokens = tokenize(line);
            (!tokens.is_empty() && tokenize_json(line).is_none()).then_some(tokens)
        })
        .collect()
}

fn shared_tokens(sample: &[Tokens]) -> Vec<String> {
    let mut header = Vec::new();
    let mut lines: Vec<&Tokens> = sample.iter().collect();
    loop {
        let at = header.len();
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for word in lines.iter().filter_map(|l| l.get(at)) {
            *counts.entry(word).or_default() += 1;
        }
        // At most one word can be on more than half of the lines.
        let Some(word) = counts
            .into_iter()
            .find_map(|(word, n)| (n * 2 > sample.len()).then(|| word.to_string()))
        else {
            return header;
        };
        lines.retain(|l| l.get(at).is_some_and(|w| *w == word));
        let lengths: HashSet<usize> = lines.iter().map(|l| l.len()).collect();
        if lengths.len() < MIN_LENGTHS {
            return header;
        }
        header.push(word);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(text: &str) -> String {
        let lines: Vec<&str> = text.lines().collect();
        Header::detect(&lines, 2).tokens.join(" ")
    }

    #[test]
    fn stops_where_messages_start() {
        let text = "Dec 10 06:55:46 web app[7]: started\n\
                    Dec 10 06:55:47 web app[7]: listening on port 80\n\
                    Dec 10 06:55:48 web app[8]: cache warmed up\n\
                    \tat some.stack.Frame\n";
        assert_eq!(header(text), "Dec <NUM> <NUM>:<NUM>:<NUM> web app[<NUM>]:");
    }

    #[test]
    fn one_repeated_message_is_not_a_header() {
        assert_eq!(header(&"INFO auth user bob logged in\n".repeat(50)), "");
    }

    #[test]
    fn json_lines_have_no_header() {
        let text = "{\"level\":\"info\",\"msg\":\"up\"}\n\
                    {\"level\":\"info\",\"msg\":\"job done\"}\n\
                    {\"level\":\"info\",\"msg\":\"cache is warm\"}\n";
        assert_eq!(header(text), "");
    }

    #[test]
    fn lines_skip_only_the_part_they_have() {
        let h = Header {
            tokens: vec!["<NUM>".into(), "INFO".into()],
            ..Header::default()
        };
        assert_eq!(h.skip(&["<NUM>", "INFO", "up"]), 2);
        assert_eq!(h.skip(&["<NUM>", "ERROR", "down"]), 1);
        assert_eq!(h.skip(&["at", "main.rs"]), 0);
    }
}
