use std::io::{self, ErrorKind, Read, Write};
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use logscan_core::{
    compare, decode, examples, examples_since, normalize_id, parse, render_comparison,
    render_request, render_text, summarize, summarize_logs, summarize_with_times, trace_request,
    Config, Summary, SummaryOptions,
};

mod generate;
mod input;
mod quote;
mod watch;

// The static Linux downloads use musl, whose own allocator is very slow when many threads allocate.
#[cfg(target_env = "musl")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// Leave out the names of several files in a suggested command if they are longer than this.
const MAX_COMMAND_CHARS: usize = 200;

#[derive(Parser)]
#[command(
    name = "logscan",
    version,
    about = "Compress huge logs into a few patterns that humans and AI agents can read"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Group a log into patterns and print a summary that fits a token budget
    Summarize {
        /// Log files to read, plain or gzip, or folders of them ("-" for stdin)
        #[arg(required = true, value_name = "FILE")]
        files: Vec<PathBuf>,
        /// Approximate maximum size of the output, in LLM tokens
        #[arg(long, default_value_t = SummaryOptions::default().max_tokens)]
        max_tokens: usize,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
        /// Read the timestamps, and show when each pattern was written and how often
        #[arg(long)]
        times: bool,
        /// How similar lines must be to share a pattern (0.0-1.0)
        #[arg(long, default_value_t = 0.5)]
        similarity: f64,
        /// Use one thread and load the whole log, a single file, into memory (for comparison)
        #[arg(long, conflicts_with = "times")]
        sequential: bool,
        /// Print timing information to stderr
        #[arg(long)]
        stats: bool,
    },
    /// Find the patterns that are new or more common since a time, such as a deploy
    Diff {
        /// Log files to read, plain or gzip, or folders of them ("-" for stdin)
        #[arg(required = true, value_name = "FILE")]
        files: Vec<PathBuf>,
        /// The time, in the log's own time zone, e.g. "2026-12-04 15:10", "Dec 4 15:10" or 15:10
        #[arg(long, value_name = "TIME")]
        since: String,
        /// Approximate maximum size of the output, in LLM tokens
        #[arg(long, default_value_t = SummaryOptions::default().max_tokens)]
        max_tokens: usize,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
        /// How similar lines must be to share a pattern (0.0-1.0)
        #[arg(long, default_value_t = 0.5)]
        similarity: f64,
    },
    /// Show raw example lines for one pattern id printed by `summarize` or `diff`
    Show {
        /// Log files to read, plain or gzip, or folders of them ("-" for stdin)
        #[arg(required = true, value_name = "FILE")]
        files: Vec<PathBuf>,
        /// Pattern id, e.g. 3fa2c91b
        id: String,
        /// Number of example lines
        #[arg(short = 'n', long, default_value_t = 5)]
        count: usize,
        /// Show only lines since this time, written like for `diff`
        #[arg(long, value_name = "TIME")]
        since: Option<String>,
        /// Must match the value used with `summarize` or `diff`
        #[arg(long, default_value_t = 0.5)]
        similarity: f64,
    },
    /// Show everything that happened to one request, in order of time and across files
    Trace {
        /// Log files to read, plain or gzip, or folders of them ("-" for stdin)
        #[arg(required = true, value_name = "FILE")]
        files: Vec<PathBuf>,
        /// Id of the request as the logs have it, e.g. 4bf92f3577b34da6
        id: String,
        /// Don't include lines that only have another id of the request, such as its trace id
        #[arg(long)]
        only: bool,
        /// Approximate maximum size of the output, in LLM tokens
        #[arg(long, default_value_t = SummaryOptions::default().max_tokens)]
        max_tokens: usize,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// Wait for new lines in logs, and print each new kind of error once, and known ones that surge
    Watch {
        /// Log files that are being written, or folders of them ("-" for stdin)
        #[arg(required = true, value_name = "FILE")]
        files: Vec<PathBuf>,
        /// Print every new pattern, not only those that look like errors or trouble
        #[arg(long)]
        all: bool,
        /// Print a JSON object per line instead of text
        #[arg(long)]
        json: bool,
        /// How similar lines must be to share a pattern (0.0-1.0)
        #[arg(long, default_value_t = 0.5)]
        similarity: f64,
    },
    /// Write a synthetic log with a hidden incident (for demos and benchmarks)
    Generate {
        /// Output file
        out: PathBuf,
        /// Number of lines
        #[arg(long, default_value_t = 1_000_000)]
        lines: usize,
        /// Random seed (same seed = same file)
        #[arg(long, default_value_t = 42)]
        seed: u64,
    },
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Summarize {
            files,
            max_tokens,
            json,
            times,
            similarity,
            sequential,
            stats,
        } => {
            let config = config_with(similarity)?;
            let logs = input::open(&files)?;
            let opts = SummaryOptions {
                max_tokens,
                ..Default::default()
            };

            let start = Instant::now();
            let reading = || format!("reading {}", describe(&files));
            let summary = if times {
                summarize_with_times(logs, &config, &opts)
                    .with_context(|| format!("reading the times in {}", describe(&files)))?
            } else if sequential {
                let Some(mut log) = logs.into_single() else {
                    bail!("--sequential reads only a single file");
                };
                let mut bytes = Vec::new();
                log.read_to_end(&mut bytes).with_context(reading)?;
                let total_bytes = bytes.len() as u64;
                Summary {
                    total_bytes,
                    ..summarize(&parse(&decode(bytes), &config), &opts)
                }
            } else {
                summarize_logs(logs, &config, &opts).with_context(reading)?
            };
            let elapsed = start.elapsed();

            if json {
                print_out(&format!("{}\n", serde_json::to_string_pretty(&summary)?))?;
            } else {
                print_out(&format!(
                    "{}\nDrill down: logscan show {} <id>\n",
                    render_text(&summary),
                    in_command(&files)
                ))?;
            }
            if stats {
                let mb = summary.total_bytes as f64 / 1_048_576.0;
                eprintln!(
                    "parsed {:.1} MB ({} lines, {} mode) in {:.2?} = {:.0} MB/s",
                    mb,
                    summary.total_lines,
                    if sequential { "sequential" } else { "parallel" },
                    elapsed,
                    mb / elapsed.as_secs_f64()
                );
            }
        }
        Command::Diff {
            files,
            since,
            max_tokens,
            json,
            similarity,
        } => {
            let config = config_with(similarity)?;
            let logs = input::open(&files)?;
            let opts = SummaryOptions {
                max_tokens,
                ..Default::default()
            };
            let comparison = compare(logs, &since, &config, &opts)
                .with_context(|| format!("comparing {}", describe(&files)))?;
            if json {
                print_out(&format!("{}\n", serde_json::to_string_pretty(&comparison)?))?;
            } else {
                print_out(&format!(
                    "{}\nDrill down: logscan show {} <id> --since {}\n",
                    render_comparison(&comparison),
                    in_command(&files),
                    quote::for_shell(&since)
                ))?;
            }
        }
        Command::Show {
            files,
            id,
            count,
            since,
            similarity,
        } => {
            let config = Config {
                max_examples: count,
                ..config_with(similarity)?
            };
            let logs = input::open(&files)?;
            let id = normalize_id(&id);
            let examples = match since {
                Some(since) => examples_since(logs, &id, &since, &config)
                    .with_context(|| format!("comparing {}", describe(&files)))?,
                None => examples(logs, &id, &config)
                    .with_context(|| format!("reading {}", describe(&files)))?,
            };
            let Some(examples) = examples else {
                bail!(
                    "no pattern with id {id}; run `logscan summarize` with the same files to list ids"
                );
            };
            print_out(&examples)?;
        }
        Command::Trace {
            files,
            id,
            only,
            max_tokens,
            json,
        } => {
            let request = trace_request(input::open(&files)?, &id, !only, max_tokens)
                .with_context(|| format!("searching {}", describe(&files)))?;
            if json {
                print_out(&format!("{}\n", serde_json::to_string_pretty(&request)?))?;
            } else {
                print_out(&render_request(&request))?;
            }
        }
        Command::Watch {
            files,
            all,
            json,
            similarity,
        } => watch::run(&files, config_with(similarity)?, all, json)?,
        Command::Generate { out, lines, seed } => {
            generate::write_sample(&out, lines, seed)
                .with_context(|| format!("writing {}", out.display()))?;
            eprintln!("wrote {lines} lines to {}", out.display());
        }
    }
    Ok(())
}

