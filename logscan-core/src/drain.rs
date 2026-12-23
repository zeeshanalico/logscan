//! Log template mining with the Drain algorithm.
//!
//! Drain (He et al., ICWS 2017) groups log lines into templates in one pass:
//!
//! 1. Lines are bucketed by **token count** and their **first `prefix_depth` tokens**.
//!    Lines of different shapes never compete, so each bucket stays small.
//! 2. Inside a bucket, the line joins the most similar template if
//!    `matching tokens / length >= similarity`.
//! 3. When a line joins a template, positions that differ become `<*>`.
//!
//! Two kinds of lines are kept apart although Drain would put them together. Lines with an
//! error-like word, or with `warn`, never share a template with lines without one. And in a short message one
//! different word can change the meaning (`link up`, `link down`), so a bucket of
//! short messages starts out with a template for each. Only when it has more than a few does it
//! turn into a normal bucket.
//!
//! Drain assumes that the header (timestamp, host, process, ...) was cut off beforehand.
//! Here [`parse`] and [`parse_parallel`] find the header that most lines share, and steps 1
//! and 2 look only at the tokens after it. Templates still contain it.
//!
//! ## Parallelism
//!
//! Drain is sequential: each line depends on the templates built so far. To use all
//! cores, [`parse_parallel`] splits the input into chunks, runs an independent Drain
//! on each chunk with rayon, then feeds every chunk's templates (with their counts)
//! into one final Drain. Masking and matching, the expensive parts, run in parallel;
//! the merge step only sees a few templates per chunk.
//!
//! ## Memory
//!
//! [`parse_reader`] does the same without loading the log. It reads the log twice, first to find
//! the header, and keeps only a few chunks in memory at a time.
//!
//! ## Several files
//!
//! Every file is split into its own chunks. Chunks of files with the same kind of header are
//! merged in one final Drain, and the others in one each. Templates that turn out the same are
//! then added up, which mostly happens for JSON logs.

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::io::{self, Cursor, Read, Seek};
use std::sync::Arc;

use crate::blocks::{Block, Blocks};
use crate::fnv::Fnv;
use crate::header::{Formats, Header};
use crate::json::tokenize_json;
use crate::mask::tokenize;
use crate::sample::Sample;
use crate::summary::Severity;
use crate::timeline::{read_samples, Moment, Slots, Tally, Timeline};

/// Placeholder for template positions that vary between lines.
pub const WILDCARD: &str = "<*>";

/// In messages of at most this many tokens, one word is a large part of what they say.
const SHORT_MESSAGE: usize = 4;
/// Short messages with this many variants or fewer keep them all: `link up` and `link down`.
/// More variants than that are more likely to be values, such as user names.
const MAX_VARIANTS: usize = 8;

#[derive(Debug, Clone)]
pub struct Config {
    /// Minimum fraction of matching tokens for a line to join a template (0.0–1.0).
    pub similarity: f64,
    /// How many leading tokens are used to bucket lines, after the header they share.
    pub prefix_depth: usize,
    /// How many raw example lines to keep per template.
    pub max_examples: usize,
    /// Lines per chunk in [`parse_parallel`] and [`parse_reader`]. A chunk of very long lines
    /// ends earlier, to save memory.
    pub chunk_lines: usize,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            similarity: 0.5,
            prefix_depth: 2,
            max_examples: 3,
            chunk_lines: 50_000,
        }
    }
}

/// One group of similar lines.
#[derive(Debug, Clone)]
pub struct Cluster {
    pub template: Vec<String>,
    pub count: u64,
    /// 1-based line number where this pattern first appeared, in its file.
    pub first_line: usize,
    /// The first few raw lines that matched.
    pub examples: Vec<String>,
    /// The lines contain an error-like word (error, panic, timeout, ...). Lines that do never
    /// share a pattern with lines that don't.
    pub flagged: bool,
    /// The same for `warn`.
    pub(crate) warning: bool,
    /// When the lines were written, if that was asked for.
    pub(crate) tally: Option<Tally>,
    pub(crate) places: Places,
}

