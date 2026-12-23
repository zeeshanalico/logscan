# logscan-mcp

A [Model Context Protocol](https://modelcontextprotocol.io) server that lets AI agents summarize
huge logs with logscan instead of grepping them. It talks over stdio.

```bash
cargo install logscan-mcp
claude mcp add logscan -- logscan-mcp   # Claude Code
```

Most other MCP clients take a JSON entry like this:

```json
{
  "mcpServers": {
    "logscan": { "command": "logscan-mcp" }
  }
}
```

| Tool | Arguments (default) |
|---|---|
| `summarize` | `file`, `max_tokens` (3400), `similarity` (0.5), `json` (false), `times` (false) |
| `diff` | `file`, `since`, `max_tokens` (3400), `similarity` (0.5), `json` (false) |
| `show` | `file`, `id`, `count` (5), `since` (none), `similarity` (0.5) |

The [setup guide](https://github.com/zeeshanalico/logscan/blob/main/docs/guide/claude-code-mcp.md) has more on connecting a client and helping the agent use the
tools well.

Prefer absolute file paths. The server only reads files, but it can read any file your user account
can.

MCP Registry name: `mcp-name: io.github.zeeshanalico/logscan-mcp`

More in the [logscan repository](https://github.com/zeeshanalico/logscan). License: MIT.
