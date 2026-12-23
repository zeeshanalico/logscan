use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use logscan_core::{parse, parse_parallel, render_text, summarize, Config, SummaryOptions};

mod generate;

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
        #[arg(long, default_value_t = 2_000)]
        max_tokens: usize,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
        /// How similar lines must be to share a pattern (0.0-1.0)
        #[arg(long, default_value_t = 0.5)]
        similarity: f64,
        /// Use one thread instead of all cores (for comparison)
        #[arg(long)]
        sequential: bool,
        /// Print timing information to stderr
        #[arg(long)]
        stats: bool,
    },
    /// Show raw example lines for one pattern id printed by `summarize`
    Show {
        /// Log file to read ("-" for stdin)
        file: PathBuf,
        /// Pattern id, e.g. 3fa2c91b
        id: String,
        /// Number of example lines
        #[arg(short = 'n', long, default_value_t = 5)]
        count: usize,
        /// Must match the value used with `summarize`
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
            similarity,
            sequential,
            stats,
        } => {
            let text = read_input(&file)?;
            let config = config_with(similarity)?;

            let start = Instant::now();
            let clusters = if sequential {
                parse(&text, &config)
            } else {
                parse_parallel(&text, &config)
            };
            let elapsed = start.elapsed();

            let summary = summarize(
                &clusters,
                &SummaryOptions {
                    max_tokens,
                    ..Default::default()
                },
            );
            if json {
                println!("{}", serde_json::to_string_pretty(&summary)?);
            } else {
                print!("{}", render_text(&summary));
                println!("\nDrill down: logscan show {} <id>", file.display());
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
        Command::Show {
            file,
            id,
            count,
            similarity,
        } => {
            let text = read_input(&file)?;
            let config = Config {
                max_examples: count,
                ..config_with(similarity)?
            };
            let id = id
                .trim_matches(|c: char| c == '[' || c == ']')
                .to_ascii_lowercase();
            let clusters = parse_parallel(&text, &config);
            let Some(c) = clusters.iter().find(|c| c.id() == id) else {
                bail!("no pattern with id {id}; run `logscan summarize` to list ids");
            };
            println!("[{}] {}x  {}", id, c.count, c.template_string());
            println!("first seen at line {}\n", c.first_line);
            for ex in &c.examples {
                println!("  {ex}");
            }
        }
        Command::Generate { out, lines, seed } => {
            generate::write_sample(&out, lines, seed)
                .with_context(|| format!("writing {}", out.display()))?;
            eprintln!("wrote {lines} lines to {}", out.display());
        }
    }
    Ok(())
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
    // Logs sometimes contain invalid UTF-8; replace it instead of failing.
    Ok(String::from_utf8(bytes)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
}