/// The files that the lines of a cluster are from, as positions in [`Logs::files`]. It is empty
/// while a file is being parsed.
///
/// [`Logs::files`]: crate::files::Logs::files
#[derive(Debug, Clone, Default)]
pub(crate) struct Places {
    /// Lines per file.
    pub counts: BTreeMap<usize, u64>,
    /// The file that `Cluster::first_line` is in.
    pub first: usize,
    /// The file of each of `Cluster::examples`.
    pub examples: Vec<usize>,
}

impl Cluster {
    /// Say that all the lines are from this file.
    fn set_file(&mut self, file: usize) {
        self.places = Places {
            counts: BTreeMap::from([(file, self.count)]),
            first: file,
            examples: vec![file; self.examples.len()],
        };
    }

    /// Add the times and files of lines that were added to this cluster, and where they start.
    /// Their number and examples must be added already.
    fn add_origin(&mut self, first_line: usize, tally: Option<Tally>, places: Places) {
        let known = |p: &Places| !p.counts.is_empty();
        let is_earlier = match (known(&self.places), known(&places)) {
            (true, false) => false, // the lines of a cluster that is not finished
            (false, true) => true,
            _ => {
                let time = |t: &Option<Tally>| t.as_ref().map(|t| t.first.instant());
                let order = match (time(&self.tally), time(&tally)) {
                    (Some(mine), Some(theirs)) if self.places.first != places.first => {
                        theirs.cmp(&mine)
                    }
                    _ => std::cmp::Ordering::Equal,
                };
                order
                    .then(places.first.cmp(&self.places.first))
                    .then(first_line.cmp(&self.first_line))
                    .is_lt()
            }
        };
        if is_earlier {
            self.first_line = first_line;
            self.places.first = places.first;
        }
        for (file, count) in places.counts {
            *self.places.counts.entry(file).or_default() += count;
        }
        let new_examples = self
            .examples
            .len()
            .saturating_sub(self.places.examples.len());
        let examples = places.examples.into_iter().take(new_examples);
        self.places.examples.extend(examples);
        match (&mut self.tally, tally) {
            (Some(tally), Some(more)) => tally.merge(&more),
            (None, more) => self.tally = more,
            (Some(_), None) => {}
        }
    }

    /// Add up two clusters with the same template.
    fn merge(&mut self, other: Cluster, max_examples: usize) {
        self.count += other.count;
        let room = max_examples.saturating_sub(self.examples.len());
        self.examples.extend(other.examples.into_iter().take(room));
        self.add_origin(other.first_line, other.tally, other.places);
    }

    pub fn template_string(&self) -> String {
        self.template.join(" ")
    }

    /// Short id that stays the same across runs for the same template.
    pub fn id(&self) -> String {
        let mut h = Fnv::new();
        for (i, t) in self.template.iter().enumerate() {
            if i > 0 {
                h.write(b" ");
            }
            h.write(t.as_bytes());
        }
        let h = h.finish();
        format!("{:08x}", (h ^ (h >> 32)) as u32)
    }
}

/// Groups lines one at a time. It can't know the header that later lines will share, so it
/// compares whole lines. [`parse`] and [`parse_parallel`] skip the header.
pub struct Drain {
    config: Config,
    header: Arc<Header>,
    /// Bucket key (token count + prefix tokens) -> bucket.
    groups: std::collections::HashMap<u64, Bucket>,
    clusters: Vec<Cluster>,
}

#[derive(Default)]
struct Bucket {
    /// Indices into `clusters`.
    clusters: Vec<usize>,
    /// A bucket of short messages that had too many variants to keep them apart.
    merged: bool,
}

impl Drain {
    pub fn new(config: Config) -> Self {
        Drain::with_header(config, Arc::default())
    }

    fn with_header(config: Config, header: Arc<Header>) -> Self {
        Drain {
            config,
            header,
            groups: Default::default(),
            clusters: Vec::new(),
        }
    }

    /// Add one raw log line, plain text or JSON. `line_no` is 1-based.
    pub fn add_line(&mut self, line: &str, line_no: usize) {
        let (tokens, severity) = read(line);
        if tokens.is_empty() {
            return;
        }
        let idx = self.add_tokens(&tokens, severity, 1, line_no, &[line]);
        self.clusters[idx].add_origin(line_no, None, Places::default());
    }

