# logscan

[![logscan-cli on crates.io](https://img.shields.io/crates/v/logscan-cli?label=crates.io%20logscan-cli)](https://crates.io/crates/logscan-cli)
[![logscan-mcp on crates.io](https://img.shields.io/crates/v/logscan-mcp?label=crates.io%20logscan-mcp)](https://crates.io/crates/logscan-mcp)
[![logscan-core on crates.io](https://img.shields.io/crates/v/logscan-core?label=crates.io%20logscan-core)](https://crates.io/crates/logscan-core)
[![logscan-mcp on npm](https://img.shields.io/npm/v/logscan-mcp?label=npm%20logscan-mcp)](https://www.npmjs.com/package/logscan-mcp)

**Compress huge logs into a few patterns that humans and AI agents can actually read.**

A production log can have millions of lines. An AI coding agent can read only a few thousand
tokens of it, so today it greps for "error", sees a slice, and guesses. `logscan` groups every
line into a *pattern*, then prints a summary that fits a token budget, puts rare lines that look
like errors first, and tells you how many patterns it left out.

```text
$ logscan summarize app.log
1,000,000 lines -> 9 patterns (showing 9, ~511 tokens)

Most frequent:
  [0f488a6d]     694,832x  69.5%  <ID>:<NUM>:<NUM> INFO http GET /api/users/<NUM> <NUM> <NUM>
  ...

Rare (possible anomalies):
  ...
  [fd02fdbe]           3x  first at line 609,836  !! <ID>:<NUM>:<NUM> FATAL worker panic: index out of range at src/handler.rs:<NUM>
      e.g. 2026-12-04T15:11:08.845Z FATAL worker panic: index out of range at src/handler.rs:88
```

**[Read the user guide](docs/guide/README.md)** to analyze a large log file, find errors in a real one,
reduce log tokens for Claude or ChatGPT, connect an AI agent, or look up an option.

## Install

[Download it](docs/guide/install.md) for Windows, macOS or Linux, or build it with Cargo:

```bash
cargo install logscan-cli   # installs the `logscan` command
cargo install logscan-mcp   # optional: the MCP server for AI agents
```

With Node.js 18 or newer, an AI agent can start the server from npm, with nothing to install first:

```bash
claude mcp add logscan -- npx -y logscan-mcp   # Claude Code
```

| Package | What it is |
|---|---|
| [`logscan-cli`](https://crates.io/crates/logscan-cli) on crates.io | The `logscan` command |
| [`logscan-mcp`](https://crates.io/crates/logscan-mcp) on crates.io | The MCP server, built with Cargo |
| [`logscan-mcp`](https://www.npmjs.com/package/logscan-mcp) on npm | The same MCP server, ready-made for Windows, macOS and Linux |
| [`logscan-core`](https://crates.io/crates/logscan-core) on crates.io | The library, to use logscan in your own Rust program |

## Claude Code plugin

The easiest way to use logscan with Claude Code. You don't need Rust:

```bash
claude plugin marketplace add zeeshanalico/logscan
claude plugin install logscan@logscan
```

Then start a new session and ask *"why did my app crash?"*. The plugin connects the server described
[below](#use-it-from-an-ai-agent-mcp) and tells Claude when to use it.
[More about the plugin](plugins/logscan/README.md).

## Quick start

To build from a clone of this repository instead:

```bash
cargo build --release
./target/release/logscan generate app.log --lines 1000000   # synthetic log with a hidden incident
./target/release/logscan summarize app.log --stats
./target/release/logscan summarize app.log --json            # structured output for tools/agents
./target/release/logscan show app.log <id> -n 10             # drill into one pattern
./target/release/logscan diff app.log --since 15:10          # what is new or more common since 15:10
./target/release/logscan summarize app.log --level error --from 15:10 --until 15:20   # only some lines
./target/release/logscan summarize /var/log/nginx            # all logs in a folder, also .gz, as one summary
./target/release/logscan trace logs/ <request id>            # what happened to one request, across files
./target/release/logscan watch app.log                       # new kinds of errors, while the log is written
```

## Use it from an AI agent (MCP)

`logscan-mcp` is a [Model Context Protocol](https://modelcontextprotocol.io) server that talks
over stdio, so an agent can call `summarize`, `diff`, `show`, `trace` and `watch` itself instead of grepping.
The quickest way to add it is [with `npx`](#install). To build it from a clone of this repository instead:

```bash
cargo build --release -p logscan-mcp
claude mcp add logscan -- "$PWD/target/release/logscan-mcp"   # Claude Code
```

Most other MCP clients take a JSON entry like this:

```json
{
  "mcpServers": {
    "logscan": { "command": "/absolute/path/to/logscan-mcp" }
  }
}
```

Or run it in Docker. The container only sees what you mount, so mount the log folder read-only at the
same path:

```bash
docker build -t logscan-mcp .
claude mcp add logscan -- docker run -i --rm -v /var/log:/var/log:ro logscan-mcp
```

Then ask, for example, *"Summarize /var/log/app.log and show me the rare errors."*

| Tool | Arguments (default) |
|---|---|
| `summarize` | `files`, `max_tokens` (3400), `similarity` (0.5), `json` (false), `times` (false), `grep`, `exclude`, `level`, `from`, `until` (none) |
| `diff` | `files`, `since`, `max_tokens` (3400), `similarity` (0.5), `json` (false), `grep`, `exclude`, `level`, `from`, `until` (none) |
| `show` | `files`, `id`, `count` (5, at most 200), `since` (none), `after` (none), `similarity` (0.5), `grep`, `exclude`, `level`, `from`, `until` (none) |
| `trace` | `files`, `id`, `only` (false), `max_tokens` (3400), `json` (false) |
| `watch` | `files`, `wait` (0 seconds), `all` (false), `max_tokens` (3400), `similarity` (0.5), `json` (false) |

Arguments mean the same as in the CLI, and pattern ids work in both. `files` takes files,
also gzip ones, and folders of logs. It can't have `-`, because stdin carries the protocol. Prefer absolute paths:
relative ones resolve against the directory the client started the server in. The server only reads
files, but it can read any file your user account can.

## How it works

```
raw lines ──► mask ──► Drain (per chunk, in parallel) ──► merge ──► token-budgeted summary
```

1. **Masking** ([`mask.rs`](logscan-core/src/mask.rs)): variable parts become placeholders:
   `/api/users/8812` → `/api/users/<NUM>`, `ip=10.0.4.17:8443` → `ip=<IP>:<NUM>`.
   Tokens without digits aren't copied. Color codes are left out, and a row without spaces, such as
   CSV, is split at its commas.
   A line that is a JSON object, also after a prefix such as `web_1 |`, is first reduced to its level and message
   ([`json.rs`](logscan-core/src/json.rs)), see [JSON logs](#json-logs).
   A stack trace of Java, Python, Node or Rust becomes one entry: its error, the root cause and the line of
   your code that caused it ([`trace.rs`](logscan-core/src/trace.rs)), see
   [why an app crashed](docs/guide/find-why-an-app-crashed.md).
2. **Template mining** ([`drain.rs`](logscan-core/src/drain.rs)): an implementation of
   [Drain](https://jiemingzhu.github.io/pub/pjhe_icws2017.pdf). Lines are bucketed by token
   count and leading tokens, then join the most similar template; differing positions become `<*>`.
   The header that most lines start with, such as `Dec 10 06:55:46 web sshd[24200]:`, is found
   automatically ([`header.rs`](logscan-core/src/header.rs)) and ignored when comparing lines, so
   it can't make unrelated messages look alike. Hosts, threads and programs in it may vary. Lines with
   an error-like word never share a pattern with lines without one, and messages that differ in one
   plain word, such as `VM Started` and `VM Paused`, only do if there are many variants.
3. **Parallelism**: Drain is sequential by nature. `parse_parallel` runs an independent Drain on
   each 50k-line chunk with **rayon**, then merges the chunk templates (with their counts) through
   one final Drain. `--sequential` does the same on one core, so both give the same patterns and ids.
   Only a few chunks are in memory at a time ([`blocks.rs`](logscan-core/src/blocks.rs)), so the log
   can be larger than memory.
4. **Token budget** ([`summary.rs`](logscan-core/src/summary.rs)): up to 40% of the budget goes
   to the most frequent patterns, the rest to patterns that look like errors, then to ones that sound
   like trouble (`cannot open`, `timed out`) and then to other rare ones, with an example line. If the
   log has more patterns than fit, long lines are cut shorter, and a common error or a rare line that
   doesn't sound like trouble can be left out.

## What changed since a deploy

`logscan diff app.log --since 15:10` compares the log before and after a time and lists the patterns that
are new or clearly more common, errors first. `summarize --times` shows when each pattern was written and
its lines over time. [The guide](docs/guide/what-changed-since-a-deploy.md) has examples and the timestamp
formats that are read.

Timestamps are read only for these two options, `show --since` and `trace`
([`stamp.rs`](logscan-core/src/stamp.rs), [`timeline.rs`](logscan-core/src/timeline.rs)). Each pattern
then counts its lines per slot of time while the log is parsed, so ids are the same as in a plain summary
([`compare.rs`](logscan-core/src/compare.rs)).

## Several files

`logscan summarize logs/` reads all logs in a folder, also rotated `.gz` ones, and says which file each
pattern is in. [The guide](docs/guide/analyze-several-log-files.md) has an example.

- **Files with the same header share patterns.** The header is found for each file, and files whose headers
  match, or differ only in a word such as the host, are merged in one Drain ([`header.rs`](logscan-core/src/header.rs)).
- **gzip is unpacked in memory**, and again in every pass if the logs are larger than 128 MB together, but never to disk ([`files.rs`](logscan-core/src/files.rs)).
- **The oldest file is read first**, going by the timestamps in a sample of each. Every command does this, so
  that ids are the same in all of them ([`timeline.rs`](logscan-core/src/timeline.rs)).

## Follow one request

`logscan trace logs/ <id>` lists every line that has the id of a request, in order of time and across files,
with the time since the first one. [The guide](docs/guide/follow-a-request.md) has an example.

- **Other ids of the request are followed once.** If a line has the given id and also a `trace_id`, lines with
  that trace id are included, because a service may log only one of them ([`request.rs`](logscan-core/src/request.rs)).
- **Files are put on one timeline**, the same as for `diff`.

## Watch a live log

`logscan watch app.log`, or `docker logs -f app 2>&1 | logscan watch -`, prints each new kind of error once, when it
first appears. It can watch several files and folders. [The guide](docs/guide/watch-a-live-log.md) has an example.

- **What the file already has is not new.** It is read in parallel, and new lines are then added to the same
  Drain ([`watch.rs`](logscan-core/src/watch.rs)).
- **Lines wait for a second**, so that a stack trace is complete before it is reported.
- **Several logs are read separately**, each with its own header, but an error is new only if none of them has it.
  Files are known by their identity on disk, so log rotation doesn't make old lines new.
- **A known error that surges is printed too**: at least 10 entries in the last minute, and 5 times as many as in an
  average minute before. The average is known from the start if the file has timestamps.
- **AI agents have it as the `watch` tool.** The server follows the logs in the background, and each call returns
  the errors that are new since the last one, and reported ones that were written again
  ([`follow.rs`](logscan-core/src/follow.rs), [`logscan-mcp/src/watch.rs`](logscan-mcp/src/watch.rs)).
- **The first 10,000 entries of a small log are grouped again** each time their number doubles, because its
  header is not certain before that.

## JSON logs

JSON lines are detected automatically, line by line, so mixed files work too. They are grouped by
level and message, whatever the spacing or field order:

```text
{"time": "2026-12-04T14:02:11Z", "level": "info", "msg": "job 7 done"}      ->  info job <NUM> done
{"level": "info", "msg": "request done", "error": "connection reset"}       ->  info+error request done error=connection reset
```

- The usual field names of common loggers are recognised (`level`, `severity`, `msg`, `message`,
  `event`, ...), and so are pino's numeric levels and JSON wrapped in Docker's `log` field.
- `+error` marks a line that looks like an error although its level doesn't say so. Such lines never
  share a pattern with healthy ones.
- Other fields are left out of the pattern. Example lines are always printed raw, so `show` still
  has them.
- Lines without a message are grouped by all their fields.
- A prefix that `docker logs -t`, `docker compose logs`, `kubectl logs --prefix`, Kubernetes or syslog
  put in front of the JSON is left out of the pattern too ([`prefix.rs`](logscan-core/src/prefix.rs)).
- Any other line that isn't one complete JSON object is read as text, such as
  `ERROR payment failed {"order": 7}`, where the words in front are the message.

## Design decisions

- **Wildcards count as matches** during similarity scoring, so the merge step can fold chunk
  templates that already contain `<*>` into each other.
- **Stable pattern ids** use FNV-1a rather than `std`'s `DefaultHasher`, whose output can change
  between Rust versions. The id from `summarize` must still work in a later `show`.
- **Invalid UTF-8** is replaced rather than rejected, because real logs contain binary junk.
- **Times are read as the log wrote them.** A log that doesn't state its time zone is never converted, and
  a time without a zone means the log's own clock, so a command gives the same result on every machine.
- **UTF-16** is recognized by its byte order mark, because Windows PowerShell 5.1 writes it for `>`, and
  without one by the zero bytes between Latin letters. A carriage return alone also ends a line.
- **A bucket holds at most 256 templates.** Lines that are like none of them share one catch-all
  pattern after that. Without the limit, a log whose lines are all different takes quadratic time.
- **An error word must start a word**, so `failover` is not one, and neither is a count of zero such as
  `errors=0`. Levels such as `ERR`, `CRIT` and `SEVERE` count too ([`summary.rs`](logscan-core/src/summary.rs)).

- **The server keeps the patterns, not the log.** After `summarize` or `diff`, a `show` of the same files
  answers without reading them again, unless a file's size or time of change is different
  ([`cache.rs`](logscan-mcp/src/cache.rs)).
- **The log is read more than once** instead of being kept in memory: first a sample of its lines to find
  the header they share, then the lines themselves. `diff` and `--times` also need to know when the log
  starts and ends before they can count. Piped input over 64 MB goes to a temporary file, so that it
  gives the same result as a file.

## Benchmarks

| Input | Sequential | Parallel | Speedup |
|---|---|---|---|
| 1M lines, 64.7 MiB (synthetic) | 1,065 ms (61 MiB/s) | 430 ms (150 MiB/s) | 2.5x |

logscan 0.4.0, median of 40 runs per mode, alternating between the two. Individual runs ranged from 1,030 to 1,530 ms
sequential and from 311 to 454 ms parallel. Times include reading the file, which was already in the system's
cache, but not printing the summary.

**Machine:** cloud VM with 4 vCPUs (Intel Xeon @ 2.10GHz) and 15 GiB RAM, Ubuntu 24.04, Rust 1.97.0.

**Commands:**

```bash
cargo build --release
./target/release/logscan generate app.log --lines 1000000
./target/release/logscan summarize app.log --stats --sequential   # one thread, repeated 40 times
./target/release/logscan summarize app.log --stats                # all cores, repeated 40 times
```

There is also a criterion benchmark on a different 500k-line input: `cargo bench -p logscan-core`.

## Roadmap

- [x] `logscan-mcp`: MCP server (`rmcp`) exposing `summarize` / `show` as tools for AI agents
- [x] `diff --since <time>`: patterns that are new or spiking after a deploy
- [x] Timestamp parsing and per-pattern rate over time
- [x] Streaming for multi-GB files
- [x] Several files, folders and `.gz` in one summary
- [x] `trace <id>`: everything that happened to one request, across files
- [x] `watch`: new kinds of errors in a log that is still being written
- [x] Auto-detect JSON logs and group by level and message
- [x] GitHub Actions CI: fmt, clippy, test

## Layout

```
logscan-core/   library: masking, Drain, summaries (+ criterion benches)
logscan-cli/    the `logscan` binary
logscan-mcp/    the `logscan-mcp` binary: MCP server for AI agents
plugins/        the Claude Code plugin, listed in .claude-plugin/marketplace.json
mcpb/           packs the server builds into the file that the plugin downloads
npm/            packs the server builds into the `logscan-mcp` npm package
docs/guide/     user guide
site/           builds the website from docs/guide and site/pages
benchmarks/     measures accuracy on the Loghub sample logs
```
