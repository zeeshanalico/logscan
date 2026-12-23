---
title: "Analyze logs with Claude Code: the logscan MCP server"
order: 5
---
# Analyze logs with Claude Code and other MCP clients

The logscan MCP server lets Claude Code and other AI agents analyze large log files by themselves. The agent gets three tools, `summarize`, `diff` and `show`, so it can read a whole log as a short summary instead of filling its context with raw lines.

## Set it up in Claude Code

1. [Install logscan](install.md). The download includes the server, `logscan-mcp`. If you use Cargo, run `cargo install logscan-mcp`.

2. Add it to Claude Code. `--scope user` makes it available in all your projects:

   ```bash
   claude mcp add --scope user logscan -- logscan-mcp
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

If the client can't find the command, use its full path. `which logscan-mcp` prints it on Linux and macOS. On Windows, see [logscan on Windows](windows.md#connect-an-ai-agent).

## The tools

**`summarize`** groups a log into patterns.

| Argument | Default | Meaning |
|---|---|---|
| `file` | required | Path of the log |
| `max_tokens` | 3400 | Approximate size of the summary |
| `similarity` | 0.5 | How alike lines must be to share a pattern, from 0.0 to 1.0 |
| `json` | false | Return JSON, which is longer than `max_tokens` suggests |
| `times` | false | Show when each pattern was written, and its lines over time |

**`diff`** lists the patterns that are new or more common since a time, such as [a deploy](what-changed-since-a-deploy.md).

| Argument | Default | Meaning |
|---|---|---|
| `file` | required | Path of the log |
| `since` | required | The time to compare before and after, on the log's own clock, such as `2026-12-04 15:10` |
| `max_tokens` | 3400 | Approximate size of the result |
| `similarity` | 0.5 | How alike lines must be to share a pattern |
| `json` | false | Return JSON |

**`show`** returns the first real lines of one pattern.

| Argument | Default | Meaning |
|---|---|---|
| `file` | required | Path of the log |
| `id` | required | Pattern id from `summarize` or `diff` |
| `count` | 5 | Number of lines |
| `since` | none | Return only lines since this time |
| `similarity` | 0.5 | Must match the value given to `summarize` or `diff` |

`diff`, `times` and `show`'s `since` need a version newer than 0.1.2.

The agent sees the same text as the [command line](analyze-large-log-files.md) prints, and the ids work in both.

## Help the agent use it well

Adding this to your project's `CLAUDE.md`, or your agent's own instructions file, helps it choose the right tool:

```text
For log files over a few hundred lines, call logscan `summarize` before reading or
grepping the file. If it says that patterns were omitted, raise max_tokens. Use `show`
for the real lines. If something broke after a known time, use `diff`.
```

## What it can access

The server only reads files and never changes them. It can read any file that your user account can. What it reads goes to the AI model you use, so don't point it at logs that you aren't allowed to share.

It accepts regular files only, not a pipe or `-`. Relative paths start from the folder where your client started the server, so full paths are safer.