    /// Like [`Drain::add_line`], and also count the line in its slot of time.
    /// `moment` is `None` if the file has no times.
    fn add_timed_line(
        &mut self,
        line: &str,
        line_no: usize,
        moment: Option<Moment>,
        slots: &Slots,
    ) {
        let (tokens, severity) = read(line);
        if tokens.is_empty() {
            return;
        }
        let slot = moment.map_or(0, |moment| slots.of(moment));
        let examples: &[&str] = if slot >= slots.examples_from {
            &[line]
        } else {
            &[]
        };
        let idx = self.add_tokens(&tokens, severity, 1, line_no, examples);
        let cluster = &mut self.clusters[idx];
        cluster.add_origin(line_no, None, Places::default());
        if let Some(moment) = moment {
            cluster
                .tally
                .get_or_insert_with(|| Tally::new(moment, slots.len()))
                .add(moment, slot);
        }
    }

    /// Merge a template produced by another `Drain` (used by [`parse_parallel`]).
    pub fn add_cluster(&mut self, c: Cluster) {
        self.join(c);
    }

    /// Returns the index of the cluster that `c` joined.
    fn join(&mut self, c: Cluster) -> usize {
        let examples: Vec<&str> = c.examples.iter().map(String::as_str).collect();
        let severity = Severity {
            flagged: c.flagged,
            warning: c.warning,
        };
        let idx = self.add_tokens(&c.template, severity, c.count, c.first_line, &examples);
        self.clusters[idx].add_origin(c.first_line, c.tally, c.places);
        idx
    }

    /// Finish and return clusters, most frequent first.
    pub fn into_clusters(mut self) -> Vec<Cluster> {
        self.clusters.retain(|c| c.count > 0); // see `merge_variants`
        sort(&mut self.clusters);
        self.clusters
    }

    /// Returns the index of the cluster that the tokens joined, so the caller can call
    /// [`Cluster::add_origin`].
    fn add_tokens<T: AsRef<str>>(
        &mut self,
        tokens: &[T],
        severity: Severity,
        count: u64,
        first_line: usize,
        examples: &[&str],
    ) -> usize {
        let skip = self.header.skip(tokens);
        let key = group_key(
            tokens,
            severity,
            &self.header,
            skip,
            self.config.prefix_depth,
        );
        let bucket = self.groups.entry(key).or_default();
        let is_wildcard = |t: &T| -> bool { t.as_ref() == WILDCARD };
        let keep_apart = !bucket.merged && tokens.len() - skip <= SHORT_MESSAGE;
        // Another `Drain` may have found too many variants of this message.
        if keep_apart && tokens[skip..].iter().any(is_wildcard) {
            self.merge_variants(key);
            return self.add_tokens(tokens, severity, count, first_line, examples);
        }
        let Drain {
            config, clusters, ..
        } = self;

        // Find the most similar template in this bucket.
        let mut best: Option<(usize, f64)> = None;
        for &idx in &bucket.clusters {
            let template = &clusters[idx].template;
            if template.len() != tokens.len() {
                continue; // hash collision between buckets
            }
            if keep_apart && !same_words(&template[skip..], &tokens[skip..]) {
                continue;
            }
            let sim = similarity(&template[skip..], &tokens[skip..]);
            if sim >= config.similarity && best.is_none_or(|(_, b)| sim > b) {
                best = Some((idx, sim));
            }
        }

        match best {
            Some((idx, _)) => {
                let c = &mut clusters[idx];
                for (i, (slot, tok)) in c.template.iter_mut().zip(tokens).enumerate() {
                    let tok: &str = tok.as_ref();
                    if keep_apart && i >= skip {
                        break; // only the kind of value differs, so the first one will do
                    }
                    if slot.as_str() != WILDCARD && slot.as_str() != tok {
                        *slot = WILDCARD.to_string();
                    }
                }
                c.count += count;
                for ex in examples {
                    if c.examples.len() >= config.max_examples {
                        break;
                    }
                    c.examples.push((*ex).to_string());
                }
                idx
            }
            None => {
                bucket.clusters.push(clusters.len());
                let too_many = keep_apart && bucket.clusters.len() > MAX_VARIANTS;
                clusters.push(Cluster {
                    template: tokens
                        .iter()
                        .map(|t| {
                            let t: &str = t.as_ref();
                            t.to_string()
                        })
                        .collect(),
                    count,
                    first_line,
                    flagged: severity.flagged,
                    warning: severity.warning,
                    examples: examples
                        .iter()
                        .take(config.max_examples)
                        .map(|s| (*s).to_string())
                        .collect(),
                    tally: None,
                    places: Places::default(),
                });
                if too_many {
                    return self.merge_variants(key);
                }
                self.clusters.len() - 1
            }
        }
    }

