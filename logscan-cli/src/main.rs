use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use clap::error::ErrorKind as ArgsError;
use clap::{CommandFactory, Parser, Subcommand};
use logscan_core::{
    compare, decode, normalize_id, parse, render_comparison, render_request, render_text,
    summarize, summarize_logs, summarize_with_times, trace_request, Config, Filter, Level,
    ParsedLogs, SplitLogs, Summary, SummaryOptions,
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
/// How many lines of a pattern `show` prints if it is not told.
const DEFAULT_SHOW_LINES: usize = 5;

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

/// Which lines are read. The same for every command that groups lines.
#[derive(clap::Args, Clone, Default)]
struct Filters {
    /// Read only lines that contain this text. Give it several times for one of several texts
    #[arg(long, value_name = "TEXT")]
    grep: Vec<String>,
    /// Leave out lines that contain this text. It can be given several times
    #[arg(long, value_name = "TEXT")]
    exclude: Vec<String>,
    /// Read only lines that look like errors, or like errors or warnings
    #[arg(long, value_enum, value_name = "LEVEL")]
    level: Option<LevelArg>,
    /// Read only lines from this time on, written like the time of `diff --since`
    #[arg(long, value_name = "TIME")]
    from: Option<String>,
    /// Read only lines before this time
    #[arg(long, value_name = "TIME")]
    until: Option<String>,
}

#[derive(clap::ValueEnum, Clone, Copy)]
enum LevelArg {
    #[value(alias = "warn")]
    Warning,
    Error,
}

impl Filters {
    fn filter(&self) -> Filter {
        Filter {
            grep: self.grep.clone(),
            exclude: self.exclude.clone(),
            level: self.level.map(|level| match level {
                LevelArg::Warning => Level::Warning,
                LevelArg::Error => Level::Error,
            }),
            from: self.from.clone(),
            until: self.until.clone(),
        }
    }

    /// The options that give these filters to another command, each with a space before it.
    fn in_command(&self) -> String {
        let mut options = String::new();
        let mut add = |name: &str, value: &str| {
            options.push_str(&format!(" --{name} {}", quote::for_shell(value)));
        };
        self.grep.iter().for_each(|text| add("grep", text));
        self.exclude.iter().for_each(|text| add("exclude", text));
        match self.level {
            Some(LevelArg::Warning) => add("level", "warning"),
            Some(LevelArg::Error) => add("level", "error"),
            None => {}
        }
        self.from.iter().for_each(|time| add("from", time));
        self.until.iter().for_each(|time| add("until", time));
        options
    }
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
        #[command(flatten)]
        filters: Filters,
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
        #[command(flatten)]
        filters: Filters,
    },
    /// Show raw example lines for one pattern id printed by `summarize` or `diff`
    Show {
        /// Log files to read, plain or gzip, or folders of them ("-" for stdin)
        #[arg(required = true, value_name = "FILE")]
        files: Vec<PathBuf>,
        /// Pattern id, e.g. 3fa2c91b
        id: String,
        /// Number of example lines
        #[arg(short = 'n', long, default_value_t = DEFAULT_SHOW_LINES)]
        count: usize,
        /// Show only lines since this time, written like for `diff`
        #[arg(long, value_name = "TIME")]
        since: Option<String>,
        /// Go on after this place, which an earlier `show` printed: a line number, or file:line
        #[arg(long, value_name = "PLACE")]
        after: Option<String>,
        /// Must match the value used with `summarize` or `diff`
        #[arg(long, default_value_t = 0.5)]
        similarity: f64,
        #[command(flatten)]
        filters: Filters,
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
    let cli = Cli::try_parse().unwrap_or_else(|error| {
        if error.kind() == ArgsError::MissingRequiredArgument {
            if let Some(message) = missing_id() {
                eprint!("{message}");
                std::process::exit(2);
            }
        }
        error.exit()
    });
    match cli.command {
        Command::Summarize {
            files,
            max_tokens,
            json,
            times,
            similarity,
            sequential,
            stats,
            filters,
        } => {
            let config = config_with(similarity, filters.filter())?;
            if sequential && (filters.from.is_some() || filters.until.is_some()) {
                bail!("--sequential doesn't read the times, so it can't be used with --from or --until");
            }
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
                    "{}\nDrill down: {}{}\n",
                    render_text(&summary),
                    show_command(&files),
                    filters.in_command()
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
            filters,
        } => {
            let config = config_with(similarity, filters.filter())?;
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
                    "{}\nDrill down: {} --since {}{}\n",
                    render_comparison(&comparison),
                    show_command(&files),
                    quote::for_shell(&since),
                    filters.in_command()
                ))?;
            }
        }
        Command::Show {
            files,
            id,
            count,
            since,
            after,
            similarity,
            filters,
        } => {
            // One line more than is shown tells whether the pattern has more.
            let config = Config {
                max_examples: count.saturating_add(1),
                examples_after: after.clone(),
                ..config_with(similarity, filters.filter())?
            };
            let logs = input::open(&files)?;
            let id = normalize_id(&id);
            let shown = match &since {
                Some(since) => SplitLogs::read(logs, since, &config)
                    .with_context(|| format!("comparing {}", describe(&files)))?
                    .examples(&id, count),
                None => ParsedLogs::read(logs, &config)
                    .with_context(|| format!("reading {}", describe(&files)))?
                    .examples(&id, count),
            };
            let Some(shown) = shown else {
                bail!(
                    "no pattern with id {id}; run `logscan summarize` with the same files to list ids"
                );
            };
            print_out(&shown.text)?;
            // Not on stdout, where only the lines are, for the program that they are piped to.
            if shown.lines == 0 && after.is_some() {
                eprintln!("The pattern has no lines after that place.");
            }
            if let Some(next) = shown.next {
                let options = filters.in_command();
                let shown = (count, since.as_deref(), options.as_str());
                eprintln!("{}", more_lines(&files, &id, shown, &next));
            }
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
        } => watch::run(
            &files,
            config_with(similarity, Filter::default())?,
            all,
            json,
        )?,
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

