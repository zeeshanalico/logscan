---
title: logscan options and commands
order: 7
---
# logscan options reference

logscan has three commands: `summarize` groups a log into patterns, `show` prints the real lines behind one pattern, and `generate` writes a sample log. This page explains every option in version 0.1.1.

## logscan summarize

`logscan summarize [OPTIONS] <FILE>`

`<FILE>` is the log to read. Use `-` to read from a pipe.

| Option | Default | What it does |
|---|---|---|
| `--max-tokens <N>` | 2000 | Approximate size of the summary. Raise it if the output says that patterns were omitted |
| `--similarity <0.0-1.0>` | 0.5 | How alike lines must be to share a pattern. See [below](#choosing-a-similarity) |
| `--json` | off | Print JSON for scripts and other tools |
| `--stats` | off | Also print the time taken, to stderr |
| `--sequential` | off | Use one CPU core. Only useful for comparing speed |

## logscan show

`logscan show [OPTIONS] <FILE> <ID>`

`<ID>` is a pattern id from `summarize`, with or without the brackets.

| Option | Default | What it does |
|---|---|---|
| `-n`, `--count <N>` | 5 | How many lines to print, starting from the first match in the file |
| `--similarity <0.0-1.0>` | 0.5 | Must be the same value you used with `summarize` |

## logscan generate

`logscan generate [OPTIONS] <OUT>`

This writes a made-up web service log with a hidden incident, for demos and tests. It overwrites `<OUT>` if that file exists.

| Option | Default | What it does |
|---|---|---|
| `--lines <N>` | 1000000 | Number of lines |
| `--seed <N>` | 42 | The same seed always writes the same file |

## Choosing a similarity

logscan first replaces numbers and ids, then finds the prefix that more than half of the lines share, such as a date, server name and process. It ignores that prefix and compares only the rest.

Two lines can share a pattern only if they have the same number of words and start with the same two words after the prefix. If many different words appear in one of those places, such as user names, that place doesn't have to match. `--similarity` is the share of the words after the prefix that must match.

The default suits most logs.

| Value | When to use it |
|---|---|
| 0.5 | The default. Start here |
| 0.7 | An important pattern has several `<*>` in a row, so different messages may be merged |
| 1.0 | Nothing may be merged except numbers and ids. Expect many more patterns |

This is how many patterns four real 2,000-line logs from [Loghub](https://github.com/logpai/loghub) give:

| Log | 0.5 | 0.7 | 0.9 |
|---|---|---|---|
| OpenSSH | 24 | 25 | 128 |
| Apache errors | 12 | 12 | 12 |
| ZooKeeper | 62 | 63 | 73 |
| Hadoop | 98 | 121 | 136 |

[Find errors in a real log](find-errors-in-a-log.md#3-know-what-a-summary-can-hide) shows an example of raising it.

## JSON output

`logscan summarize app.log --json` prints one object:

| Field | Meaning |
|---|---|
| `total_lines` | Lines read, not counting blank ones |
| `total_patterns` | Patterns found |
| `frequent`, `rare` | Lists of patterns |
| `omitted_patterns` | Patterns left out because of `--max-tokens` |
| `estimated_tokens` | Approximate size of the text summary. The JSON is longer |

This is one entry of `rare`:

```json
{
  "id": "fd02fdbe",
  "template": "<ID>:<NUM>:<NUM> FATAL worker panic: index out of range at src/handler.rs:<NUM>",
  "count": 3,
  "percent": 0.0003,
  "first_line": 609836,
  "flagged": true,
  "example": "2026-12-04T15:11:08.845Z FATAL worker panic: index out of range at src/handler.rs:88"
}
```

`flagged` is `true` for the patterns that the text output marks with `!!`. Entries in `frequent` have no `example`.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | It worked, whether or not the log contains errors |
| 1 | The file couldn't be read, no pattern has that id, or the similarity is out of range |
| 2 | An option is wrong or missing |
