# logscan plugin for Claude Code

Ask *"why did my app crash?"* and Claude reads the whole log, even if it has millions of lines.

The plugin contains the [logscan](https://github.com/zeeshanalico/logscan) server, which groups log
lines into a few patterns and keeps rare errors visible, and a skill that tells Claude when and how to
use it.

## Install

```bash
claude plugin marketplace add zeeshanalico/logscan
claude plugin install logscan@logscan
```

> **Not ready yet:** the plugin installs today, but its log tools work only once the first GitHub release
> with downloads is out. Until then, install the server with Cargo and add it as shown in the
> [logscan README](https://github.com/zeeshanalico/logscan#use-it-from-an-ai-agent-mcp).

Start a new session and ask about a log, for example:

- *Why did my app crash? The log is in `logs/app.log`.*
- *What went wrong in `/var/log/nginx/error.log` last night?*

Or run `/logscan:analyze-logs`.

You don't need Rust. Claude Code downloads the server, a few megabytes, from this repository's GitHub
releases when the plugin loads. It runs on Windows (x64), macOS (Apple silicon and Intel) and Linux
(x64 and arm64).

## Privacy

The server runs on your computer, only reads files, and sends nothing over the network. It can read
any file your user account can. The summary and the lines it shows become part of your conversation
with Claude, like any file Claude reads.

## License

MIT