    /// Turn a bucket of short messages into a normal one, as if it had always been.
    /// Returns the index of the cluster that its newest one joined.
    fn merge_variants(&mut self, key: u64) -> usize {
        let bucket = self.groups.entry(key).or_default();
        bucket.merged = true;
        let mut newest = 0;
        for idx in std::mem::take(&mut bucket.clusters) {
            let old = &mut self.clusters[idx];
            let c = Cluster {
                template: std::mem::take(&mut old.template),
                examples: std::mem::take(&mut old.examples),
                tally: old.tally.take(),
                places: std::mem::take(&mut old.places),
                ..*old
            };
            old.count = 0; // left out by `into_clusters`
            newest = self.join(c);
        }
        newest
    }
}

/// Most frequent first.
fn sort(clusters: &mut [Cluster]) {
    clusters.sort_by_key(|c| (Reverse(c.count), c.places.first, c.first_line));
}

/// The masked tokens of a line, plain text or JSON, and how bad it is.
fn read(line: &str) -> (Vec<Cow<'_, str>>, Severity) {
    match tokenize_json(line) {
        // Field names can contain such words too, so only look at what is kept.
        Some(tokens) => {
            let severity = Severity::of(&tokens.join(" "));
            (tokens, severity)
        }
        None => (tokenize(line), Severity::of(line)),
    }
}

fn group_key<T: AsRef<str>>(
    tokens: &[T],
    severity: Severity,
    header: &Header,
    skip: usize,
    depth: usize,
) -> u64 {
    let mut h = Fnv::new();
    h.write(&[u8::from(severity.flagged), u8::from(severity.warning)]);
    for level in header.levels(tokens, skip) {
        h.write(level.as_bytes());
        h.write(&[0xff]);
    }
    h.write(&(tokens.len() as u64).to_le_bytes());
    h.write(&header.path(tokens, skip, depth).to_le_bytes());
    h.finish()
}

/// Do the lines differ only in values, such as `key=<HEX>` and `key=<NUM>`?
fn same_words<T: AsRef<str>>(template: &[String], tokens: &[T]) -> bool {
    template.iter().zip(tokens).all(|(t, tok)| {
        let tok: &str = tok.as_ref();
        t == tok || (t.contains('<') && tok.contains('<'))
    })
}

/// Fraction of positions where the template matches the tokens.
/// Wildcards in the template count as matches.
fn similarity<T: AsRef<str>>(template: &[String], tokens: &[T]) -> f64 {
    if template.is_empty() {
        return 1.0; // the lines are all header
    }
    let matched = template
        .iter()
        .zip(tokens)
        .filter(|(t, tok)| {
            let tok: &str = tok.as_ref();
            t.as_str() == WILDCARD || t.as_str() == tok
        })
        .count();
    matched as f64 / template.len() as f64
}

/// Parse on a single thread. Useful as a baseline for benchmarks.
pub fn parse(text: &str, config: &Config) -> Vec<Cluster> {
    let header = Header::detect(&Sample::of(text), config.prefix_depth);
    let mut drain = Drain::with_header(config.clone(), Arc::new(header));
    for (i, line) in text.lines().enumerate() {
        drain.add_line(line, i + 1);
    }
    drain.into_clusters()
}

/// Parse using all CPU cores (see the module docs for how chunks are merged).
pub fn parse_parallel(text: &str, config: &Config) -> Vec<Cluster> {
    parse_reader(Cursor::new(text), config).expect("text in memory can always be read")
}

