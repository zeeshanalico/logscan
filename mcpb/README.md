# MCP bundle

`logscan-mcp.mcpb` is a zip file with the `logscan-mcp` builds for every platform, in the
[MCPB format](https://github.com/modelcontextprotocol/mcpb). The [Claude Code plugin](../plugins/logscan)
downloads it from a GitHub release, so users don't need Rust.

- `manifest.json` tells the client how to start the server. `pack.sh` fills in the version from
  `Cargo.toml`.
- `launch.sh` picks the build for the machine on macOS and Linux.
- `pack.sh <builds> <output.mcpb>` makes the bundle. It lists the files it expects.

## When you release

Raise the version in one pull request, in all of these places. Its checks fail if they don't match.

- `Cargo.toml`: `workspace.package.version` and the `logscan-core` dependency. Then run
  `cargo update --workspace`, which updates `Cargo.lock`.
- [`server.json`](../logscan-mcp/server.json): both versions.
- [`plugin.json`](../plugins/logscan/.claude-plugin/plugin.json): `version`, and the one in the
  `mcpServers` URL. The plugin names one release, so users get a server that was tested with it.

Once it is merged, the [release workflow](../.github/workflows/release.yml) builds the downloads and
creates the tag and the GitHub release. New plugin installs have no tools until it finishes, which
takes a few minutes. Publish the same commit to crates.io with `cargo publish --workspace --locked`.
After that, the workflow [updates the MCP Registry](../.github/workflows/mcp-registry.yml). It waits
up to 20 minutes for the crates.io version. If that comes later, run the workflow by hand.

Users get a plugin update only when its `version` changes, also for changes to the skill.
