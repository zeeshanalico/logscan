//! MCP server exposing `summarize`, `diff`, `show`, `trace` and `watch` as tools over stdio.
//!
//! Stdout carries the protocol, so nothing else may be printed there.

mod cache;
mod watch;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use logscan_core::{
    normalize_id, render_comparison, render_request, render_text, summarize_with_times,
    trace_request, Config, Filter, Level, Logs, SummaryOptions,
};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{Implementation, ServerCapabilities, ServerConfig};
use rmcp::service::RequestContext;
use rmcp::{
    tool, tool_handler, tool_router, transport::stdio, RoleServer, ServerHandler, ServiceExt,
};
use schemars::JsonSchema;

use crate::cache::{Cache, SHOW_LINES};
use serde::{Deserialize, Deserializer};
use watch::{Request, Watches};

/// The filters of a tool call, which are the same arguments in each tool that has them.
macro_rules! filter_of {
    ($args:expr) => {
        filter(
            &$args.grep,
            &$args.exclude,
            $args.level.as_deref(),
            &$args.from,
            &$args.until,
        )
    };
}

// The static Linux downloads use musl, whose own allocator is very slow when many threads allocate.
#[cfg(target_env = "musl")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

const INSTRUCTIONS: &str = "Compress large log files into a few patterns. Call `summarize` first \
    instead of reading or grepping a big log, then `show` with a pattern id to see raw lines. If \
    something broke after a known time, such as a deploy, call `diff` to see what changed. To \
    see what happened to one request, call `trace` with its id. To find out if a \
    change you are about to make causes errors, call `watch` before it and again after it.";

/// `show` returns at most this many lines, however many are asked for. A pattern can have
/// millions, and a tool result of that size is of no use to an agent.
const MAX_SHOW_LINES: usize = 200;

const USAGE: &str = "MCP server that lets AI agents summarize huge logs with logscan.

Usage: logscan-mcp [OPTIONS]

It takes no arguments. An MCP client starts it and talks to it over stdin and stdout, so there
is nothing to type here. Add it to a client as a stdio server with the command `logscan-mcp`.

Options:
  -h, --help     Print help
  -V, --version  Print version