/// Like [`parse_parallel`], for the raw bytes of a log that may be larger than memory. They are
/// decoded like [`decode`](crate::decode()) does.
pub fn parse_reader(input: impl Read + Seek + Send, config: &Config) -> io::Result<Vec<Cluster>> {
    parse_logs(&mut Blocks::new(input, config.chunk_lines), config)
}

pub(crate) fn parse_logs(blocks: &mut Blocks, config: &Config) -> io::Result<Vec<Cluster>> {
    let samples = read_samples(blocks)?;
    parse_blocks(blocks, &samples, config, |drain, block| {
        let first_line = block.first_line;
        for (i, line) in block.into_text().lines().enumerate() {
            drain.add_line(line, first_line + i + 1);
        }
    })
}

/// Like [`parse_logs`], with a [`Tally`] for every cluster with lines from a file with times.
/// The samples and the timeline must come from the same blocks.
pub(crate) fn parse_timed(
    blocks: &mut Blocks,
    samples: &[Sample],
    config: &Config,
    timeline: &Timeline,
    slots: &Slots,
) -> io::Result<Vec<Cluster>> {
    parse_blocks(blocks, samples, config, |drain, block| {
        let first_line = block.first_line;
        let mut clock = timeline.clock(block.file, block.index);
        for (i, line) in block.into_text().lines().enumerate() {
            let moment = clock.as_mut().map(|clock| clock.read(line));
            drain.add_timed_line(line, first_line + i + 1, moment, slots);
        }
    })
}

fn parse_blocks(
    blocks: &mut Blocks,
    samples: &[Sample],
    config: &Config,
    add_block: impl Fn(&mut Drain, Block) + Sync,
) -> io::Result<Vec<Cluster>> {
    let formats = Formats::detect(samples, config.prefix_depth);
    let drain = |format: usize| Drain::with_header(config.clone(), formats.headers[format].clone());
    let mut merged: Vec<Drain> = (0..formats.headers.len()).map(drain).collect();
    blocks.each(
        |block| {
            let file = block.file;
            let format = formats.of_file[file];
            let mut drain = drain(format);
            add_block(&mut drain, block);
            let mut clusters = drain.into_clusters();
            clusters.iter_mut().for_each(|c| c.set_file(file));
            (format, clusters)
        },
        // Chunks arrive in file order, so earliest examples and line numbers win.
        |(format, clusters)| {
            for cluster in clusters {
                merged[format].add_cluster(cluster);
            }
        },
    )?;
    let parts = merged.into_iter().map(Drain::into_clusters).collect();
    Ok(combine(parts, config.max_examples))
}

/// Add up clusters from different formats that have the same template, so the same id.
fn combine(mut parts: Vec<Vec<Cluster>>, max_examples: usize) -> Vec<Cluster> {
    if parts.len() < 2 {
        return parts.pop().unwrap_or_default();
    }
    let mut clusters: Vec<Cluster> = Vec::new();
    let key = |c: &Cluster| (c.template.clone(), c.flagged, c.warning);
    let mut known: HashMap<_, usize> = HashMap::new();
    for part in parts {
        let mut new = Vec::new();
        for c in part {
            match known.get(&key(&c)) {
                Some(&i) => clusters[i].merge(c, max_examples),
                None => new.push(c),
            }
        }
        for c in new {
            known.entry(key(&c)).or_insert(clusters.len());
            clusters.push(c);
        }
    }
    sort(&mut clusters);
    clusters
}

#[cfg(test)]
mod tests {
    use super::*;

    fn templates(clusters: &[Cluster]) -> Vec<String> {
        let mut t: Vec<String> = clusters.iter().map(Cluster::template_string).collect();
        t.sort();
        t
    }

    #[test]
    fn lines_differing_only_in_numbers_group_together() {
        let text = "INFO GET /users/1 200 12ms\nINFO GET /users/22 200 7ms\nINFO GET /users/333 200 91ms\n";
        let clusters = parse(text, &Config::default());
        assert_eq!(clusters.len(), 1);
        assert_eq!(clusters[0].count, 3);
        assert_eq!(
            clusters[0].template_string(),
            "INFO GET /users/<NUM> <NUM> <NUM>"
        );
        assert_eq!(clusters[0].first_line, 1);
    }

