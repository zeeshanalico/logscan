use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use logscan_core::{
    compare, decode, examples_since, normalize_id, parse, parse_parallel, render_comparison,
    render_examples, render_text, summarize, summarize_with_times, Config, SummaryOptions,
};

mod generate;
mod quote;

// The static Linux downloads use musl, whose own allocator is very slow when many threads allocate.
#[cfg(target_env = "musl")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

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
        /// Log file to read ("-" for stdin)
        file: PathBuf,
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
        /// Use one thread instead of all cores (for comparison)
        #[arg(long, conflicts_with = "times")]
        sequential: bool,
        /// Print timing information to stderr
        #[arg(long)]
        stats: bool,
    },
    /// Find the patterns that are new or more common since a time, such as a deploy
    Diff {
        /// Log file to read ("-" for stdin)
        file: PathBuf,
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
        /// Log file to read ("-" for stdin)
        file: PathBuf,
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
            file,
            max_tokens,
            json,
            times,
            similarity,
            sequential,
            stats,
        } => {
            let text = read_input(&file)?;
            let config = config_with(similarity)?;

            let opts = SummaryOptions {
                max_tokens,
                ..Default::default()
            };

            let start = Instant::now();
            let summary = if times {
                summarize_with_times(&text, &config, &opts)
                    .with_context(|| format!("reading the times in {}", file.display()))?
            } else if sequential {
                summarize(&parse(&text, &config), &opts)
            } else {
                summarize(&parse_parallel(&text, &config), &opts)
            };
            let elapsed = start.elapsed();

            if json {
                print_out(&format!("{}\n", serde_json::to_string_pretty(&summary)?))?;
            } else {
                print_out(&format!(
                    "{}\nDrill down: logscan show {} <id>\n",
                    render_text(&summary),
                    quote::for_shell(&file.to_string_lossy())
                ))?;
            }
            if stats {
                let mb = text.len() as f64 / 1_048_576.0;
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
            file,
            since,
            max_tokens,
            json,
            similarity,
        } => {
            let text = read_input(&file)?;
            let opts = SummaryOptions {
                max_tokens,
                ..Default::default()
            };
            let comparison = compare(&text, &since, &config_with(similarity)?, &opts)
                .with_context(|| format!("comparing {}", file.display()))?;
            if json {
                print_out(&format!("{}\n", serde_json::to_string_pretty(&comparison)?))?;
            } else {
                print_out(&format!(
                    "{}\nDrill down: logscan show {} <id> --since {}\n",
                    render_comparison(&comparison),
                    quote::for_shell(&file.to_string_lossy()),
                    quote::for_shell(&since)
                ))?;
            }
        }
        Command::Show {
            file,
            id,
            count,
            since,
            similarity,
        } => {
            let text = read_input(&file)?;
            let config = Config {
                max_examples: count,
                ..config_with(similarity)?
            };
            let id = normalize_id(&id);
            let examples = match since {
                Some(since) => examples_since(&text, &id, &since, &config)
                    .with_context(|| format!("comparing {}", file.display()))?,
                None => parse_parallel(&text, &config)
                    .iter()
                    .find(|c| c.id() == id)
                    .map(render_examples),
            };
            let Some(examples) = examples else {
                bail!("no pattern with id {id}; run `logscan summarize` to list ids");
            };
            print_out(&examples)?;
        }
        Command::Generate { out, lines, seed } => {
            generate::write_sample(&out, lines, seed)
                .with_context(|| format!("writing {}", out.display()))?;
            eprintln!("wrote {lines} lines to {}", out.display());
        }
    }
    Ok(())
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

fn read_input(path: &Path) -> Result<String> {
    let bytes = if path.as_os_str() == "-" {
        let mut buf = Vec::new();
        io::stdin().read_to_end(&mut buf).context("reading stdin")?;
        buf
    } else {
        fs::read(path).with_context(|| format!("reading {}", path.display()))?
    };
    Ok(decode(bytes))
}
