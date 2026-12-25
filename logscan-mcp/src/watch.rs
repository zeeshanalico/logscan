//! The logs that agents watch with the `watch` tool.
//!
//! A thread follows the logs of each watch all the time, and not only while the agent asks. So log
//! rotation between two calls loses nothing, and lines count at the time when they were written.

use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::{absolute, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use logscan_core::{group_digits, Config, Follower, NewPattern};
use serde_json::{json, Value};

/// How often to look for new lines.
const INTERVAL: Duration = Duration::from_millis(200);
/// How often a call looks if there is something for it.
const PAUSE: Duration = Duration::from_millis(50);
/// Many clients give up on a call after a minute.
const MAX_WAIT: Duration = Duration::from_secs(45);
/// Lines count as read a second or two after they were written. Stop waiting for that after this
/// time, because a stack trace or line may never end.
const MAX_READ: Duration = Duration::from_secs(10);
/// Every watch keeps its files open.
const MAX_WATCHES: usize = 3;
const MAX_NOTICES: usize = 20;

/// What a call asks for.
pub struct Request {
    pub files: Vec<String>,
    pub config: Config,
    pub all: bool,
    pub wait: Duration,
    pub max_tokens: usize,
    pub json: bool,
}

/// The same logs and options are the same watch.
#[derive(PartialEq)]
struct Key {
    files: Vec<PathBuf>,
    similarity: f64,
    all: bool,
}

/// All watches, those that were asked for last at the end.
#[derive(Default)]
pub struct Watches(Mutex<Vec<(Key, Shared)>>);

type Shared = Arc<Mutex<Watch>>;

/// What the thread of a watch has found, and what the agent knows of it.
#[derive(Default)]
struct Watch {
    /// The number of lines and files at the start, when they have been read.
    start: Option<(usize, usize)>,
    /// When the agent last got an answer.
    checked: Option<Instant>,
    /// New kinds of errors, by [`NewPattern::kind`].
    kinds: BTreeMap<usize, Kind>,
    /// Known errors that became more frequent, and the agent doesn't know it.
    surges: Vec<NewPattern>,
    notices: Vec<String>,
    /// Lines that were added since the last answer.
    lines: u64,
    /// Everything that was in the logs at this time has been read.
    read_until: Option<Instant>,
    /// Why the thread has ended.
    error: Option<String>,
}

struct Kind {
    pattern: NewPattern,
    is_told: bool,
    /// Entries since the last answer.
    count: u64,
    /// The latest of them.
    file: Option<String>,
    line: usize,
}

impl Watches {
    /// What is new since the last call with the same logs. The first one starts the watch.
    pub async fn check(&self, request: Request, is_cancelled: impl Fn() -> bool) -> Result<String> {
        let called = Instant::now();
        let wait = request.wait.min(MAX_WAIT);
        let shared = self.get(&request)?;
        loop {
            if is_cancelled() {
                // Nobody gets the answer, so keep what is new for the next call.
                bail!("cancelled");
            }
            {
                // The thread has the only weak reference.
                let is_running = Arc::weak_count(&shared) > 0;
                let mut watch = lock(&shared);
                let waited = called.elapsed();
                let is_over = !is_running || watch.error.is_some();
                if is_over || watch.is_due(called, waited, wait) {
                    if is_over {
                        self.remove(&shared);
                    }
                    let problem = (watch.error.take())
                        .or_else(|| is_over.then(|| "internal error".to_string()));
                    if let Some(problem) = problem {
                        if !watch.has_news() {
                            bail!("{problem}");
                        }
                        watch.notices.push(format!(
                            "This watch has ended: {problem}. Another call starts a new one."
                        ));
                    }
                    if watch.checked.is_none() && self.end_oldest() {
                        watch.notices.push(format!(
                            "Ended the watch that was not asked for the longest, because there can be \
                             {MAX_WATCHES}."
                        ));
                    }
                    if watch.start.is_some() && !watch.is_read(called) && !is_over {
                        watch.notices.push(
                            "Not all of the latest lines have been read. Call again to be sure."
                                .to_string(),
                        );
                    }
                    return watch.answer(&request);
                }
            }
            tokio::time::sleep(PAUSE).await;
        }
    }

    /// The watch for this request, which may be a new one.
    fn get(&self, request: &Request) -> Result<Shared> {
        if request.files.is_empty() {
            bail!("files is empty; pass at least one path");
        }
        let mut files = Vec::new();
        for file in &request.files {
            if file == "-" {
                bail!("stdin is not available over MCP; pass a file path");
            }
            files.push(absolute(file).with_context(|| format!("reading {file}"))?);
        }
        files.sort();
        files.dedup();
        let key = Key {
            files,
            similarity: request.config.similarity,
            all: request.all,
        };
        let mut watches = lock(&self.0);
        if let Some(i) = watches.iter().position(|(k, _)| *k == key) {
            let (key, watch) = watches.remove(i);
            watches.push((key, watch.clone()));
            return Ok(watch);
        }
        let watch = Shared::default();
        let (weak, paths) = (Arc::downgrade(&watch), request.files.clone());
        let (config, all) = (request.config.clone(), request.all);
        thread::Builder::new()
            .name("watch".to_string())
            .spawn(move || {
                if let Err(e) = follow(&paths, config, all, &weak) {
                    if let Some(watch) = weak.upgrade() {
                        lock(&watch).error = Some(format!("{e:#}"));
                    }
                }
            })
            .context("starting the watch")?;
        watches.push((key, watch.clone()));
        Ok(watch)
    }

    fn remove(&self, watch: &Shared) {
        lock(&self.0).retain(|(_, w)| !Arc::ptr_eq(w, watch));
    }

    /// If there are too many, end the one that was not asked for the longest. Only a new watch that
    /// could read its logs is a reason for that, and not one with a wrong path.
    fn end_oldest(&self) -> bool {
        let mut watches = lock(&self.0);
        let is_full = watches.len() > MAX_WATCHES;
        if is_full {
            watches.remove(0);
        }
        is_full
    }
}

/// A thread that panicked says so itself, so what it left can still be read.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Follow the logs until nobody has the watch anymore.
fn follow(paths: &[String], config: Config, all: bool, watch: &Weak<Mutex<Watch>>) -> Result<()> {
    let mut logs = Follower::new(config, all, paths.len() > 1);
    for path in paths {
        logs.add_path(path.as_ref())
            .with_context(|| format!("reading {path}"))?;
    }
    logs.open_folders();
    let start = (logs.lines(), logs.files());
    let mut lines = 0;
    loop {
        // What was read before an error counts too.
        let polled = logs.poll();
        let patterns = logs.new_patterns();
        let Some(watch) = watch.upgrade() else {
            return Ok(());
        };
        {
            let mut watch = lock(&watch);
            watch.start = Some(start);
            watch.add(patterns);
            for repeat in logs.repeats() {
                if let Some(kind) = watch.kinds.get_mut(&repeat.kind) {
                    kind.count += repeat.count;
                    (kind.file, kind.line) = (repeat.file, repeat.line);
                }
            }
            watch.notices.extend(logs.notices());
            let old = watch.notices.len().saturating_sub(MAX_NOTICES);
            watch.notices.drain(..old);
            watch.lines += logs.added_lines() - lines;
            lines = logs.added_lines();
            watch.read_until = logs.read_until();
        }
        drop(watch);
        if !polled? {
            thread::sleep(INTERVAL);
        }
    }
}

impl Watch {
    fn add(&mut self, patterns: Vec<NewPattern>) {
        for pattern in patterns {
            if pattern.surge.is_some() {
                let is_same =
                    |p: &NewPattern| p.template == pattern.template && p.file == pattern.file;
                self.surges.retain(|p| !is_same(p));
                self.surges.push(pattern);
                continue;
            }
            let kind = Kind {
                is_told: false,
                count: 1,
                file: pattern.file.clone(),
                line: pattern.line,
                pattern,
            };
            self.kinds.insert(kind.pattern.kind, kind);
        }
    }

    fn has_news(&self) -> bool {
        !self.surges.is_empty() || self.kinds.values().any(|k| !k.is_told)
    }

    fn is_read(&self, until: Instant) -> bool {
        self.checked.is_none() || self.read_until.is_some_and(|at| at >= until)
    }

    /// Is it time to answer a call that came at `called`?
    fn is_due(&self, called: Instant, waited: Duration, wait: Duration) -> bool {
        if self.start.is_none() {
            return waited >= MAX_WAIT;
        }
        if waited >= wait.max(MAX_READ) {
            return true;
        }
        self.is_read(called) && (waited >= wait || self.has_news())
    }

    /// The answer for the agent, which then knows what is in it. What doesn't fit is left for the
    /// next one.
    fn answer(&mut self, request: &Request) -> Result<String> {
        let Some((lines, files)) = self.start else {
            return Ok(
                "Still reading what the logs already have. Call `watch` again with the \
                       same arguments."
                    .to_string(),
            );
        };
        let now = Instant::now();
        let last = self.checked.replace(now);
        let added = std::mem::take(&mut self.lines);
        let notices = std::mem::take(&mut self.notices);

        let mut budget = Budget {
            // For the first and last lines.
            left: request
                .max_tokens
                .saturating_sub(120 + tokens(&notices.concat())),
            is_empty: true,
        };
        // Errors first, then what only sounds like trouble. All are printed in order of time.
        let mut new: Vec<usize> = Vec::new();
        let mut surges = Vec::new();
        let mut omitted = 0;
        for flagged in [true, false] {
            for (i, kind) in &mut self.kinds {
                if kind.is_told || kind.pattern.flagged != flagged {
                    continue;
                }
                if budget.fits(&kind.render()) {
                    new.push(*i);
                } else {
                    omitted += 1;
                }
            }
            let (now, other): (Vec<_>, Vec<_>) =
                (self.surges.drain(..)).partition(|p| p.flagged == flagged);
            self.surges = other;
            for surge in now {
                if budget.fits(&surge.render()) {
                    surges.push(surge);
                } else {
                    omitted += 1;
                    self.surges.push(surge);
                }
            }
        }
        new.sort_unstable();
        let mut again: Vec<usize> = (self.kinds.iter())
            .filter(|(_, k)| k.is_told && k.count > 0)
            .map(|(i, _)| *i)
            .collect();
        again.sort_by_key(|i| std::cmp::Reverse(self.kinds[i].count));
        let all_again = again.len();
        again.retain(|i| budget.fits(&self.kinds[i].render()));
        omitted += all_again - again.len();

        let answer = if request.json {
            let items = |kinds: &[usize]| -> Vec<Value> {
                kinds.iter().map(|i| self.kinds[i].json()).collect()
            };
            serde_json::to_string_pretty(&json!({
                "started": last.is_none(),
                "seconds": last.map(|last| (now - last).as_secs()),
                "lines_added": added,
                "new": items(&new),
                "surges": surges,
                "again": items(&again),
                "omitted": omitted,
                "notes": notices,
            }))?
        } else {
            let mut out = match last {
                None => format!(
                    "Started watching {}. Errors that {} already had are not new.\n",
                    match files {
                        1 => format!("1 file with {} lines", group_digits(lines as u64)),
                        n => format!("{n} files with {} lines", group_digits(lines as u64)),
                    },
                    if files == 1 { "it" } else { "they" },
                ),
                Some(last) => format!(
                    "Since the last check {} s ago, {} added.\n",
                    (now - last).as_secs(),
                    match added {
                        0 => "no lines were".to_string(),
                        1 => "1 line was".to_string(),
                        n => format!("{} lines were", group_digits(n)),
                    }
                ),
            };
            for notice in &notices {
                let _ = writeln!(out, "{notice}");
            }
            let what = if request.all {
                "patterns"
            } else {
                "kinds of errors"
            };
            if !new.is_empty() {
                let _ = writeln!(out, "\nNew {what}:");
                new.iter()
                    .for_each(|i| out.push_str(&self.kinds[i].render()));
            } else if (last.is_some() || !request.wait.is_zero())
                && surges.is_empty()
                && omitted == 0
            {
                let _ = writeln!(out, "No new {what}.");
            }
            if !surges.is_empty() {
                out.push_str("\nKnown, but much more frequent now:\n");
                surges.iter().for_each(|p| out.push_str(&p.render()));
            }
            if !again.is_empty() {
                out.push_str("\nReported before, and written again since the last check:\n");
                (again.iter()).for_each(|i| out.push_str(&self.kinds[i].render()));
            }
            if omitted > 0 {
                let _ = writeln!(
                    out,
                    "\n{omitted} more did not fit max_tokens. Call `watch` again to get them."
                );
            }
            if last.is_none() {
                out.push_str("Call `watch` again with the same arguments to get what is new.\n");
            }
            out
        };
        for i in new.iter().chain(&again) {
            if let Some(kind) = self.kinds.get_mut(i) {
                (kind.is_told, kind.count) = (true, 0);
            }
        }
        Ok(answer)
    }
}

impl Kind {
    fn render(&self) -> String {
        let mut out = self.pattern.render();
        if self.is_told || self.count > 1 {
            let file = (self.file.as_ref())
                .filter(|_| self.file != self.pattern.file)
                .map_or(String::new(), |file| format!(" of {file}"));
            let since = if self.is_told { "again " } else { "" };
            let _ = writeln!(
                out,
                "      {since}{}x, last at line {}{file}",
                group_digits(self.count),
                group_digits(self.line as u64)
            );
        }
        out
    }

    fn json(&self) -> Value {
        let mut value = json!(self.pattern);
        value["count"] = self.count.into();
        value["last_line"] = self.line.into();
        if let Some(file) = &self.file {
            value["last_file"] = file.as_str().into();
        }
        value
    }
}

/// How much more fits in an answer.
struct Budget {
    left: usize,
    is_empty: bool,
}

impl Budget {
    /// The first one always fits, or later calls would never get further.
    fn fits(&mut self, text: &str) -> bool {
        let size = tokens(text);
        if size > self.left && !self.is_empty {
            return false;
        }
        self.left = self.left.saturating_sub(size);
        self.is_empty = false;
        true
    }
}

/// The same estimate as for summaries.
fn tokens(text: &str) -> usize {
    (text.chars().count() * 2).div_ceil(5)
}