    /// log4j's `%d` and Python's `logging` write the milliseconds after a comma.
    #[test]
    fn comma_milliseconds_do_not_split_patterns() {
        let mut text = String::new();
        for i in 0..600 {
            let msg = match i % 3 {
                0 => format!("INFO main: job {i} finished"),
                1 => "WARN pool: slow query on replica".to_string(),
                _ => "INFO main: heartbeat".to_string(),
            };
            text.push_str(&format!(
                "2026-12-04 18:{:02}:{:02},{:03} {msg}\n",
                i / 60,
                i % 60,
                i * 37 % 1_000
            ));
        }
        for clusters in [
            parse(&text, &Config::default()),
            parse_parallel(&text, &Config::default()),
        ] {
            let time = "<HEX> <NUM>:<NUM>:<NUM>";
            assert_eq!(
                templates(&clusters),
                [
                    format!("{time} INFO main: heartbeat"),
                    format!("{time} INFO main: job <NUM> finished"),
                    format!("{time} WARN pool: slow query on replica"),
                ]
            );
        }
    }

    #[test]
    fn differing_words_become_wildcards() {
        let text = "INFO auth user alice logged in\nINFO auth user bob logged in\n";
        let clusters = parse(text, &Config::default());
        assert_eq!(clusters.len(), 1);
        assert_eq!(
            clusters[0].template_string(),
            "INFO auth user <*> logged in"
        );
    }

    #[test]
    fn different_messages_stay_separate() {
        let text =
            "INFO cache hit key 1\nERROR db connection refused by host\nINFO cache hit key 2\n";
        let clusters = parse(text, &Config::default());
        assert_eq!(clusters.len(), 2);
        assert_eq!(clusters[0].count, 2); // most frequent first
    }

    #[test]
    fn blank_lines_are_ignored() {
        let clusters = parse("\n\n   \nINFO ok\n", &Config::default());
        assert_eq!(clusters.len(), 1);
        assert_eq!(clusters[0].first_line, 4);
    }

    #[test]
    fn parallel_matches_sequential() {
        let mut text = String::new();
        for i in 0..1_000 {
            match i % 3 {
                0 => text.push_str(&format!("t{i} INFO GET /users/{i} 200 {}ms\n", i % 97)),
                1 => text.push_str(&format!("t{i} WARN slow query took {}ms\n", i * 3)),
                _ => text.push_str(&format!("t{i} INFO job {i} done\n")),
            }
        }
        text.push_str("t9 FATAL panic at src/main.rs:42\n");

        let config = Config {
            chunk_lines: 64, // force many chunks
            ..Config::default()
        };
        let seq = parse(&text, &config);
        let par = parse_parallel(&text, &config);

        assert_eq!(templates(&seq), templates(&par));
        let total: u64 = par.iter().map(|c| c.count).sum();
        assert_eq!(total, 1_001);
        let panic = par
            .iter()
            .find(|c| c.template_string().contains("panic"))
            .unwrap();
        assert_eq!(panic.first_line, 1_001);
    }

    /// 20,000 routine JSON lines and one panic. Python's `json.dumps` writes a space after
    /// `:` and `,`; most other loggers don't.
    fn json_log(colon: &str, comma: &str) -> String {
        let line = |i: usize, level: &str, msg: &str| {
            format!(
                "{{\"time\"{colon}\"2026-12-04T14:02:{:02}Z\"{comma}\"level\"{colon}\"{level}\"{comma}\"msg\"{colon}\"{msg}\"{comma}\"id\"{colon}{i}}}\n",
                i % 60
            )
        };
        let mut text = String::new();
        for i in 0..20_000 {
            if i == 12_345 {
                text.push_str(&line(i, "fatal", "worker panic"));
            }
            text.push_str(&match i % 4 {
                0 => line(i, "info", "request completed"),
                1 => line(i, "info", "job finished"),
                2 => line(i, "debug", "cache hit"),
                _ => line(i, "warn", "slow query"),
            });
        }
        text
    }

