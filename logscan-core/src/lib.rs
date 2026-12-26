//! # logscan-core
//!
//! Turns millions of log lines into a handful of *patterns* (templates) such as
//!
//! ```text
//! <ID>:<NUM>:<NUM> ERROR db query timeout after <NUM> on pool <ID>
//! ```
//!
//! Pipeline, for text that [`decode`] can make from the raw bytes of a file:
//! 1. [`mask`]: replace variable-looking tokens (numbers, IPs, hex ids) with placeholders.
//!    A line that is a JSON object, also after a prefix such as `web_1 |`, is first reduced to
//!    its level and message. A stack trace is reduced to its error, the cause and the line of code
//!    that caused it, so a crash is one entry.
//! 2. [`drain`]: group masked lines into templates with the Drain algorithm, ignoring the
//!    header (timestamp, host, process, ...) that most lines share,
//!    running independent chunks in parallel with rayon and merging the results.
//! 3. [`summary`]: pick the patterns that matter most and fit them into a token budget,
//!    so the output can be handed to an AI agent with a limited context window.
//!
//! [`parse_reader`] reads a log of any size, without loading it into memory. [`summarize_logs`]
//! does the same for several files or folders in [`Logs`], and says which file each pattern is
//! in.
//!
//! [`summarize_with_times`] also reads the timestamps, and shows when each pattern was written.
//! [`compare`] uses them to find the patterns that are new or more common since a given time.
//! [`trace_request`] lists all lines that have the id of one request, in order of time.
//!
//! [`Watcher`] gets a log while it is being written, and says when a new kind of error appears.
//! [`Follower`] does this for files and folders on disk.

mod blocks;
mod compare;
mod decode;
pub mod drain;
mod files;
mod filter;
mod fnv;
mod follow;
mod header;
mod json;
pub mod mask;
mod places;
mod prefix;
mod request;
mod sample;
mod stamp;
pub mod summary;
mod timeline;
mod trace;
mod watch;

pub use compare::{
    compare, examples_since, render_comparison, Change, Comparison, Period, SplitLogs,
};
pub use decode::decode;
pub use drain::{parse, parse_parallel, parse_reader, Cluster, Config, Drain, WILDCARD};
pub use files::Logs;
pub use filter::{Filter, Level};
pub use follow::Follower;
pub use places::{FileCount, FileLines, Files, PatternFiles};
pub use request::{render_request, trace_request, OtherId, Request, RequestEntry};
pub use summary::{
    examples, group_digits, normalize_id, render_examples, render_text, summarize, summarize_logs,
    summarize_with_times, LogTimes, ParsedLogs, Pattern, PatternTimes, Shown, Summary,
    SummaryOptions,
};
pub use timeline::{LogError, TimeError};
pub use watch::{NewPattern, Repeat, Surge, WatchGroup, Watcher};

/// Compiles and runs the README example as a doc test.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
