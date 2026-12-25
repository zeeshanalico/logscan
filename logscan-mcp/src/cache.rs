//! Logs that were parsed, kept for the next call.
//!
//! An agent calls `summarize` and then `show` a few times, or `diff` and then `show` with the same
//! time. Each of them needs every line of the logs grouped, which takes seconds for a large log,
//! and nothing of that depends on what is shown afterwards. So the patterns are kept.
//!
//! They are only used again for the same files with the same size and time of change, so a log
//! that is still being written is read again.

use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use logscan_core::{Config, Filter, LogError, Logs, ParsedLogs, SplitLogs};

/// Keep the logs of this many calls. An agent rarely looks at more at a time.
const MAX_ENTRIES: usize = 4;
/// Keep at most this much, in bytes. It is mostly the lines of the patterns.
const MAX_MEMORY: usize = 256 << 20;
/// Keep enough lines of every pattern to show at least this many, which is what `show` returns if
/// it is not asked for more. So a `show` after a `summarize` doesn't have to read the logs again.
pub const SHOW_LINES: usize = 5;

/// The logs that were parsed last, the latest at the end.
#[derive(Default)]
pub struct Cache(Mutex<Vec<(Key, Kept)>>);

#[derive(Clone)]
enum Kept {
    Whole(Arc<ParsedLogs>),
    Split(Arc<SplitLogs>),
}

/// What the patterns depend on.
#[derive(PartialEq)]
struct Key {
    /// As they were given, because their order can decide which line is the first of a pattern.
    paths: Vec<PathBuf>,
    files: Vec<Stamp>,
    /// The bits of the number, which has no equality of its own.
    similarity: u64,
    /// The time that the logs are split at, as it was written.
    since: Option<String>,
    /// Which lines were read.
    filter: Filter,
}

/// A file as it was when it was read.
#[derive(PartialEq, PartialOrd)]
struct Stamp {
    path: PathBuf,
    bytes: u64,
    changed: SystemTime,
}

impl Key {
    /// `None` if it is not known what the files are like now. Then nothing is kept.
    fn of(paths: &[String], logs: &Logs, config: &Config, since: Option<&str>) -> Option<Self> {
        // Lines from a place on are asked for once, and would take the room of the first ones.
        if config.examples_after.is_some() {
            return None;
        }
        let mut files = Vec::new();
        for path in logs.paths() {
            let meta = fs::metadata(path).ok()?;
            files.push(Stamp {
                path: path.to_path_buf(),
                bytes: meta.len(),
                changed: meta.modified().ok()?,
            });
        }
        files.sort_by(|a, b| a.partial_cmp(b).expect("times and paths have an order"));
        Some(Key {
            paths: paths.iter().map(PathBuf::from).collect(),
            files,
            similarity: config.similarity.to_bits(),
            since: since.map(|since| since.trim().to_string()),
            filter: config.filter.clone(),
        })
    }
}

impl Kept {
    fn max_examples(&self) -> usize {
        match self {
            Kept::Whole(parsed) => parsed.max_examples(),
            Kept::Split(split) => split.max_examples(),
        }
    }

    fn memory(&self) -> usize {
        match self {
            Kept::Whole(parsed) => parsed.memory(),
            Kept::Split(split) => split.memory(),
        }
    }
}

impl Cache {
    /// The patterns of the logs, with enough lines of each to show `lines` of them and to know
    /// whether there are more. `paths` are the logs as the agent named them.
    pub fn whole(
        &self,
        paths: &[String],
        logs: Logs<'static>,
        config: &Config,
        lines: usize,
    ) -> io::Result<Arc<ParsedLogs>> {
        let key = Key::of(paths, &logs, config, None);
        if let Some(Kept::Whole(parsed)) = self.get(key.as_ref(), lines) {
            return Ok(parsed);
        }
        let parsed = Arc::new(ParsedLogs::read(logs, &keeping(config, lines))?);
        self.put(key, Kept::Whole(parsed.clone()));
        Ok(parsed)
    }

    /// The same, counted before and since a time.
    pub fn split(
        &self,
        paths: &[String],
        logs: Logs<'static>,
        since: &str,
        config: &Config,
        lines: usize,
    ) -> Result<Arc<SplitLogs>, LogError> {
        let key = Key::of(paths, &logs, config, Some(since));
        if let Some(Kept::Split(split)) = self.get(key.as_ref(), lines) {
            return Ok(split);
        }
        let split = Arc::new(SplitLogs::read(logs, since, &keeping(config, lines))?);
        self.put(key, Kept::Split(split.clone()));
        Ok(split)
    }

