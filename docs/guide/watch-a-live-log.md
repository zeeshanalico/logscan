---
title: How to watch a live log for new errors
order: 3.8
description: "Watch a log while it is being written and see only new kinds of errors and sudden surges, instead of scrolling through tail -f."
---
# How to watch a live log for new errors

To see new errors as they happen, run `logscan watch app.log` and leave it open. It prints each kind of error once, when it first appears. An error that the log already had, or that comes back a thousand times, doesn't fill your screen as it does with `tail -f`.

This needs version 0.5.0 or newer.

## Watch a file

Start it before you deploy or try to reproduce a problem:

```console
$ logscan watch app.log
Read 1000000 lines. New kinds of errors, and known ones that surge, appear below. Press Ctrl+C to stop.
line 1,000,214  !! 2026-12-04T15:56:41.310Z ERROR payment gateway refused card token
line 1,000,216  !! 2026-12-04T15:56:59.902Z ERROR java.lang.IllegalStateException: no order 7
      caused at com.acme.Orders.load(Orders.java:42)
```

logscan first reads what the file already has. Those errors are known, so only other kinds are printed. To see the known ones, use [`logscan summarize`](analyze-large-log-files.md).

- `!!` marks lines with a word such as error, fatal or timeout, and stack traces. Lines without `!!` have another word that sounds like trouble, such as `warn`, `cannot` or `lost`.
- A [stack trace](find-why-an-app-crashed.md) is one entry, with the line of your code that caused it.
- An error appears about a second after it was written, because logscan waits for the rest of a stack trace.
- If log rotation renames or empties the file, logscan goes on with the new one. Line numbers start at 1 again.

## See when a known error surges

An error that was there all along, but suddenly comes much more often, is printed too:

```text
line 1,003,544  43x in the last minute, before 0.2 per minute  !! 2026-12-04T15:58:10.120Z ERROR db query timeout after 5042ms on pool replica-3
```

This appears if an error had at least 10 entries in the last minute, and at least 5 times as many as in an average minute before. The line shown is the latest one. The same error is printed again only if it was back to normal for 10 minutes.

The average comes from the timestamps in the file, so it is known from the start. Minutes in which nothing was written don't count. For a pipe, or a file without timestamps, logscan needs to watch for 5 minutes first. The same goes for an error that has just appeared for the first time.

This needs version 0.6.0 or newer.

## Watch several logs or a folder

Give several files, or a folder to watch all logs in it. Each line then starts with the log that the error is in:

```text
$ logscan watch logs/ /var/log/nginx/error.log
Left out in folders: 3 files that are compressed, old, not text or can't be read.
Read 48210 lines in 4 files. New kinds of errors, and known ones that surge, appear below. Press Ctrl+C to stop.
logs/api.log line 20,114  !! 2026-12-04T15:56:41.310Z ERROR payment gateway refused card token
New log: logs/worker-2.log
logs/worker-2.log line 7  !! 2026-12-04T15:57:03.118Z ERROR queue is full
```

- An error is new only if none of the logs has it. If a problem shows up in several logs with the same message, you see it once, for the first log that has it.
- A surge is measured for each log separately.
- New files in a folder are watched from the moment they appear, also in the folders in it. A file that log rotation only renamed is not read as new.
- Rotated files such as `app.log.1`, compressed ones, hidden ones and files that aren't text are left out.
- It watches up to 100 files. If the folders have more, it takes the ones that changed last.

This needs version 0.6.0 or newer.

## Watch a container or service

Use `-` to read from a command that keeps running:

```bash
docker logs -f --tail 1000 my-app 2>&1 | logscan watch -
docker compose logs -f | logscan watch -
kubectl logs -f deploy/my-app | logscan watch -
journalctl -f -u nginx | logscan watch -
```

Nothing is known at the start of a pipe, so the first error of every kind is printed, also if it is an old one.

## Send new errors somewhere else

`--json` prints one object per line, for a script that sends a message or opens a ticket:

```bash
logscan watch app.log --json | while read -r error; do
  notify-send "New error" "$(echo "$error" | jq -r .example)"
done
```

[The options reference](options.md#logscan-watch) lists the fields. Known errors that surge are in there too, with a `surge` field. The `Read 1000000 lines` message goes to stderr, so it isn't in the way.

## Let an AI agent watch

The [logscan MCP server](claude-code-mcp.md#let-the-agent-check-a-deploy) has the same as a tool, `watch`. Claude Code can then deploy your app and tell you which new errors that caused.

## What it can miss

- **Errors that look alike count as one kind.** `ERROR job 7 failed` and `ERROR job 8 failed` do, and so can messages that differ in a word or two. Use a higher [`--similarity`](options.md#choosing-a-similarity), such as 0.9, to tell more of them apart.
- **An error that gets more common slowly is not reported.** Use [`logscan diff`](what-changed-since-a-deploy.md) for that.
- **Lines that don't sound like trouble are left out.** `--all` prints every new pattern.
- **In a log that has just started, an error can appear late or twice.** logscan needs some lines to find out what they all start with.
- **Errors in rotated files of a folder are not known.** If one of them comes back, it is printed as new.
