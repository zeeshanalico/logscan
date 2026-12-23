---
title: Install logscan on Linux, macOS or Windows
order: 1
---
# Install logscan

Install logscan with Cargo, Rust's package manager: `cargo install logscan-cli`. There are no ready-made downloads yet, so your computer compiles it, which takes a minute or so.

## 1. Install Rust

Skip this step if `cargo --version` prints 1.89 or newer. If it prints an older version, run `rustup update`.

- **Linux and macOS:** run the command from [rustup.rs](https://rustup.rs):

  ```bash
  curl https://sh.rustup.rs -sSf | sh
  ```

- **Windows:** download and run `rustup-init.exe` from [rustup.rs](https://rustup.rs). See [logscan on Windows](windows.md) for the build tools it needs.

Then open a new terminal, so that it finds `cargo`.

## 2. Install logscan

```bash
cargo install logscan-cli
```

The package is called `logscan-cli`, and the command it installs is `logscan`:

```console
$ logscan --version
logscan 0.1.1
```

To let an AI agent use logscan by itself, install the MCP server too. See [Use logscan with Claude Code](claude-code-mcp.md).

```bash
cargo install logscan-mcp
```

## Update or remove it

```bash
cargo install logscan-cli      # installs a newer version if there is one
cargo uninstall logscan-cli
```

Next: [analyze a large log file](analyze-large-log-files.md).
