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
//! [`parse_reader`] reads a log of any size, without loading it into memory.
//!
//! [`summarize_with_times`] also reads the timestamps, and shows when each pattern was written.
//! [`compare`] uses them to find the patterns that are new or more common since a given time.

mod blocks;
mod compare;
mod decode;
pub mod drain;
mod fnv;
mod header;
mod json;
pub mod mask;
mod prefix;
mod sample;
mod stamp;
pub mod summary;
mod timeline;
mod trace;

pub use compare::{compare, examples_since, render_comparison, Change, Comparison, Period};
pub use decode::decode;
pub use drain::{parse, parse_parallel, parse_reader, Cluster, Config, Drain, WILDCARD};
pub use summary::{
    normalize_id, render_examples, render_text, summarize, summarize_with_times, LogTimes, Pattern,
    PatternTimes, Summary, SummaryOptions,
};
pub use timeline::{LogError, TimeError};

/// Compiles and runs the README example as a doc test.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
