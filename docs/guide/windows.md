---
title: Analyze large log files on Windows with logscan
order: 8
---
# logscan on Windows

logscan should build and run on Windows 10 and 11 with Rust 1.88 or newer, but version 0.1.0 has not been tested there. These steps are based on how Rust and PowerShell work. If one of them fails, please [open an issue](https://github.com/zeeshanalico/logscan/issues).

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

Files with Windows line endings are fine. The SSH log in [this walkthrough](find-errors-in-a-log.md) has them.

## Save command output as UTF-8

logscan expects UTF-8 text. In Windows PowerShell 5.1, which comes with Windows, `>` writes UTF-16 instead. Patterns from a UTF-16 file have a hidden character between all the letters, and `!!` never appears. Save the file as UTF-8:

```powershell
ipconfig /all | Out-File -Encoding utf8 output.log
logscan summarize output.log
```

To convert a file you already have:

```powershell
Get-Content old.log | Set-Content -Encoding utf8 new.log
```

PowerShell 7 writes UTF-8 by default.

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
