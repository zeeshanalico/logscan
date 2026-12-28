# logscan-mcp

A [Model Context Protocol](https://modelcontextprotocol.io) server that lets AI agents summarize
huge logs with logscan instead of grepping them. It talks over stdio.

```bash
cargo install logscan-mcp
claude mcp add logscan -- logscan-mcp   # Claude Code
```

Without Rust, but with Node.js 18 or newer, get the same server
[from npm](https://www.npmjs.com/package/logscan-mcp):

```bash
claude mcp add logscan -- npx -y logscan-mcp
```

Most other MCP clients take a JSON entry like this:

```json
{
  "mcpServers": {
    "logscan": { "command": "logscan-mcp" }
  }
}
```

For the one from npm, use `"command": "npx", "args": ["-y", "logscan-mcp"]`.

| Tool | Arguments (default) |
|---|---|
| `summarize` | `files`, `max_tokens` (3400), `similarity` (0.5), `json` (false), `times` (false), `grep`, `exclude`, `level`, `from`, `until` (none) |
| `diff` | `files`, `since`, `max_tokens` (3400), `similarity` (0.5), `json` (false), `grep`, `exclude`, `level`, `from`, `until` (none) |
| `show` | `files`, `id`, `count` (5, at most 200), `since` (none), `after` (none), `similarity` (0.5), `grep`, `exclude`, `level`, `from`, `until` (none) |
| `trace` | `files`, `id`, `only` (false), `max_tokens` (3400), `json` (false) |
| `watch` | `files`, `wait` (0 seconds), `all` (false), `max_tokens` (3400), `similarity` (0.5), `json` (false) |

The [setup guide](https://github.com/zeeshanalico/logscan/blob/main/docs/guide/claude-code-mcp.md) has more on connecting a client and helping the agent use the
tools well.

`files` takes one or more log files, plain or gzip, or folders of them. Prefer absolute paths. The server only reads files, but it can read any file your user account
can.

MCP Registry name: `mcp-name: io.github.zeeshanalico/logscan-mcp`

More in the [logscan repository](https://github.com/zeeshanalico/logscan). License: MIT.
