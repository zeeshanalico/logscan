# logscan-mcp

A [Model Context Protocol](https://modelcontextprotocol.io) server that lets an AI agent read huge log
files. It groups the lines into a few patterns, lists rare errors first, and shows what is new or more
common since a deploy.

You need Node.js 18 or newer. For Claude Code:

```bash
claude mcp add logscan -- npx -y logscan-mcp
```

Most other MCP clients take a JSON entry like this:

```json
{
  "mcpServers": {
    "logscan": { "command": "npx", "args": ["-y", "logscan-mcp"] }
  }
}
```

Then ask, for example, *"We deployed at 15:10. What is new in /var/log/app.log since then?"*

| Tool | What it does |
|---|---|
| `summarize` | Groups every line of a log into patterns and returns a short summary |
| `diff` | Lists the patterns that are new or more common since a time |
| `show` | Prints the raw lines of one pattern |
| `trace` | Lists everything that happened to one request, in order of time and across files |
| `watch` | Lists the errors that are new in a live log since the last call |

If a log has more patterns than fit, some rare lines are left out. The summary says how many.

The package has ready-made programs for Windows (x64), macOS (Apple silicon and Intel) and Linux (x64 and
arm64), built from the [source code](https://github.com/zeeshanalico/logscan) by GitHub Actions. It has no
dependencies and runs nothing when it is installed. The server only reads files, can read any file your
user account can, and sends nothing over the network.

[User guide](https://github.com/zeeshanalico/logscan/blob/main/docs/guide/claude-code-mcp.md) ·
[Report a problem](https://github.com/zeeshanalico/logscan/issues) · License: MIT
