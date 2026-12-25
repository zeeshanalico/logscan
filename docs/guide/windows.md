---
title: Analyze large log files on Windows with logscan
order: 8
description: "Install and use logscan on Windows: build tools, paths with spaces, PowerShell output, the Windows event log and AI agents."
---
# logscan on Windows

logscan works on Windows. The command-line tool and the MCP server have been tested there. It needs Rust 1.89 or newer. If something fails, please [open an issue](https://github.com/zeeshanalico/logscan/issues).

## Install

1. Download and run `rustup-init.exe` from [rustup.rs](https://rustup.rs).
2. Rust on Windows needs Microsoft's C++ build tools. The installer offers to set them up if they are missing. The [rustup guide](https://rust-lang.github.io/rustup/installation/windows-msvc.html) lists what is needed.
3. Open a new PowerShell window and run:

   ```powershell
   cargo install logscan-cli
   logscan --version
   ```

Cargo puts `logscan.exe` in `%USERPROFILE%\.cargo\bin`.

## Summarize a log

Put quotes around paths that contain spaces:

```powershell
logscan summarize "C:\Logs\my app\app.log"
logscan show "C:\Logs\my app\app.log" 31d6dd9b
```

The "Drill down" command at the end of a summary already has the quotes where they are needed, so you can copy it and only fill in the id.

Files with Windows line endings are fine. The SSH log in [this walkthrough](find-errors-in-a-log.md) has them.

## Summarize the output of a command

Save the output with `>`, then summarize the file:

```powershell
ipconfig /all > output.log
logscan summarize output.log
```

Windows PowerShell 5.1, the version that comes with Windows, writes UTF-16 files for `>`. logscan reads them since version 0.1.2, also without the marker at the start of the file. In older versions the summary comes out garbled and errors are not marked with `!!`, so [update](install.md#update-or-remove-it) if you see that.

## Summarize the Windows event log

Event log files (`.evtx`) are not text, so export the events first. This takes the newest 5,000 from the System log, one per line:

```powershell
Get-WinEvent -LogName System -MaxEvents 5000 |
  ForEach-Object { "$($_.LevelDisplayName) $($_.ProviderName) $($_.Message -replace '\s+', ' ')" } |
  Out-File -Encoding utf8 system.log
logscan summarize system.log
```

## Connect an AI agent

Run `cargo install logscan-mcp`, then follow [Use logscan with Claude Code and other MCP clients](claude-code-mcp.md). If your client needs the full path, write each backslash twice in JSON:

```json
{
  "mcpServers": {
    "logscan": { "command": "C:\\Users\\you\\.cargo\\bin\\logscan-mcp.exe" }
  }
}
```

## Use WSL instead

In Windows Subsystem for Linux, follow the Linux steps. Your Windows files are under `/mnt/c`, for example `/mnt/c/Logs/app.log`.
