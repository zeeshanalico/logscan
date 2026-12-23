//! MCP server exposing `summarize` and `show` as tools over stdio.
//!
//! Stdout carries the protocol, so nothing else may be printed there.

use std::fs;

use anyhow::{bail, Context, Result};
use logscan_core::{
    normalize_id, parse_parallel, render_examples, render_text, summarize, Config, SummaryOptions,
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
    instead of reading or grepping a big log, then `show` with a pattern id to see raw lines.";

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
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ShowArgs {
    /// Path of the log file to read. Prefer an absolute path.
    file: String,
    /// Pattern id printed by `summarize`, e.g. 3fa2c91b.
    id: String,
    /// Number of example lines.
    #[serde(default = "default_count")]
    count: usize,
    /// Must match the value used with `summarize`.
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
            with an example line. Each pattern has an id to pass to `show`.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn summarize(
        &self,
        Parameters(args): Parameters<SummarizeArgs>,
    ) -> Result<String, String> {
        run_blocking(move || run_summarize(&args)).await
    }

    #[tool(
        description = "Show the first raw log lines that match one pattern id from `summarize`.",
        annotations(read_only_hint = true, open_world_hint = false)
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
    let text = read_log(&args.file)?;
    let summary = summarize(
        &parse_parallel(&text, &config),
        &SummaryOptions {
            max_tokens: args.max_tokens,
            ..Default::default()
        },
    );
    if args.json {
        return Ok(serde_json::to_string_pretty(&summary)?);
    }
    Ok(format!(
        "{}\nDrill down: call `show` with this file and a pattern id",
        render_text(&summary)
    ))
}

fn run_show(args: &ShowArgs) -> Result<String> {
    let config = Config {
        max_examples: args.count,
        ..config_with(args.similarity)?
    };
    let text = read_log(&args.file)?;
    let id = normalize_id(&args.id);
    let clusters = parse_parallel(&text, &config);
    let Some(cluster) = clusters.iter().find(|c| c.id() == id) else {
        bail!("no pattern with id {id}; call `summarize` to list ids");
    };
    Ok(render_examples(cluster))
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

fn read_log(path: &str) -> Result<String> {
    if path == "-" {
        bail!("stdin is not available over MCP; pass a file path");
    }
    // Reading a device or pipe could block forever or never end.
    let meta = fs::metadata(path).with_context(|| format!("reading {path}"))?;
    if !meta.is_file() {
        bail!("{path} is not a regular file");
    }
    let bytes = fs::read(path).with_context(|| format!("reading {path}"))?;
    // Logs sometimes contain invalid UTF-8; replace it instead of failing.
    Ok(String::from_utf8(bytes)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
}