/// The error for `logscan show app.log`, or `None` if something else is wrong. The id comes last,
/// so clap reads a single argument as the id and says that the files are missing.
fn missing_id() -> Option<String> {
    let mut command = Cli::command().ignore_errors(true);
    let matches = command.try_get_matches_from_mut(std::env::args_os()).ok()?;
    let (name, given) = matches.subcommand()?;
    let kind = match name {
        "show" => "pattern",
        "trace" => "request",
        _ => return None,
    };
    let id = given.try_get_one::<String>("id").ok()??;
    if !matches!(given.try_contains_id("files"), Ok(false)) {
        return None;
    }
    let problem = if Path::new(id).exists() {
        format!("the {kind} id is missing after {id}")
    } else {
        format!("no log file is given before the {kind} id {id}")
    };
    let usage = command.find_subcommand_mut(name)?.render_usage();
    Some(format!(
        "error: {problem}\n\n{usage}\n\nFor more information, try '--help'.\n"
    ))
}

/// How to see the lines of a pattern after those that were shown.
fn more_lines(
    files: &[PathBuf],
    id: &str,
    (count, since, filters): (usize, Option<&str>, &str),
    next: &str,
) -> String {
    let next = quote::for_shell(next);
    // It has ended by now.
    if files.iter().any(|file| file.as_os_str() == "-") {
        return format!("More lines: save the log to a file, then add --after {next}");
    }
    let mut command = format!("logscan show {} {id}", in_command(files));
    if count != DEFAULT_SHOW_LINES {
        command.push_str(&format!(" -n {count}"));
    }
    if let Some(since) = since {
        command.push_str(&format!(" --since {}", quote::for_shell(since)));
    }
    format!("More lines: {command}{filters} --after {next}")
}

/// The command that shows the lines of a pattern in these logs.
fn show_command(files: &[PathBuf]) -> String {
    // It has ended by now.
    if files.iter().any(|file| file.as_os_str() == "-") {
        return "save the log to a file, then run: logscan show <file> <id>".into();
    }
    format!("logscan show {} <id>", in_command(files))
}

/// The files as arguments of a suggested command.
fn in_command(files: &[PathBuf]) -> String {
    let quoted: Vec<String> = files
        .iter()
        .map(|file| quote::for_shell(&not_an_option(file).to_string_lossy()))
        .collect();
    let arguments = quoted.join(" ");
    // The shell may have turned `*.log` into hundreds of names.
    if files.len() > 1 && arguments.len() > MAX_COMMAND_CHARS {
        return "<the same files>".into();
    }
    arguments
}

/// A file name that starts with `-` would be read as an option, so it gets `./` in front.
fn not_an_option(file: &Path) -> PathBuf {
    if file.is_relative() && file.as_os_str().as_encoded_bytes().starts_with(b"-") {
        return Path::new(".").join(file);
    }
    file.to_path_buf()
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

fn config_with(similarity: f64, filter: Filter) -> Result<Config> {
    if !(0.0..=1.0).contains(&similarity) {
        bail!("--similarity must be between 0.0 and 1.0");
    }
    Ok(Config {
        similarity,
        filter,
        ..Config::default()
    })
}
