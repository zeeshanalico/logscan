---
title: logscan options and commands
order: 7
description: "Every logscan command and option: summarize, diff, show, trace, watch and generate, with defaults and how to choose a similarity."
---
# logscan options reference

logscan has six commands: `summarize` groups a log into patterns, `diff` compares it before and after a time, `show` prints the real lines behind one pattern, `trace` follows one request, `watch` waits for new errors, and `generate` writes a sample log. This page explains every option. `diff`, `--times` and `show --since` need version 0.2.0 or newer. Several files, folders and `.gz` files need 0.3.0 or newer, `trace` needs 0.4.0, and `watch` needs 0.5.0.

## logscan summarize

`logscan summarize [OPTIONS] <FILE>...`

`<FILE>` is the log to read, plain or gzip. Use `-` to read from a pipe, once per command. A device such as `/dev/zero` is not read. You can give several files, and folders to read all logs in them. [Analyze several log files at once](analyze-several-log-files.md) explains the output.

| Option | Default | What it does |
|---|---|---|
| `--max-tokens <N>` | 3400 | Approximate size of the summary. Raise it if the output says that patterns were omitted |
| `--similarity <0.0-1.0>` | 0.5 | How alike lines must be to share a pattern. See [below](#choosing-a-similarity) |
| `--json` | off | Print JSON for scripts and other tools |
| `--times` | off | Show when each pattern was first and last written, and its lines over time. See [an example](what-changed-since-a-deploy.md#see-when-each-pattern-was-written) |
| `--stats` | off | Also print the time taken, to stderr |
| `--sequential` | off | Use one CPU core and load the whole log into memory. Only useful for comparing speed, and not available with `--times`, `--from`, `--until` or several files |

It also takes the [filters](#filters).

## logscan diff

`logscan diff [OPTIONS] --since <TIME> <FILE>...`

This lists the patterns that are new or more common since a time. [See what changed after a deploy](what-changed-since-a-deploy.md) explains the output and how to write the time.

| Option | Default | What it does |
|---|---|---|
| `--since <TIME>` | required | The time to compare before and after, on the log's own clock |
| `--max-tokens <N>` | 3400 | Approximate size of the output |
| `--similarity <0.0-1.0>` | 0.5 | How alike lines must be to share a pattern |
| `--json` | off | Print JSON |

It also takes the [filters](#filters). With `--until`, the time since `--since` ends there.

## logscan show

`logscan show [OPTIONS] <FILE>... <ID>`

Give the same files as for `summarize` or `diff`, or the ids can differ. `<ID>` is a pattern id from `summarize` or `diff`, with or without the brackets.

| Option | Default | What it does |
|---|---|---|
| `-n`, `--count <N>` | 5 | How many lines to print, starting from the first match in the file |
| `--since <TIME>` | off | Print only lines since this time |
| `--after <PLACE>` | off | Needs 0.6.0. Go on after this place: a line number, or `file:line` if there are several files. `show` prints the command with it if the pattern has more lines |
| `--similarity <0.0-1.0>` | 0.5 | Must be the same value you used with `summarize` or `diff` |

It also takes the [filters](#filters), which must be the same as for `summarize` or `diff`.

## logscan trace

`logscan trace [OPTIONS] <FILE>... <ID>`

This prints all lines that have the id of one request, in order of time. [Follow one request](follow-a-request.md) explains the output. `<ID>` is the id as the logs have it, not a pattern id.

| Option | Default | What it does |
|---|---|---|
| `--only` | off | Leave out lines that have only another id of the request, such as its trace id |
| `--max-tokens <N>` | 3400 | Approximate size of the output |
| `--json` | off | Print JSON |

## logscan watch

`logscan watch [OPTIONS] <FILE>...`

This waits for new lines in logs and prints each new kind of error once, and known ones that surge. [Watch a live log for new errors](watch-a-live-log.md) explains the output. `<FILE>` is a file that isn't compressed, a folder to watch all logs in it, or `-` for a pipe. You can give several. It runs until you press Ctrl+C, or until the pipe ends if there is nothing else to watch. Several files and folders need version 0.6.0 or newer.

| Option | Default | What it does |
|---|---|---|
| `--all` | off | Print every new pattern, not only those that look like errors or trouble |
| `--json` | off | Print a JSON object per line |
| `--similarity <0.0-1.0>` | 0.5 | How alike lines must be to share a pattern |

## logscan generate

`logscan generate [OPTIONS] <OUT>`

This writes a made-up web service log with a hidden incident, for demos and tests. It overwrites `<OUT>` if that file exists.

| Option | Default | What it does |
|---|---|---|
| `--lines <N>` | 1000000 | Number of lines |
| `--seed <N>` | 42 | The same seed always writes the same file |

## Filters

`summarize`, `diff` and `show` can read only some of the lines. This needs version 0.6.0 or newer. The lines are chosen before they are grouped, so the patterns, their counts and their percentages are those of the lines that were read.

| Option | What it does |
|---|---|
| `--grep <TEXT>` | Read only lines that contain this text. Give it several times to read lines with one of several texts |
| `--exclude <TEXT>` | Leave out lines that contain this text. It can be given several times |
| `--level <LEVEL>` | `error` reads only lines that [look like errors](analyze-large-log-files.md#which-lines-are-marked-as-errors), and `warning` also those that look like warnings |
| `--from <TIME>` | Read only lines from this time on |
| `--until <TIME>` | Read only lines before this time |

- **The text is not a pattern.** It is looked for as it is written, and upper and lower case differ.
- **A stack trace is one entry.** It is read whole if one of its lines has the text, and left out whole if one has an excluded text.
- **Times** are written like the time of [`diff --since`](what-changed-since-a-deploy.md). The logs need timestamps then, and a file without them is not read.
- **Use the same filters with `show`.** The ids can differ with other filters. The summary ends with the command, which has them.
- **The summary says what was read**, in a line that starts with `Note:`.

```console
$ logscan summarize app.log --level error --from 15:10 --until 15:20
6,660 lines -> 2 patterns (showing 2, ~227 tokens)

Note: Only lines from 2026-12-04 15:10:00Z until 2026-12-04 15:20:00Z were read.
Note: Only lines that look like errors were read.

Most frequent:
  [31d6dd9b]       6,659x 100.0%  !! <ID>:<NUM>:<NUM> ERROR db query timeout after <NUM> on pool <ID>

Rare (possible anomalies):
  [fd02fdbe]           1x  first at line 609,836  !! 2026-12-04T15:11:08.845Z FATAL worker panic: index out of range at src/handler.rs:88

Drill down: logscan show app.log <id> --level error --from 15:10 --until 15:20
```

## Choosing a similarity

logscan first replaces numbers and ids, then finds the prefix that most lines share, such as a date, server name and process. The server name or thread in it may vary. logscan ignores that prefix and compares only the rest.

Two lines can share a pattern only if they have the same number of words and start with the same two words after the prefix. If many different words appear in one of those places, such as user names, that place doesn't have to match. `--similarity` is the share of the words after the prefix that must match. Numbers, ids and other values count as words here, but matching values alone aren't enough: at least about half of the real words must match too.

Some lines are kept apart whatever the similarity: lines with [an error word](analyze-large-log-files.md#which-lines-are-marked-as-errors) or `warn` never join lines without one, two values with different names in front, such as `user=5` and `key=7`, are different words, lines of different levels stay separate if nearly every line has a level, and messages that differ in one word, such as `link up` and `link down`, share a pattern only if there are more than 8 variants. In messages of more than 4 words, that word must be a plain one, and not follow a word such as `user` or `from`, where a name is expected.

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
| Apache errors | 6 | 6 | 6 |
| ZooKeeper | 51 | 52 | 52 |
| Hadoop | 102 | 102 | 117 |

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

A [stack trace](find-why-an-app-crashed.md) also has a `location`, the line of code that caused the error. Its `count` is the number of crashes, and `percent` the share of the log's lines that they take up.

With several files or a folder, there are more fields:

| Field | Meaning |
|---|---|
| `files` | The number of files (`count`), the ones with the most lines (`list`, each with `path` and `lines`), and the lines in the others (`other_lines`) |
| `files` of a pattern | The file that `first_line` is in (`first`), how many files have the pattern (`count`), and up to 5 that have it most often (`most`, each with `path` and `count`) |

`notes` lists what you should know about how the logs were read, such as files that were left out. It is missing if there is nothing to say. Both fields are in the output of `diff` too.

With `--times`, the object has a `times` field with the time span of the log (`first`, `last`), and where its counts start and how long each one is (`counts_from`, `counts_seconds`). Each pattern has a `times` field with its `first` and `last` time and its `counts`.

`logscan diff --json` prints these fields:

| Field | Meaning |
|---|---|
| `before`, `after` | The two periods, each with `from`, `to`, `seconds` and `lines` |
| `new`, `more_common` | Lists of patterns |
| `no_history` | Patterns whose files all start at the time or later, so they can't be called new |
| `no_history_patterns` | How many of those there are, also if not all are listed |
| `total_patterns` | Patterns in the whole log |
| `omitted_patterns` | New or more common patterns left out because of `--max-tokens` |
| `estimated_tokens` | Approximate size of the text output |

Each pattern has `id`, `template`, `flagged`, `example` and `location` as above, its number of lines `before` and `after`, and the time and line where it first appeared (`first`, `first_line`). `ratio` says how many times as often it appears since then. It is `null` for new patterns.

`logscan trace --json` prints these fields:

| Field | Meaning |
|---|---|
| `id` | The id you gave |
| `total_entries`, `errors` | Log entries of the request, and how many of them look like errors |
| `first`, `last`, `duration_ms` | The time of the first and last one, and the milliseconds between them. `null` if the logs have no times |
| `files_read`, `files` | The number of files that were read, and those that have the request, each with `path` and `count` |
| `followed_ids` | Other ids of the request whose lines are included, each with `name` and `id` |
| `other_ids` | More ids in the entries, which were not followed |
| `entries` | The entries, in order of time |
| `omitted_entries` | Entries left out because of `--max-tokens` |
| `estimated_tokens` | Approximate size of the text output |

Each entry has its `file` (with several files or a folder), `line`, number of `lines`, `time`, `after_ms` since the first entry, `flagged` and `text`. A stack trace has only its error as `text`, and a `location` as above. `notes` is the same as for `summarize`.

`logscan watch --json` prints one object per line, with the `line` number, `flagged`, `template`, `example` and `location` as above, and the `file` if you gave several files or a folder. If it is a known error that surges, there is also a `surge` with the number of entries in the `last_minute` and `per_minute_before`.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | It worked, whether or not the log contains errors |
| 1 | A file couldn't be read, no pattern or line has that id, the similarity is out of range, or the log's times can't be used |
| 2 | An option is wrong or missing |