    #[test]
    fn json_errors_are_not_merged_into_routine_lines() {
        let config = Config {
            chunk_lines: 1_000,
            ..Config::default()
        };
        for text in [json_log(": ", ", "), json_log(":", ",")] {
            for clusters in [parse(&text, &config), parse_parallel(&text, &config)] {
                assert_eq!(
                    templates(&clusters),
                    [
                        "debug cache hit",
                        "fatal worker panic",
                        "info job finished",
                        "info request completed",
                        "warn slow query",
                    ]
                );
                let panic = clusters.last().unwrap();
                assert_eq!((panic.count, panic.first_line), (1, 12_346));
                // Examples stay raw, so no field is lost.
                assert!(panic.examples[0].contains("12345"));
            }
        }
    }

    #[test]
    fn json_error_field_keeps_a_line_out_of_a_similar_pattern() {
        let mut text = "{\"level\": \"info\", \"msg\": \"request done in 5ms\"}\n".repeat(100);
        text.push_str(
            "{\"level\": \"info\", \"msg\": \"request done\", \"error\": \"connection reset\"}\n",
        );
        let clusters = parse(&text, &Config::default());
        assert_eq!(
            templates(&clusters),
            [
                "info request done in <NUM>",
                "info+error request done error=connection reset",
            ]
        );
    }

    /// Shapes and proportions of the OpenSSH sample in Loghub: every line starts with the
    /// same six tokens, and one login succeeds among hundreds that fail.
    fn ssh_log() -> String {
        let mut text = String::new();
        for i in 0..2_000 {
            let (min, sec, pid) = (i / 60 % 60, i % 60, 24_200 + i);
            let msg = match i % 5 {
                _ if i == 957 => "Accepted password for fztu from 119.137.62.142 port 49116 ssh2",
                0 => "Failed password for root from 183.62.140.253 port 5049 ssh2",
                1 => "Received disconnect from 183.62.140.253: 11: Bye Bye [preauth]",
                2 => "pam_unix(sshd:auth): check pass; user unknown",
                3 => "Invalid user webmaster from 173.234.31.186",
                _ => "Connection closed by 173.234.31.186 [preauth]",
            };
            text.push_str(&format!(
                "Dec 10 09:{min:02}:{sec:02} LabSZ sshd[{pid}]: {msg}\n"
            ));
        }
        text
    }

    #[test]
    fn shared_header_does_not_hide_the_only_successful_login() {
        let text = ssh_log();
        let config = Config {
            chunk_lines: 300,
            ..Config::default()
        };
        for clusters in [parse(&text, &config), parse_parallel(&text, &config)] {
            let header = "<MONTH> <NUM> <NUM>:<NUM>:<NUM> LabSZ sshd[<NUM>]:";
            assert_eq!(
                templates(&clusters),
                [
                    "Accepted password for fztu from <IP> port <NUM> <ID>",
                    "Connection closed by <IP> [preauth]",
                    "Failed password for root from <IP> port <NUM> <ID>",
                    "Invalid user webmaster from <IP>",
                    "Received disconnect from <IP>: <NUM>: Bye Bye [preauth]",
                    "pam_unix(sshd:auth): check pass; user unknown",
                ]
                .map(|message| format!("{header} {message}"))
            );
            let login = clusters.last().unwrap();
            assert_eq!((login.count, login.first_line), (1, 958));
        }
    }

    #[test]
    fn names_right_after_the_header_do_not_split_patterns() {
        let mut text = String::new();
        for a in ["al", "bo", "cy", "da", "ed", "fi", "gu"] {
            for b in ["ax", "by", "co", "de", "fu", "gi", "ho"] {
                for action in ["logged in", "logged out", "was locked by admin", "left"] {
                    text.push_str(&format!("09:15:02 INFO user {a}{b} {action}\n"));
                }
            }
        }
        let clusters = parse(&text, &Config::default());
        assert_eq!(
            templates(&clusters),
            [
                "<NUM>:<NUM>:<NUM> INFO user <*> left",
                "<NUM>:<NUM>:<NUM> INFO user <*> logged <*>",
                "<NUM>:<NUM>:<NUM> INFO user <*> was locked by admin",
            ]
        );
    }

