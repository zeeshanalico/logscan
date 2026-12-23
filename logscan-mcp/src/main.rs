//! MCP server exposing `summarize`, `diff` and `show` as tools over stdio.
//!
//! Stdout carries the protocol, so nothing else may be printed there.

use std::fs::{self, File};

use anyhow::{bail, Context, Result};
use logscan_core::{
    compare, examples_since, normalize_id, parse_reader, render_comparison, render_examples,
    render_text, summarize, summarize_with_times, Config, SummaryOptions,
};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{Implementation, ServerCapabilities, ServerConfig};
use rmcp::{tool, tool_handler, tool_router, transport::stdio, ServerHandler, ServiceExt};
use schemars::JsonSchema;
use serde::Deserialize;

// The static Linux downloads use musl, whose own allocator is very slow when many threads allocate.
#[cfg(target_env = "musl")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

const INSTRUCTIONS: &str = "Compress large log files into a few patterns. Call `summarize` first \
    instead of reading or grepping a big log, then `show` with a pattern id to see raw lines. If \
    something broke after a known time, such as a deploy, call `diff` to see what changed.";

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SummarizeArgs {
    /// Path of the log file to read. Prefer an absolute path.
    file: String,
    /// Approximate maximum size of the summary, in LLM tokens.
    #[serde(default = "default_max_tokens")]
    max_tokens: usize,
    /// How similar lines must be to share a pattern (0.0-1.0).
    #[serde(default = "default_similarity")]
    similarity: f64,
    /// Return JSON instead of text. JSON is larger than max_tokens suggests.
    #[serde(default)]
    json: bool,
    /// Read the timestamps, and show when each pattern first and last appeared and its number of
    /// lines over time. Use it to see when a problem started or stopped.
    #[serde(default)]
    times: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DiffArgs {
    /// Path of the log file to read. Prefer an absolute path.
    file: String,
    /// The time to compare before and after, e.g. "2026-12-04 15:10", "Dec 4 15:10" or "15:10".
    /// Without a zone such as Z or +02:00, it is read in the log's own time zone, which may
    /// differ from the user's.
    since: String,
    /// Approximate maximum size of the result, in LLM tokens.
    #[serde(default = "default_max_tokens")]
    max_tokens: usize,
    /// How similar lines must be to share a pattern (0.0-1.0).
    #[serde(default = "default_similarity")]
    similarity: f64,
    /// Return JSON instead of text. JSON is larger than max_tokens suggests.
    #[serde(default)]
    json: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ShowArgs {
    /// Path of the log file to read. Prefer an absolute path.
    file: String,
    /// Pattern id printed by `summarize` or `diff`, e.g. 3fa2c91b.
    id: String,
    /// Number of example lines.
    #[serde(default = "default_count")]
    count: usize,
    /// Show only lines since this time, written like for `diff`.
    #[serde(default)]
    since: Option<String>,
    /// Must match the value used with `summarize` or `diff`.
    #[serde(default = "default_similarity")]
    similarity: f64,
}

fn default_max_tokens() -> usize {
    SummaryOptions::default().max_tokens
}

fn default_similarity() -> f64 {
    Config::default().similarity
}

fn default_count() -> usize {
    5
}

struct LogscanServer;

#[tool_router]
impl LogscanServer {
    #[tool(
        description = "Group every line of a log file into patterns and return a summary that \
            fits a token budget: the most frequent patterns, plus rare ones (error-like first) \
            with an example line. A crash with its stack trace is one pattern, with the line of \
            code that caused it. Each pattern has an id to pass to `show`.",
        annotations(
            title = "Summarize a log file",
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn summarize(
        &self,
        Parameters(args): Parameters<SummarizeArgs>,
    ) -> Result<String, String> {
        run_blocking(move || run_summarize(&args)).await
    }

    #[tool(
        description = "Compare a log file before and after a time, such as a deploy or the start \
            of an incident. Returns the patterns that are new or clearly more common since then, \
            errors first, with an example line. The log needs timestamps.",
        annotations(
            title = "Compare a log before and after a time",
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn diff(&self, Parameters(args): Parameters<DiffArgs>) -> Result<String, String> {
        run_blocking(move || run_diff(&args)).await
    }

    #[tool(
        description = "Show the first raw log lines, or whole stack traces, that match one pattern id \
            from `summarize` or `diff`.",
        annotations(
            title = "Show the lines of a pattern",
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn show(&self, Parameters(args): Parameters<ShowArgs>) -> Result<String, String> {
        run_blocking(move || run_show(&args)).await
    }
}

#[tool_handler]
impl ServerHandler for LogscanServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                env!("CARGO_PKG_NAME"),
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(INSTRUCTIONS)
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    LogscanServer.serve(stdio()).await?.waiting().await?;
    Ok(())
}

/// Parsing is CPU-heavy, so keep it off the thread that serves the protocol.
/// An `Err` becomes a tool error that the agent can read and react to.
async fn run_blocking(
    f: impl FnOnce() -> Result<String> + Send + 'static,
) -> Result<String, String> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| format!("internal error: {e}"))?
        .map_err(|e| format!("{e:#}"))
}

fn run_summarize(args: &SummarizeArgs) -> Result<String> {
    let config = config_with(args.similarity)?;
    let log = open_log(&args.file)?;
    let opts = SummaryOptions {
        max_tokens: args.max_tokens,
        ..Default::default()
    };
    let reading = || format!("reading {}", args.file);
    let summary = if args.times {
        summarize_with_times(log, &config, &opts).with_context(reading)?
    } else {
        summarize(&parse_reader(log, &config).with_context(reading)?, &opts)
    };
    if args.json {
        return Ok(serde_json::to_string_pretty(&summary)?);
    }
    Ok(format!(
        "{}\nDrill down: call `show` with this file and a pattern id",
        render_text(&summary)
    ))
}

fn run_diff(args: &DiffArgs) -> Result<String> {
    let config = config_with(args.similarity)?;
    let log = open_log(&args.file)?;
    let opts = SummaryOptions {
        max_tokens: args.max_tokens,
        ..Default::default()
    };
    let comparison = compare(log, &args.since, &config, &opts)
        .with_context(|| format!("comparing {}", args.file))?;
    if args.json {
        return Ok(serde_json::to_string_pretty(&comparison)?);
    }
    Ok(format!(
        "{}\nDrill down: call `show` with this file, a pattern id and the same `since`",
        render_comparison(&comparison)
    ))
}

fn run_show(args: &ShowArgs) -> Result<String> {
    let config = Config {
        max_examples: args.count,
        ..config_with(args.similarity)?
    };
    let log = open_log(&args.file)?;
    let id = normalize_id(&args.id);
    let examples = match &args.since {
        Some(since) => examples_since(log, &id, since, &config)
            .with_context(|| format!("comparing {}", args.file))?,
        None => parse_reader(log, &config)
            .with_context(|| format!("reading {}", args.file))?
            .iter()
            .find(|c| c.id() == id)
            .map(render_examples),
    };
    examples.with_context(|| format!("no pattern with id {id}; call `summarize` to list ids"))
}

fn config_with(similarity: f64) -> Result<Config> {
    if !(0.0..=1.0).contains(&similarity) {
        bail!("similarity must be between 0.0 and 1.0");
    }
    Ok(Config {
        similarity,
        ..Config::default()
    })
}

fn open_log(path: &str) -> Result<File> {
    if path == "-" {
        bail!("stdin is not available over MCP; pass a file path");
    }
    // Reading a device or pipe could block forever or never end.
    let meta = fs::metadata(path).with_context(|| format!("reading {path}"))?;
    if !meta.is_file() {
        bail!("{path} is not a regular file");
    }
    File::open(path).with_context(|| format!("reading {path}"))
}