";

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SummarizeArgs {
    /// Paths of the log files to read, plain or gzip, or of folders of them. They are read as one
    /// log. Prefer absolute paths.
    #[serde(alias = "file", deserialize_with = "one_or_many")]
    files: Vec<String>,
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
    /// Read only lines that contain this text, or one of several. Upper and lower case differ.
    #[serde(default, deserialize_with = "one_or_many")]
    grep: Vec<String>,
    /// Leave out lines that contain this text, or one of several.
    #[serde(default, deserialize_with = "one_or_many")]
    exclude: Vec<String>,
    /// Read only lines that look like errors ("error"), or like errors or warnings ("warning").
    #[serde(default)]
    level: Option<String>,
    /// Read only lines from this time on, written like `since` of `diff`.
    #[serde(default)]
    from: Option<String>,
    /// Read only lines before this time.
    #[serde(default)]
    until: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DiffArgs {
    /// Paths of the log files to read, plain or gzip, or of folders of them. They are read as one
    /// log. Prefer absolute paths.
    #[serde(alias = "file", deserialize_with = "one_or_many")]
    files: Vec<String>,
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
    /// Read only lines that contain this text, or one of several. Upper and lower case differ.
    #[serde(default, deserialize_with = "one_or_many")]
    grep: Vec<String>,
    /// Leave out lines that contain this text, or one of several.
    #[serde(default, deserialize_with = "one_or_many")]
    exclude: Vec<String>,
    /// Read only lines that look like errors ("error"), or like errors or warnings ("warning").
    #[serde(default)]
    level: Option<String>,
    /// Read only lines from this time on, written like `since` of `diff`.
    #[serde(default)]
    from: Option<String>,
    /// Read only lines before this time.
    #[serde(default)]
    until: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ShowArgs {
    /// The same files or folders as for `summarize` or `diff`, or the ids can differ.
    #[serde(alias = "file", deserialize_with = "one_or_many")]
    files: Vec<String>,
    /// Pattern id printed by `summarize` or `diff`, e.g. 3fa2c91b.
    id: String,
    /// Number of example lines, at most 200. A stack trace counts as one.
    #[serde(default = "default_count")]
    count: usize,
    /// Show only lines since this time, written like for `diff`.
    #[serde(default)]
    since: Option<String>,
    /// Show the lines after this place, to go on where an earlier `show` ended. Copy it from
    /// what that call said, with the same files, `since` and `similarity`.
    #[serde(default)]
    after: Option<String>,
    /// Must match the value used with `summarize` or `diff`.
    #[serde(default = "default_similarity")]
    similarity: f64,
    /// The filters below must be the same as for `summarize` or `diff`, or the ids can differ.
    /// Read only lines that contain this text, or one of several.
    #[serde(default, deserialize_with = "one_or_many")]
    grep: Vec<String>,
    /// Leave out lines that contain this text, or one of several.
    #[serde(default, deserialize_with = "one_or_many")]
    exclude: Vec<String>,
    /// Read only lines that look like errors ("error"), or like errors or warnings ("warning").
    #[serde(default)]
    level: Option<String>,
    /// Read only lines from this time on, written like `since` of `diff`.
    #[serde(default)]
    from: Option<String>,
    /// Read only lines before this time.
    #[serde(default)]
    until: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct TraceArgs {
    /// Paths of the log files to read, plain or gzip, or of folders of them. Pass the logs of all
    /// services that the request may have reached. Prefer absolute paths.
    #[serde(alias = "file", deserialize_with = "one_or_many")]
    files: Vec<String>,
    /// The whole id of the request as the logs have it: a request id, trace id, correlation id or
    /// any other text that only its lines have.
    id: String,
    /// Leave out lines that only have another id of the request, such as the trace id that some of
    /// its lines show next to the request id.
    #[serde(default)]
    only: bool,
    /// Approximate maximum size of the result, in LLM tokens.
    #[serde(default = "default_max_tokens")]
    max_tokens: usize,
    /// Return JSON instead of text. JSON is larger than max_tokens suggests.
    #[serde(default)]
    json: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WatchArgs {
    /// Paths of log files that are being written, or of folders of them. In folders, logs that
    /// appear later are watched too. Prefer absolute paths, and pass the same ones in every call.
    #[serde(alias = "file", deserialize_with = "one_or_many")]
    files: Vec<String>,
    /// Wait up to this many seconds for a new error, and return as soon as there is one. At most
    /// 45. With 0, return what is new so far.
    #[serde(default)]
    wait: u64,
    /// Return every new pattern, and not only those that look like errors or trouble.
    #[serde(default)]
    all: bool,
    /// Approximate maximum size of the result, in LLM tokens. The next call returns what did not
    /// fit.
    #[serde(default = "default_max_tokens")]
    max_tokens: usize,
    /// How similar lines must be to share a pattern (0.0-1.0).
    #[serde(default = "default_similarity")]
    similarity: f64,
    /// Return JSON instead of text. JSON is larger than max_tokens suggests.
    #[serde(default)]
    json: bool,
}

/// Accepts a single path too. It was the only way before logscan could read several files, and
/// agents write it anyway.
fn one_or_many<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged, expecting = "expected a text or a list of texts")]
    enum Paths {
        One(String),
        Many(Vec<String>),
    }
    Ok(match Paths::deserialize(deserializer)? {
        Paths::One(path) => vec![path],
        Paths::Many(paths) => paths,
    })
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

#[derive(Default)]
struct LogscanServer {
    watches: Watches,
    /// What `summarize`, `diff` and `show` read last, so that the next of them is fast.
    cache: Arc<Cache>,
}

#[tool_router]
impl LogscanServer {
    #[tool(
        description = "Group every line of one or more log files, or of all logs in a folder, into \
            patterns and return a summary that fits a token budget: the most frequent patterns, \
            plus rare ones (error-like first) with an example line. A crash with its stack trace \
            is one pattern, with the line of code that caused it. With several files, it says \
            which file each pattern is in. Each pattern has an id to pass to `show`.",
        annotations(
            title = "Summarize log files",
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn summarize(
        &self,
        Parameters(args): Parameters<SummarizeArgs>,
    ) -> Result<String, String> {
        let cache = self.cache.clone();
        run_blocking(move || run_summarize(&cache, &args)).await
    }

    #[tool(
        description = "Compare log files before and after a time, such as a deploy or the start \
            of an incident. Returns the patterns that are new or clearly more common since then, \
            errors first, with an example line. Patterns of a file that starts at that time or later \
            are listed apart, as ones with no history. The logs need timestamps.",
        annotations(
            title = "Compare logs before and after a time",
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn diff(&self, Parameters(args): Parameters<DiffArgs>) -> Result<String, String> {
        let cache = self.cache.clone();
        run_blocking(move || run_diff(&cache, &args)).await
    }

    #[tool(
        description = "Show the first raw log lines, or whole stack traces, that match one pattern id \
            from `summarize` or `diff`: 5 of them, or `count`, which can be at most 200. With \
            `since`, they are the first ones since that time. If the pattern has more lines, the \
            result ends with the value of `after` that returns the next ones.",
        annotations(
            title = "Show the lines of a pattern",
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn show(&self, Parameters(args): Parameters<ShowArgs>) -> Result<String, String> {
        let cache = self.cache.clone();
        run_blocking(move || run_show(&cache, &args)).await
    }

    #[tool(
        description = "Show everything that happened to one request: all log lines that have its \
            id, in order of time and across files, with the time since the first one. If those \
            lines name a trace id or another id of the request, lines with that one are included. \
            Errors are marked, and a stack trace is one entry. To find an id, call `show` on an \
            error.",
        annotations(
            title = "Follow one request",
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn trace(&self, Parameters(args): Parameters<TraceArgs>) -> Result<String, String> {
        run_blocking(move || run_trace(&args)).await
    }

    #[tool(
        description = "Watch logs while they are being written. The first call starts watching and \
            returns at once: call it before a deploy, a restart or a test. Every later call with the \
            same arguments returns the kinds of errors that are new since the previous one, each \
            with an example line and its count. It also lists known errors that suddenly became \
            much more frequent, and errors it reported before that were written again, so you \
            can check if a fix worked. Errors from before the first call are not new: use `diff` or \
            `summarize` for those.",
        annotations(
            title = "Watch logs for new errors",
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn watch(
        &self,
        Parameters(args): Parameters<WatchArgs>,
        context: RequestContext<RoleServer>,
    ) -> Result<String, String> {
        self.run_watch(args, || context.ct.is_cancelled())
            .await
            .map_err(|e| format!("{e:#}"))
    }
}

impl LogscanServer {
    async fn run_watch(&self, args: WatchArgs, is_cancelled: impl Fn() -> bool) -> Result<String> {
        let request = Request {
            config: config_with(args.similarity, Filter::default())?,
            files: args.files,
            all: args.all,
            wait: Duration::from_secs(args.wait),
            max_tokens: args.max_tokens,
            json: args.json,
        };
        self.watches.check(request, is_cancelled).await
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
    // Checked before the server starts, which would wait for a client that is not there.
    if let Some(argument) = std::env::args_os().nth(1) {
        match argument.to_str() {
            Some("--version" | "-V") => {
                println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
            }
            Some("--help" | "-h") => print!("{USAGE}"),
            _ => {
                let argument = argument.to_string_lossy();
                eprintln!(
                    "error: unexpected argument '{argument}'. logscan-mcp takes none.\n\n\
                     For more information, try '--help'."
                );
                std::process::exit(2);
            }
        }
        return Ok(());
    }

    LogscanServer::default()
        .serve(stdio())
        .await?
        .waiting()
        .await?;
    // The client is gone, and rmcp has waited five seconds for answers that were nearly done. No
    // one waits for what is still being parsed. Returning would wait until those threads are
    // done, which can take minutes. They only read files.
    std::process::exit(0)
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

fn run_summarize(cache: &Cache, args: &SummarizeArgs) -> Result<String> {
    let config = config_with(args.similarity, filter_of!(args)?)?;
    let logs = open_logs(&args.files)?;
    let opts = SummaryOptions {
        max_tokens: args.max_tokens,
        ..Default::default()
    };
    let reading = || format!("reading {}", describe(&args.files));
    let summary = if args.times {
        summarize_with_times(logs, &config, &opts).with_context(reading)?
    } else {
        let parsed = cache.whole(&args.files, logs, &config, SHOW_LINES);
        parsed.with_context(reading)?.summarize(&opts)
    };
    if args.json {
        return Ok(serde_json::to_string_pretty(&summary)?);
    }
    Ok(format!(
        "{}\nDrill down: call `show` with {}{} a pattern id{}",
        with_parameter_names(&render_text(&summary)),
        these(&args.files),
        if config.filter.is_empty() {
            " and"
        } else {
            ","
        },
        same_as(None, &config.filter)
    ))
}

fn run_diff(cache: &Cache, args: &DiffArgs) -> Result<String> {
    let config = config_with(args.similarity, filter_of!(args)?)?;
    let logs = open_logs(&args.files)?;
    let opts = SummaryOptions {
        max_tokens: args.max_tokens,
        ..Default::default()
    };
    let comparison = cache
        .split(&args.files, logs, &args.since, &config, SHOW_LINES)
        .with_context(|| format!("comparing {}", describe(&args.files)))?
        .compare(&opts);
    if args.json {
        return Ok(serde_json::to_string_pretty(&comparison)?);
    }
    Ok(format!(
        "{}\nDrill down: call `show` with {}, a pattern id{}",
        with_parameter_names(&render_comparison(&comparison)),
        these(&args.files),
        same_as(Some("since"), &config.filter)
    ))
}

fn run_show(cache: &Cache, args: &ShowArgs) -> Result<String> {
    let config = Config {
        examples_after: args.after.clone(),
        ..config_with(args.similarity, filter_of!(args)?)?
    };
    let count = args.count.min(MAX_SHOW_LINES);
    let logs = open_logs(&args.files)?;
    let id = normalize_id(&args.id);
    let shown = match &args.since {
        Some(since) => cache
            .split(&args.files, logs, since, &config, count)
            .with_context(|| format!("comparing {}", describe(&args.files)))?
            .examples(&id, count),
        None => cache
            .whole(&args.files, logs, &config, count)
            .with_context(|| format!("reading {}", describe(&args.files)))?
            .examples(&id, count),
    };
    let shown = shown.with_context(|| {
        format!("no pattern with id {id}; call `summarize` with the same files to list ids")
    })?;
    let mut text = shown.text;
    if shown.lines == 0 && args.after.is_some() {
        text.push_str("(The pattern has no lines after that place.)\n");
    }
    if let Some(next) = shown.next {
        let limit = if args.count > MAX_SHOW_LINES {
            format!("`count` can be at most {MAX_SHOW_LINES}. ")
        } else {
            String::new()
        };
        text.push_str(&format!(
            "\n({limit}The pattern has more lines after these. To see them, call `show` again \
             with `after` set to {next:?}.)\n"
        ));
    }
    Ok(text)
}

fn run_trace(args: &TraceArgs) -> Result<String> {
    let request = trace_request(
        open_logs(&args.files)?,
        &args.id,
        !args.only,
        args.max_tokens,
    )
    .with_context(|| format!("searching {}", describe(&args.files)))?;
    if args.json {
        return Ok(serde_json::to_string_pretty(&request)?);
    }
    Ok(with_parameter_names(&render_request(&request)))
}

/// The text is written for the command line, where the budget is an option.
fn with_parameter_names(text: &str) -> String {
    text.replace(
        "to fit the token budget; raise --max-tokens",
        "to fit the token budget; raise max_tokens",
    )
}

fn config_with(similarity: f64, filter: Filter) -> Result<Config> {
    if !(0.0..=1.0).contains(&similarity) {
        bail!("similarity must be between 0.0 and 1.0");
    }
    Ok(Config {
        similarity,
        filter,
        ..Config::default()
    })
}

fn filter(
    grep: &[String],
    exclude: &[String],
    level: Option<&str>,
    from: &Option<String>,
    until: &Option<String>,
) -> Result<Filter> {
    let level = match level.map(str::trim) {
        None | Some("") => None,
        Some("warning" | "warn") => Some(Level::Warning),
        Some("error") => Some(Level::Error),
        Some(other) => bail!("level must be `warning` or `error`, not {other:?}"),
    };
    // An agent may pass an empty text for a filter that it doesn't want.
    let texts = |texts: &[String]| texts.iter().filter(|t| !t.is_empty()).cloned().collect();
    let time = |time: &Option<String>| time.clone().filter(|time| !time.trim().is_empty());
    Ok(Filter {
        grep: texts(grep),
        exclude: texts(exclude),
        level,
        from: time(from),
        until: time(until),
    })
}

/// The names of the arguments that a `show` must repeat, after `first` if that is one.
fn same_as(first: Option<&str>, filter: &Filter) -> String {
    let set = [
        (!filter.grep.is_empty(), "grep"),
        (!filter.exclude.is_empty(), "exclude"),
        (filter.level.is_some(), "level"),
        (filter.from.is_some(), "from"),
        (filter.until.is_some(), "until"),
    ];
    let names: Vec<String> = (first.into_iter())
        .chain(set.iter().filter(|(set, _)| *set).map(|(_, name)| *name))
        .map(|name| format!("`{name}`"))
        .collect();
    match names.split_last() {
        None => String::new(),
        Some((only, [])) => format!(" and the same {only}"),
        Some((last, rest)) => format!(" and the same {} and {last}", rest.join(", ")),
    }
}

fn open_logs(paths: &[String]) -> Result<Logs<'static>> {
    if paths.is_empty() {
        bail!("files is empty; pass at least one path");
    }
    let mut logs = Logs::default();
    for path in paths {
        if path == "-" {
            bail!("stdin is not available over MCP; pass a file path");
        }
        logs.add_path(path)
            .with_context(|| format!("reading {path}"))?;
    }
    Ok(logs)
}

/// The logs in an error message, which names the file itself if there are several.
fn describe(paths: &[String]) -> &str {
    match paths {
        [path] => path,
        _ => "the logs",
    }
}

fn these(paths: &[String]) -> &'static str {
    match paths {
        [_] => "this path",
        _ => "the same files",
    }
}
