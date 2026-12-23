---
title: Install logscan and connect it to Claude Code
description: Download logscan for Windows, macOS or Linux, summarize your first log file, and add the MCP server to Claude Code or another AI agent.
---

# Install logscan

Download logscan for Windows, macOS or Linux, or build it with Cargo. The download needs no Rust and
holds both `logscan` and `logscan-mcp`, the server for AI agents.

## Download it

### macOS and Linux

Run the command for your computer. It asks for your password, because it puts the programs in
`/usr/local/bin`.

**Mac with Apple silicon (M1 or newer):**

```bash
sudo mkdir -p /usr/local/bin
curl -fL https://github.com/zeeshanalico/logscan/releases/latest/download/logscan-aarch64-apple-darwin.tar.gz | sudo tar -xzof - -C /usr/local/bin logscan logscan-mcp
```

**Mac with an Intel processor:**

```bash
sudo mkdir -p /usr/local/bin
curl -fL https://github.com/zeeshanalico/logscan/releases/latest/download/logscan-x86_64-apple-darwin.tar.gz | sudo tar -xzof - -C /usr/local/bin logscan logscan-mcp
```

**Linux on x86-64:**

```bash
curl -fL https://github.com/zeeshanalico/logscan/releases/latest/download/logscan-x86_64-unknown-linux-musl.tar.gz | sudo tar -xzof - -C /usr/local/bin logscan logscan-mcp
```

**Linux on ARM64:**

```bash
curl -fL https://github.com/zeeshanalico/logscan/releases/latest/download/logscan-aarch64-unknown-linux-musl.tar.gz | sudo tar -xzof - -C /usr/local/bin logscan logscan-mcp
```

### Windows

1. Run this in PowerShell. It unpacks both programs into a folder of their own:

   ```powershell
   Invoke-WebRequest https://github.com/zeeshanalico/logscan/releases/latest/download/logscan-x86_64-pc-windows-msvc.zip -OutFile "$env:TEMP\logscan.zip"
   Expand-Archive "$env:TEMP\logscan.zip" "$env:LOCALAPPDATA\Programs\logscan" -Force
   ```

2. Add that folder to your PATH. Search the Start menu for "Edit environment variables for your
   account", select **Path**, then **Edit** and **New**, and enter
   `%LOCALAPPDATA%\Programs\logscan`.
3. Open a new terminal window.

### Security warnings

The files aren't code-signed, so Windows SmartScreen or macOS Gatekeeper may show a warning the first time you run
them, mainly if you downloaded them in a browser. The [install guide](../../docs/guide/install.md#if-you-see-a-security-warning) says
what to do then.

## Or install with Cargo

With Rust 1.89 or newer from [rustup.rs](https://rustup.rs), run:

```bash
cargo install logscan-cli
cargo install logscan-mcp
```

The first package installs the `logscan` command. The second is only needed for AI agents. On Windows,
Rust also needs [Microsoft's build tools](../../docs/guide/windows.md#install).

## Check that it works

```bash
logscan --version
```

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

To see what is new since a time, such as a deploy, use `diff`:

```bash
logscan diff app.log --since 15:10
```

A folder works too, including its `.gz` files, and `trace` follows one request through all of them:

```bash
logscan summarize /var/log/nginx
logscan trace logs/ <request id>
```

To summarize the output of another command, use `-` as the file name:

```bash
journalctl --since today | logscan summarize -
```

## Connect an AI agent

`logscan-mcp` is an MCP server that lets an agent summarize a log itself instead of searching it for
one word at a time. The download includes it. With Cargo, it is the second package above.

### Claude Code

The plugin is the easiest way. It downloads the server itself and tells Claude when to use it:

```bash
claude plugin marketplace add zeeshanalico/logscan
claude plugin install logscan@logscan
```

Or add the server you installed above, for all your projects:

```bash
claude mcp add --scope user logscan -- logscan-mcp
```

`claude mcp list` should then show logscan as connected. Use one of the two, not both.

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

> We deployed at 15:10. What is new in /var/log/app.log since then?

The server only reads files, but it can read any file your user account can.

## If something goes wrong

**`logscan: command not found`.** Open a new terminal first. If that doesn't help, add the folder that
holds logscan to your `PATH`. Cargo uses `~/.cargo/bin`.

**The summary leaves patterns out.** Raise the limit, for example `--max-tokens 5000`. The default is
3400.

**`no pattern with id`.** Run `summarize` again and copy an id from its output. If you used
`--similarity`, pass the same value to `show`.

Something else? [Report a problem on GitHub](https://github.com/zeeshanalico/logscan/issues).
