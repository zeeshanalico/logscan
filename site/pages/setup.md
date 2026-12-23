---
title: Install logscan and connect it to Claude Code
description: Install logscan with cargo, summarize your first log file, and add the MCP server to Claude Code or another AI agent.
---

# Install logscan

You need Rust and one command. logscan has been tested on Linux and Windows. On Windows, also read
[logscan on Windows](../../docs/guide/windows.md), which covers build tools and file encoding.

## Install the command

1. Install Rust 1.89 or newer from [rustup.rs](https://rustup.rs). If you already have it, run
   `rustup update`.
2. Install logscan. Cargo compiles it on your computer, which can take a few minutes.

   ```bash
   cargo install logscan-cli
   ```

3. Check that it works:

   ```bash
   logscan --version
   ```

The package is called `logscan-cli`, and the command it installs is `logscan`.

## Summarize a log file

Point it at one of your own files:

```bash
logscan summarize /var/log/syslog
```

No log at hand? Create a sample with a few errors hidden in a million lines:

```bash
logscan generate app.log
logscan summarize app.log
```

Each pattern starts with an id in square brackets. Pass an id to `show` to see the raw lines behind
it:

```bash
logscan show app.log fd02fdbe
```

To summarize the output of another command, use `-` as the file name:

```bash
journalctl --since today | logscan summarize -
```

## Connect an AI agent

`logscan-mcp` is a separate package. It is an MCP server that lets an agent summarize a log itself
instead of searching it for one word at a time.

```bash
cargo install logscan-mcp
```

### Claude Code

```bash
claude mcp add logscan -- logscan-mcp
```

This adds logscan for the current project. To have it in every project, run this instead:

```bash
claude mcp add --scope user logscan -- logscan-mcp
```

`claude mcp list` should then show logscan as connected.

### Other MCP clients

Most clients that can start a local server take an entry like this in their MCP settings file:

```json
{
  "mcpServers": {
    "logscan": { "command": "logscan-mcp" }
  }
}
```

If the client can't find the command, replace `logscan-mcp` with its full path, which
`which logscan-mcp` prints.

### Ask about a log

Use the full path of the file, for example:

> Summarize /var/log/app.log and show me the rare errors.

The server only reads files, but it can read any file your user account can.

## If something goes wrong

**`logscan: command not found`.** Cargo installs into `~/.cargo/bin`. Open a new terminal, or add that
folder to your `PATH`.

**The summary leaves patterns out.** Raise the limit, for example `--max-tokens 5000`. The default is
2000.

**`no pattern with id`.** Run `summarize` again and copy an id from its output. If you used
`--similarity`, pass the same value to `show`.

Something else? [Report a problem on GitHub](https://github.com/zeeshanalico/logscan/issues).
