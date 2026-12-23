# MCP bundle

`logscan-mcp.mcpb` is a zip file with the `logscan-mcp` builds for every platform, in the
[MCPB format](https://github.com/modelcontextprotocol/mcpb). The [Claude Code plugin](../plugins/logscan)
downloads it from a GitHub release, so users don't need Rust.

- `manifest.json` tells the client how to start the server. `pack.sh` fills in the version from
  `Cargo.toml`.
- `launch.sh` picks the build for the machine on macOS and Linux.
- `pack.sh <builds> <output.mcpb>` makes the bundle. It lists the files it expects.

## When you release

The plugin names one release, so users get a server that was tested with it. For each release:

1. Set `version` in [`plugin.json`](../plugins/logscan/.claude-plugin/plugin.json) and the version in
   its `mcpServers` URL to the new one.
2. Push the tag. The release must contain `logscan-mcp.mcpb`, or the plugin installs without its tools.

Users get the update only when `version` changes, so raise it for changes to the skill too.
