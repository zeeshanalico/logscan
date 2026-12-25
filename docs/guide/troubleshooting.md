---
title: logscan troubleshooting
order: 9
description: "Fixes for common logscan problems, listed by the message or symptom you see."
---
# logscan troubleshooting

This page lists the problems you are most likely to meet with logscan, by the message or symptom you see, and how to fix each one.

## `logscan: command not found`

Cargo's folder isn't on your PATH. Open a new terminal first. If that doesn't help on Linux or macOS, run `. "$HOME/.cargo/env"`. On Windows, add `%USERPROFILE%\.cargo\bin` to your PATH. Also check that you installed `logscan-cli`: `logscan-core` is a library and has no command.

## `cargo install` fails to compile

Check `cargo --version`. logscan needs Rust 1.89 or newer. An older version stops with an error such as ``use of unstable library feature `unsigned_is_multiple_of` `` or `rustc 1.88.0 is not supported by the following package`. Run `rustup update`, then try again.

## `no pattern with id ...`

```console
$ logscan show OpenSSH_2k.log e134e312
Error: no pattern with id e134e312; run `logscan summarize` with the same files to list ids
```

This id came from `summarize --similarity 0.9`, and `show` was run without it. Use the same `--similarity` in both commands.

It also happens in these cases:

- **The files are not the same.** Give `show` all the files or folders that you gave `summarize`.
- **The log has grown since the summary.** New lines can change a pattern and its id. Copy the log first and work on the copy.
- **The id came from an older version of logscan.** Run `summarize` again.

## `no timestamps found in this log`

`diff` and `summarize --times` need a timestamp near the start of the lines, in one of [these formats](what-changed-since-a-deploy.md#which-timestamps-are-read). `summarize` without `--times` works on any log.

## `nothing to compare: ...`

The time you gave to `diff` is before the first line or after the last line of the log. The message shows where the log starts or ends. Check that you used [the log's time zone](what-changed-since-a-deploy.md#give-the-time-as-the-log-shows-it).

## Patterns are full of `<*>`

Different messages were grouped together. Check `logscan --version` first: 0.1.0 did this on logs where every line starts with a long prefix, such as syslog. Version 0.1.1 ignores the prefix, so [update](install.md#update-or-remove-it) if you have 0.1.0.

If it still happens, use a higher `--similarity`, such as 0.7 or 0.9. [Find errors in a real log](find-errors-in-a-log.md#3-know-what-a-summary-can-hide) shows an example.

## A line I know is in the log is missing from the summary

There are two likely reasons:

- **It didn't fit.** If the summary ends with "more patterns omitted", raise `--max-tokens`.
- **It was grouped with similar lines.** Look for a pattern with `<*>` where the lines differ, and use a higher `--similarity`.

## There is no "Rare" section

A pattern counts as rare when it makes up less than 0.1% of the log or has only one line. A small log may have none. Look for `!!` and for low counts at the end of "Most frequent".

## The same message appears several times

logscan ignores the start of a line if most lines share it. Dates, levels, threads in square brackets and server names before a `name:` may vary. Other fields that change from line to line, such as a program or component name, are compared like the message, so the same message can get one pattern for each. Cut such a field off first. For example, if it is the third word:

```bash
cut -d' ' -f1,2,4- app.log | logscan summarize -
```

## Stack traces are split up

Versions before 0.3.0 treat every line separately. [Update](install.md#update-or-remove-it) to get [one entry for each crash](find-why-an-app-crashed.md), for Java, Python, Node and Rust.

If a newer version still splits yours, its language or format isn't supported yet. Take the "first at line" number of the line with the error and print the lines around it with `sed -n '100,140p' app.log`.

## The summary is garbled, or errors have no `!!`

The file is probably UTF-16, which is common for files saved by Windows tools, including `>` in Windows PowerShell 5.1. Check `logscan --version` first: 0.1.2 and newer read these files, so [update](install.md#update-or-remove-it) if yours is older.

logscan recognizes UTF-16 by the marker (BOM) that Windows tools put at the start of the file. Without a marker, for example in a part of a larger file, it recognizes UTF-16 by the zero bytes between the letters. That needs text in mostly Latin letters at the start of the file. If a file is still garbled, convert it:

```bash
iconv -f UTF-16LE -t UTF-8 app.log > app-utf8.log
```

## The "Drill down" command fails

Replace `<id>` with an id from the summary, such as `31d6dd9b`. If the path of your log contains a space, it needs quotes. Versions before 0.1.2 leave them out of the suggested command, so add them yourself or [update](install.md#update-or-remove-it):

```bash
logscan show "my app/app.log" 31d6dd9b
```

## `failed printing to stdout`

Versions before 0.1.2 print this crash message when the program they are piped into stops early, as `head` can. Your log is not affected, and what was printed before it is still correct. [Update](install.md#update-or-remove-it) to get rid of it.

## It uses too much memory or gets killed

Versions before 0.2.0 load the whole file, so [update](install.md#update-or-remove-it) first. Newer versions do that only with `--sequential`.

If it still happens, the log probably has extremely long lines or a very large number of different patterns. Summarize part of it instead:

```bash
tail -n 2000000 huge.log | logscan summarize -
```

## `large piped input is kept in a temporary file, which could not be written`

logscan has to read a log more than once, so it writes piped input over 64 MB to a temporary file. The folder in the message is full or can't be written to. Save the log to a file and give logscan its path, or choose another folder:

```bash
journalctl | TMPDIR=/path/with/space logscan summarize -
```

A `.gz` file doesn't need a pipe or space on disk. Since version 0.3.0, `logscan summarize huge.log.gz` reads it directly.

## `no log files in this folder`

The folder has only empty or hidden files, or files that logscan can't read. The message names those and says why. It reads plain text and gzip, so unpack `.zip`, `.xz`, `.zst`, `.bz2` and `.tar` files first.

## `the log changed while it was being read`

The log became shorter while logscan was reading it, which log rotation can do. Run the command again, or work on a copy.

## Colors in the log

Some programs write color codes around the level or the message. logscan leaves them out when it groups lines, so a green `INFO` and a plain one are the same. `show` prints the lines as they are, codes included.

## One pattern has lines that are nothing alike

A pattern such as `svc event <*> <*> <*> <*>` collects lines that fit no other pattern. logscan keeps at most 256 patterns for lines with the same number of words and the same start. In a log where every line is different, the rest share one such pattern, so that the summary stays short and a large log stays fast. Use [`show`](options.md#logscan-show) to see its lines.

## It hangs with `-`

logscan is waiting for the input to end. Check that something is piped into it, and that the command isn't following a live log, as `tail -f` and `docker logs -f` do. Only [`logscan watch`](watch-a-live-log.md) can read those.

## My AI agent can't see the tools

1. Run `claude mcp list`, or open your client's MCP settings, and check that logscan is connected.
2. If it isn't, use the full path of `logscan-mcp` in the settings. Apps that you start from an icon often have a different PATH from your terminal.
3. Restart the client after changing its settings.

Running `logscan-mcp` by itself in a terminal prints nothing. That is normal, because it waits for a client to talk to it.

## Something else

[Open an issue](https://github.com/zeeshanalico/logscan/issues) with the output of `logscan --version`, the command you ran, and a few log lines with private details removed.
