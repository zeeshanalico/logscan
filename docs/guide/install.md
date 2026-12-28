---
title: Install logscan on Linux, macOS or Windows
order: 1
description: "Download logscan for Windows, macOS or Linux and put it on your PATH, or build it with Cargo. The download doesn't need Rust."
---
# Install logscan

To install logscan, download the ready-made program for Windows, macOS or Linux and put it on your PATH. You don't need Rust. If you prefer to build it yourself, [use Cargo](#install-with-cargo).

Each download holds two programs: `logscan`, the command, and `logscan-mcp`, the server that lets [an AI agent use logscan](claude-code-mcp.md). logscan's tests pass on all three systems.

## Download for macOS or Linux

The command for your computer downloads the newest version and unpacks both programs into `/usr/local/bin`. It asks for your password, because that folder belongs to the system.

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

The Linux programs run on any distribution.

## Download for Windows

1. Run this in PowerShell. It unpacks both programs into a folder of their own:

   ```powershell
   Invoke-WebRequest https://github.com/zeeshanalico/logscan/releases/latest/download/logscan-x86_64-pc-windows-msvc.zip -OutFile "$env:TEMP\logscan.zip"
   Expand-Archive "$env:TEMP\logscan.zip" "$env:LOCALAPPDATA\Programs\logscan" -Force
   ```

2. Add that folder to your PATH. Search the Start menu for "Edit environment variables for your
   account", select **Path**, then **Edit** and **New**, and enter
   `%LOCALAPPDATA%\Programs\logscan`.
3. Open a new terminal window.

## Check that it works

```console
$ logscan --version
logscan 0.6.0
```

## If you see a security warning

The files aren't code-signed, so Windows SmartScreen or macOS Gatekeeper may show a warning the first time you run them, mainly if you downloaded them in a browser. On Windows, choose **More info**, then **Run anyway**. On a Mac, open **System Settings > Privacy & Security** and choose **Open Anyway**.

To check a file first, compare it with `SHA256SUMS` on the [download page](https://github.com/zeeshanalico/logscan/releases/latest).

## Install with Cargo

Cargo is Rust's package manager. It compiles logscan on your computer, which takes a minute or so.

1. Install Rust 1.89 or newer from [rustup.rs](https://rustup.rs). If you already have Rust, run `rustup update`. On Windows, see [logscan on Windows](windows.md) for the build tools it needs.
2. Open a new terminal and run:

   ```bash
   cargo install logscan-cli   # installs the logscan command
   cargo install logscan-mcp   # optional: the server for AI agents
   ```

The packages are on crates.io: [`logscan-cli`](https://crates.io/crates/logscan-cli), [`logscan-mcp`](https://crates.io/crates/logscan-mcp), and [`logscan-core`](https://crates.io/crates/logscan-core), the library for your own Rust programs.

## Run the server with npx

If you only want [an AI agent to use logscan](claude-code-mcp.md) and have Node.js 18 or newer, you don't need to install anything. The server is [on npm](https://www.npmjs.com/package/logscan-mcp), and `npx` downloads it the first time:

```bash
claude mcp add --scope user logscan -- npx -y logscan-mcp
```

The npm package has only the server, not the `logscan` command.

## Update or remove it

**Downloaded:** run the download command again to get the newest version. To remove logscan, delete `logscan` and `logscan-mcp` from the folder you put them in.

**Cargo:**

```bash
cargo install logscan-cli      # installs a newer version if there is one
cargo uninstall logscan-cli
```

Use the same commands with `logscan-mcp` for the server.

Next: [analyze a large log file](analyze-large-log-files.md).