/// The logs in an error message, which names the file itself if there are several.
fn describe(files: &[PathBuf]) -> String {
    match files {
        [file] => file.display().to_string(),
        _ => "the logs".into(),
    }
}

/// The files as arguments of a suggested command.
fn in_command(files: &[PathBuf]) -> String {
    let quoted: Vec<String> = files
        .iter()
        .map(|file| quote::for_shell(&file.to_string_lossy()))
        .collect();
    let arguments = quoted.join(" ");
    // The shell may have turned `*.log` into hundreds of names.
    if files.len() > 1 && arguments.len() > MAX_COMMAND_CHARS {
        return "<the same files>".into();
    }
    arguments
}

/// Like `print!`, but without its panic when the reader has closed the pipe, as `head` does once
/// it has enough. That is not an error, so the rest of the output is dropped.
fn print_out(text: &str) -> Result<()> {
    let mut out = io::stdout().lock();
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        Err(e) if e.kind() == ErrorKind::BrokenPipe => Ok(()),
        result => result.context("writing the output"),
    }
}

fn config_with(similarity: f64) -> Result<Config> {
    if !(0.0..=1.0).contains(&similarity) {
        bail!("--similarity must be between 0.0 and 1.0");
    }
    Ok(Config {
        similarity,
        ..Config::default()
    })
}