    fn get(&self, key: Option<&Key>, lines: usize) -> Option<Kept> {
        let mut entries = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let i = entries.iter().position(|(k, _)| Some(k) == key)?;
        if entries[i].1.max_examples() <= lines {
            return None;
        }
        let entry = entries.remove(i);
        let kept = entry.1.clone();
        entries.push(entry);
        Some(kept)
    }

    fn put(&self, key: Option<Key>, kept: Kept) {
        let Some(key) = key else {
            return;
        };
        let mut entries = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        // What was kept of these logs has fewer lines, or another call was just as fast.
        entries.retain(|(k, _)| *k != key);
        entries.push((key, kept));
        let memory = |entries: &[(Key, Kept)]| -> usize {
            entries.iter().map(|(_, kept)| kept.memory()).sum()
        };
        while entries.len() > MAX_ENTRIES || memory(&entries) > MAX_MEMORY {
            entries.remove(0);
        }
    }
}

/// One line more than is shown tells whether the pattern has more.
fn keeping(config: &Config, lines: usize) -> Config {
    Config {
        max_examples: lines.max(SHOW_LINES) + 1,
        ..config.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use logscan_core::SummaryOptions;
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::path::Path;
    use std::time::Duration;

    fn log(dir: &Path, name: &str) -> String {
        let path = dir.join(name);
        let mut text = String::new();
        for i in 0..300 {
            text += &format!(
                "2026-12-04 15:{:02}:{:02} INFO job {i} done\n",
                i / 60,
                i % 60
            );
        }
        text += "2026-12-04 15:05:00 ERROR disk full\n";
        fs::write(&path, text).unwrap();
        path.to_str().unwrap().to_string()
    }

    fn whole(cache: &Cache, paths: &[String], similarity: f64, lines: usize) -> Arc<ParsedLogs> {
        let mut logs = Logs::default();
        paths.iter().for_each(|path| logs.add_path(path).unwrap());
        let config = Config {
            similarity,
            ..Config::default()
        };
        cache.whole(paths, logs, &config, lines).unwrap()
    }

    fn split(cache: &Cache, paths: &[String], since: &str) -> Arc<SplitLogs> {
        let mut logs = Logs::default();
        paths.iter().for_each(|path| logs.add_path(path).unwrap());
        (cache.split(paths, logs, since, &Config::default(), SHOW_LINES)).unwrap()
    }

    fn lines(parsed: &ParsedLogs) -> u64 {
        parsed.summarize(&SummaryOptions::default()).total_lines
    }

    #[test]
    fn the_same_logs_are_parsed_once() {
        let dir = tempfile::tempdir().unwrap();
        let paths = [log(dir.path(), "a.log"), log(dir.path(), "b.log")];
        let cache = Cache::default();
        let first = whole(&cache, &paths, 0.5, SHOW_LINES);
        assert!(Arc::ptr_eq(&first, &whole(&cache, &paths, 0.5, SHOW_LINES)));
        // The order of the files can decide which line is the first of a pattern.
        let turned = [paths[1].clone(), paths[0].clone()];
        assert!(!Arc::ptr_eq(
            &first,
            &whole(&cache, &turned, 0.5, SHOW_LINES)
        ));
        assert!(!Arc::ptr_eq(
            &first,
            &whole(&cache, &paths, 0.9, SHOW_LINES)
        ));
        assert!(Arc::ptr_eq(&first, &whole(&cache, &paths, 0.5, SHOW_LINES)));
    }

    #[test]
    fn a_folder_is_parsed_again_when_a_file_in_it_grew() {
        let dir = tempfile::tempdir().unwrap();
        let path = log(dir.path(), "a.log");
        let folder = [dir.path().to_str().unwrap().to_string()];
        let cache = Cache::default();
        let first = whole(&cache, &folder, 0.5, SHOW_LINES);
        assert_eq!(lines(&first), 301);

        let mut file = OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(b"2026-12-04 15:06:00 FATAL worker panic\n")
            .unwrap();
        assert_eq!(lines(&whole(&cache, &folder, 0.5, SHOW_LINES)), 302);

        log(dir.path(), "b.log");
        assert_eq!(lines(&whole(&cache, &folder, 0.5, SHOW_LINES)), 603);
    }

    #[test]
    fn a_file_that_was_written_again_with_the_same_size_is_parsed_again() {
        let dir = tempfile::tempdir().unwrap();
        let paths = [log(dir.path(), "a.log")];
        let cache = Cache::default();
        let first = whole(&cache, &paths, 0.5, SHOW_LINES);
        let later = SystemTime::now() + Duration::from_secs(60);
        File::options()
            .write(true)
            .open(&paths[0])
            .unwrap()
            .set_modified(later)
            .unwrap();
        assert!(!Arc::ptr_eq(
            &first,
            &whole(&cache, &paths, 0.5, SHOW_LINES)
        ));
    }

    #[test]
    fn logs_are_parsed_again_for_more_lines_than_were_kept() {
        let dir = tempfile::tempdir().unwrap();
        let paths = [log(dir.path(), "a.log")];
        let cache = Cache::default();
        let few = whole(&cache, &paths, 0.5, 2);
        // One more than is shown, which tells whether the pattern has more.
        assert_eq!(few.max_examples(), SHOW_LINES + 1);
        assert!(Arc::ptr_eq(&few, &whole(&cache, &paths, 0.5, SHOW_LINES)));

        let many = whole(&cache, &paths, 0.5, 50);
        assert_eq!(many.max_examples(), 51);
        // That one has enough lines for every call with fewer.
        assert!(Arc::ptr_eq(&many, &whole(&cache, &paths, 0.5, SHOW_LINES)));
        assert!(Arc::ptr_eq(&many, &whole(&cache, &paths, 0.5, 50)));
    }

    #[test]
    fn lines_after_a_place_do_not_take_the_place_of_the_first_ones() {
        let dir = tempfile::tempdir().unwrap();
        let paths = [log(dir.path(), "a.log")];
        let cache = Cache::default();
        let first = whole(&cache, &paths, 0.5, SHOW_LINES);
        let later = || {
            let config = Config {
                examples_after: Some("100".into()),
                ..Config::default()
            };
            let mut logs = Logs::default();
            logs.add_path(&paths[0]).unwrap();
            cache.whole(&paths, logs, &config, SHOW_LINES).unwrap()
        };
        let id = first.summarize(&SummaryOptions::default()).frequent[0]
            .id
            .clone();
        let shown = later().examples(&id, 1).unwrap();
        assert!(
            shown.text.ends_with("INFO job 100 done\n"),
            "{}",
            shown.text
        );
        assert!(!Arc::ptr_eq(&later(), &later()));
        assert!(Arc::ptr_eq(&first, &whole(&cache, &paths, 0.5, SHOW_LINES)));
    }

    #[test]
    fn logs_that_were_split_at_a_time_are_kept_for_that_time() {
        let dir = tempfile::tempdir().unwrap();
        let paths = [log(dir.path(), "a.log")];
        let cache = Cache::default();
        let first = split(&cache, &paths, "15:04");
        assert!(Arc::ptr_eq(&first, &split(&cache, &paths, " 15:04 ")));
        assert!(!Arc::ptr_eq(&first, &split(&cache, &paths, "15:03")));
        // A summary of the same logs is not a comparison.
        whole(&cache, &paths, 0.5, SHOW_LINES);
        assert!(Arc::ptr_eq(&first, &split(&cache, &paths, "15:04")));
    }

    #[test]
    fn only_the_logs_of_the_last_calls_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::default();
        let paths: Vec<[String; 1]> = (0..=MAX_ENTRIES)
            .map(|i| [log(dir.path(), &format!("{i}.log"))])
            .collect();
        let first = whole(&cache, &paths[0], 0.5, SHOW_LINES);
        let second = whole(&cache, &paths[1], 0.5, SHOW_LINES);
        for paths in &paths[2..] {
            whole(&cache, paths, 0.5, SHOW_LINES);
        }
        assert!(Arc::ptr_eq(
            &second,
            &whole(&cache, &paths[1], 0.5, SHOW_LINES)
        ));
        assert!(!Arc::ptr_eq(
            &first,
            &whole(&cache, &paths[0], 0.5, SHOW_LINES)
        ));
    }
}