    /// Templates and counts, after checking that both parsers agree.
    fn both(text: &str) -> Vec<(String, u64)> {
        let config = Config {
            chunk_lines: 50,
            ..Config::default()
        };
        let sorted = |clusters: Vec<Cluster>| {
            let mut t: Vec<_> = clusters
                .iter()
                .map(|c| (c.template_string(), c.count))
                .collect();
            t.sort();
            t
        };
        let seq = sorted(parse(text, &config));
        assert_eq!(seq, sorted(parse_parallel(text, &config)));
        seq
    }

    #[test]
    fn hosts_and_threads_do_not_split_patterns() {
        let mut syslog = String::new();
        let mut threads = String::new();
        for i in 0..400 {
            let host = ["alpha", "beta", "gamma"][i / 3 % 3];
            let thread = ["main", "IPC Server handler 4 on 80", "Event Handler"][i / 3 % 3];
            let (level, msg) = [
                ("INFO", "job finished"),
                ("WARN", "slow query on replica"),
                ("INFO", "cache is warm again now"),
            ][i % 3];
            syslog += &format!("Dec {} 09:15:02 {host} app[{i}]: {msg}\n", i % 28 + 1);
            threads += &format!("09:15:02 {level} [{thread}] {msg}\n");
        }
        assert_eq!(both(&syslog).len(), 3);
        assert_eq!(both(&threads).len(), 3);
    }

    #[test]
    fn services_that_start_and_stop_are_not_hosts() {
        let mut text = String::new();
        for i in 0..300 {
            let service = ["nginx", "the login service", "all kernel modules now"][i % 3];
            let action = ["Starting", "Stopping"][i / 3 % 2];
            text += &format!("Dec 10 09:15:02 web systemd[1]: {action} {service}\n");
        }
        assert_eq!(both(&text).len(), 6);
    }

    #[test]
    fn lines_of_different_severity_do_not_share_a_pattern() {
        let mut text = String::new();
        for i in 0..90 {
            let state = ["normal", "warning", "critical"][i % 3];
            text += &format!("{i} node-{i} sensor reports that the fan speed is {state}\n");
        }
        let patterns = both(&text);
        assert_eq!(patterns.len(), 3);
        assert!(patterns.iter().all(|(_, count)| *count == 30));
    }

    #[test]
    fn an_error_word_in_a_wildcard_still_flags_the_pattern() {
        let text = "INFO auth for alice has failed\nINFO auth for alice has timeout\n";
        let clusters = parse(text, &Config::default());
        assert_eq!(templates(&clusters), ["INFO auth for alice has <*>"]);
        assert!(clusters[0].flagged);
    }

    #[test]
    fn short_messages_keep_a_few_variants_apart_but_not_many() {
        let mut text = String::new();
        for i in 0..200 {
            text += &format!("port {i} is {}\n", ["up", "down"][i % 2]);
            let name: String = format!("{i:03}")
                .bytes()
                .map(|b| char::from(b - b'0' + b'a'))
                .collect();
            text += &format!("hello there {name}\n");
        }
        assert_eq!(
            both(&text),
            [
                ("hello there <*>".to_string(), 200),
                ("port <NUM> is down".to_string(), 100),
                ("port <NUM> is up".to_string(), 100),
            ]
        );
    }

    #[test]
    fn a_line_that_is_all_header_is_one_pattern() {
        let text = "09:15:02 INFO\n09:15:03 INFO\n09:15:04 INFO up\n09:15:05 INFO job done\n";
        let clusters = parse(text, &Config::default());
        assert_eq!(clusters.len(), 3);
        assert_eq!(clusters[0].template_string(), "<NUM>:<NUM>:<NUM> INFO");
        assert_eq!(clusters[0].count, 2);
    }

    #[test]
    fn ids_are_stable() {
        let a = parse("INFO GET /x 1\n", &Config::default());
        let b = parse("INFO GET /x 2\n", &Config::default());
        assert_eq!(a[0].id(), b[0].id());
        assert_eq!(a[0].id().len(), 8);
    }
}
