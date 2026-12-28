---
title: "Analyze logs with Claude Code: the logscan MCP server"
order: 5
description: "Let Claude Code and other AI agents analyze large log files by themselves with the logscan MCP server and its five tools."
---
# Analyze logs with Claude Code and other MCP clients

The logscan MCP server lets Claude Code and other AI agents analyze large log files by themselves. The agent gets five tools, `summarize`, `diff`, `show`, `trace` and `watch`, so it can read a whole log as a short summary instead of filling its context with raw lines.

## Set it up in Claude Code

1. [Install logscan](install.md). The download includes the server, `logscan-mcp`. If you use Cargo, run `cargo install logscan-mcp`. With Node.js 18 or newer you can skip this step.

2. Add it to Claude Code. `--scope user` makes it available in all your projects:

   ```bash
   claude mcp add --scope user logscan -- logscan-mcp
   ```

   If you skipped step 1, let `npx` get the server [from npm](https://www.npmjs.com/package/logscan-mcp):

   ```bash
   claude mcp add --scope user logscan -- npx -y logscan-mcp
   ```

3. Check that it works. `claude mcp list` should show logscan as connected.

4. Ask about a log, with its full path:

   > Summarize /var/log/app.log with logscan and tell me what went wrong.

## Set it up in other MCP clients

logscan-mcp is a local server that talks over stdio. Most clients take an entry like this in their MCP settings:

```json
{
  "mcpServers": {
    "logscan": { "command": "logscan-mcp" }
  }
}
```

To get the server from npm instead of installing it, use this entry:

```json
{
  "mcpServers": {
    "logscan": { "command": "npx", "args": ["-y", "logscan-mcp"] }
  }
}
```

If the client can't find the command, use its full path. `which logscan-mcp` prints it on Linux and macOS. On Windows, see [logscan on Windows](windows.md#connect-an-ai-agent).

## The tools

**`summarize`** groups a log into patterns.

| Argument | Default | Meaning |
|---|---|---|
| `files` | required | Paths of the logs, plain or gzip, or of [folders of logs](analyze-several-log-files.md) |
| `max_tokens` | 3400 | Approximate size of the summary |
| `similarity` | 0.5 | How alike lines must be to share a pattern, from 0.0 to 1.0 |
| `json` | false | Return JSON, which is longer than `max_tokens` suggests |
| `times` | false | Show when each pattern was written, and its lines over time |

**`diff`** lists the patterns that are new or more common since a time, such as [a deploy](what-changed-since-a-deploy.md).

| Argument | Default | Meaning |
|---|---|---|
| `files` | required | Paths of the logs, plain or gzip, or of [folders of logs](analyze-several-log-files.md) |
| `since` | required | The time to compare before and after, on the log's own clock, such as `2026-12-04 15:10` |
| `max_tokens` | 3400 | Approximate size of the result |
| `similarity` | 0.5 | How alike lines must be to share a pattern |
| `json` | false | Return JSON |

**`show`** returns the first real lines of one pattern.

| Argument | Default | Meaning |
|---|---|---|
| `files` | required | The same paths as for `summarize` or `diff` |
| `id` | required | Pattern id from `summarize` or `diff` |
| `count` | 5 | Number of lines, at most 200 |
| `since` | none | Return only lines since this time |
| `after` | none | Go on after this place. If the pattern has more lines, the result ends with the value to pass here |
| `similarity` | 0.5 | Must match the value given to `summarize` or `diff` |

**Filters.** `summarize`, `diff` and `show` also take these, to read only some of the lines. They work like the [filters of the command line](options.md#filters), and `show` needs the same ones as the call that the id is from.

| Argument | Meaning |
|---|---|
| `grep` | Read only lines that contain this text, or one of a list of texts |
| `exclude` | Leave out lines that contain this text, or one of a list |
| `level` | `error` for lines that look like errors, `warning` to add those that look like warnings |
| `from` | Read only lines from this time on |
| `until` | Read only lines before this time |

**`trace`** returns everything that happened to [one request](follow-a-request.md), in order of time and across files.

| Argument | Default | Meaning |
|---|---|---|
| `files` | required | Paths of the logs, or of folders. Give the logs of all services that the request may have reached |
| `id` | required | The request id, trace id or other id, as the logs have it |
| `only` | false | Leave out lines that have only another id of the request, such as its trace id |
| `max_tokens` | 3400 | Approximate size of the result |
| `json` | false | Return JSON |

**`watch`** returns the errors that are new in [a live log](watch-a-live-log.md) since the agent last called it.

| Argument | Default | Meaning |
|---|---|---|
| `files` | required | Paths of logs that are being written, or of folders. The same in every call |
| `wait` | 0 | Wait up to this many seconds for a new error, at most 45 |
| `all` | false | Return every new pattern, not only what looks like errors or trouble |
| `max_tokens` | 3400 | Approximate size of the result. What doesn't fit is in the next one |
| `similarity` | 0.5 | How alike lines must be to share a pattern |
| `json` | false | Return JSON |

`diff`, `times` and `show`'s `since` need version 0.2.0 or newer, `trace` needs 0.4.0, and `watch`, `after` and the filters need 0.6.0. Before 0.3.0, the argument is `file` and takes a single uncompressed file. Newer versions still accept that name.

The agent sees the same text as the [command line](analyze-large-log-files.md) prints, and the ids work in both.

## Why the second call is fast

`summarize` reads every line of the logs, which takes a second or two for 200 MB. The server keeps the patterns it found, so a `show` afterwards answers at once, and so does another `summarize` with a different `max_tokens`. The same goes for `diff` and a `show` with the same `since`.

- **A log that changed is read again.** The patterns are only used again if every file still has the same size and time of change.
- **More than 5 lines** of a pattern are not kept. A `show` with a higher `count` reads the logs once more, and keeps that many lines for the calls after it.
- **Not kept:** `summarize` with `times`, `show` with `after`, and `trace`. Each of those calls reads the logs.
- The server keeps the logs of the last 4 calls, and at most 256 MB. Nothing is written to disk, and all of it is gone when the server stops.

## Let the agent check a deploy

With `watch`, the agent can make a change and then tell you which errors it caused:

> Watch /var/log/app.log with logscan, deploy, and tell me about any new errors in the next two minutes.

The first call starts the watch, and errors that the log already has are not new. Each later call says what came since the one before:

```text
Since the last check 32 s ago, 4,120 lines were added.

New kinds of errors:
line 1,000,214  !! 2026-12-04T15:56:41.310Z ERROR payment gateway refused card token
      12x, last at line 1,003,877

Reported before, and written again since the last check:
line 1,000,105  !! 2026-12-04T15:52:07.118Z ERROR queue is full
      again 3x, last at line 1,004,020
```

- The last part shows if a fix worked: an error that was reported before is listed again as long as it is still written.
- [Known errors that surge](watch-a-live-log.md#see-when-a-known-error-surges) are listed too.
- The server follows the logs between the calls, also through log rotation. It stops when the session ends.
- It can watch 3 sets of files at once. A fourth ends the one that was not asked for the longest.
- Agents that share a server and watch the same files also share the watch, so each error goes to only one of them.
- To watch a container, write its log to a file first, such as with `docker logs -f app > /tmp/app.log 2>&1 &`.

## Help the agent use it well

Adding this to your project's `CLAUDE.md`, or your agent's own instructions file, helps it choose the right tool:

```text
For log files over a few hundred lines, call logscan `summarize` before reading or
grepping the file. If it says that patterns were omitted, raise max_tokens. Use `show`
for the real lines. If something broke after a known time, use `diff`.
To see what happened to one request, use `trace` with its id.
Before a deploy or restart, call `watch` on the log, and call it again afterwards.
```

## What it can access

The server only reads files and never changes them. It can read any file that your user account can. What it reads goes to the AI model you use, so don't point it at logs that you aren't allowed to share.

It accepts files and folders only, not a pipe or `-`. `logscan-mcp --version` prints the version, and `--help` a short text, without starting the server. When the client closes the connection, the server stops within a few seconds, also in the middle of a large log. Relative paths start from the folder where your client started the server, so full paths are safer.
